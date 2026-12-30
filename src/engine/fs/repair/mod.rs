// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Explicit repair and salvage (docs/v1/REPAIR.md 3 and 4).
//!
//! Every fix is an ordinary copy-on-write transaction, so a repair that is cut off
//! leaves the last commit and can simply be run again. Nothing here runs without
//! being asked for. Each action has a line in the log, and so has everything that
//! is wrong and was left as it is.
//!
//! The order:
//! 1. `view`, `state`, `off_limits`: read everything once, and see what cannot be
//!    read or is not right in itself. As long as there is such a thing the view is
//!    incomplete, and nothing is freed because nobody seems to use it.
//! 2. `used`: which blocks are in use. Bitmaps and counters come from that, and
//!    missing extent items are made again. All later steps allocate, so nothing goes
//!    on if extent items overlap.
//! 3. `extents`, `counts`: owners, and reference counts that are too low (only with
//!    `raise_refcounts` or `salvage`; without them repair ends there).
//! 4. `numbers`, `salvage`: next numbers; then each plain subvolume with a damaged
//!    node, or an item that is not right in itself, gets a new tree with what is left.
//! 5. `marks`: unfinished work, which is then done.
//! 6. `files`, `names`, `dirs`, `adrift`: the files of each subvolume.
//! 7. `extents`: leaks, and counts that are too high.
//! 8. `checksums`.
//! 9. The default subvolume, and a check, which is returned with the log.
//!
//! Only what was read and is not right is damage. If the device cannot read a node,
//! a salvage stops. If memory is short at some place, nothing more is committed
//! (`Store::watch_memory`) and the repair fails with `NoMem`.
//!
//! A read-only subvolume that a step changes gets a new identity in the same
//! commit or before it: the other side of a send or receive does not have what it is now.
//!
//! An encrypted subvolume whose trees cannot be walked completely (locked, being
//! deleted, or damaged) is off limits (docs/v1/ENCRYPTION.md 12). An unlocked one is
//! repaired like a plain one, but never salvaged.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use super::super::store::{
    EXT_DATA, EXT_LZ4, EXT_META, ExtentItem, RangeSet, RootSessionKeys, is_new_tree_id,
    new_tree_id, new_tree_owner, next_key, tag_tree_id,
};
use super::lost::{GoneInode, GoneNames, Leaked, LostRange};
use super::*;

mod adrift;
mod checksums;
mod counts;
mod dirs;
mod drop_tree;
mod extents;
mod files;
mod fills;
mod identity;
mod in_steps;
mod inner;
mod marks;
mod names;
mod numbers;
mod off_limits;
mod salvage;
mod state;
mod steps;
mod used;
mod view;

pub(super) use salvage::set_kind;

/// Encrypted roots repair must leave alone (see the module text).
#[derive(Default)]
struct OffLimits {
    /// Locked, or damaged (then also in `parked`).
    kept: BTreeSet<u64>,
    /// Being deleted: gone once step 2 has finished.
    deleting: BTreeSet<u64>,
    /// Traces of a root (key slots, or keyed data no readable tree maps)
    /// without a subvolume that is marked as encrypted.
    lost: BTreeSet<u64>,
    /// Those of `lost` that only extent items name. One wrong bit in such an item can do
    /// that.
    only_extents: BTreeSet<u64>,
    /// Session keys of the damaged ones that were unlocked.
    parked: Vec<(u64, RootSessionKeys)>,
    /// An extent or attribute item of a plain subvolume does not decode:
    /// which data extent it maps cannot be known.
    unread: bool,
    /// The extent tree is damaged: roots that left only data there cannot be
    /// found.
    unknown: bool,
    /// What is not right in itself, as `find_odd_items` saw it last.
    odd: view::Odd,
    /// The bitmaps show every block in use (step 2).
    space_is_right: bool,
}

/// What to do if the volume is full.
const NO_ROOM: &str = "make room and repair again";

impl OffLimits {
    /// The encrypted subvolumes that could be the real owners of what seems to be left of
    /// `id`: nobody can see now what is theirs.
    fn others_than(&self, id: u64) -> Vec<u64> {
        if !self.only_extents.contains(&id) {
            return Vec::new();
        }
        let known = self.lost.difference(&self.only_extents);
        let mut all: BTreeSet<u64> = self.kept.iter().chain(known).copied().collect();
        all.remove(&id);
        all.into_iter().collect()
    }

    /// Its tree must not be walked, nor its extents' reference counts
    /// changed.
    fn contains(&self, id: u64) -> bool {
        self.kept.contains(&id) || self.deleting.contains(&id)
    }

    /// The tree of every root can be read.
    fn roots_known(&self) -> bool {
        self.kept.is_empty() && self.deleting.is_empty() && self.lost.is_empty() && !self.unknown
    }

    /// Whatever uses a block can be seen (REPAIR 3, "The view is incomplete"). What
    /// is being deleted does not count: nobody needs its blocks.
    fn view_complete(&self) -> bool {
        self.kept.is_empty()
            && self.lost.is_empty()
            && !self.unknown
            && !self.unread
            && self.odd.is_empty()
    }

    /// What a block that nothing seems to use may belong to.
    fn hidden_user(&self) -> &'static str {
        if !self.roots_known() {
            "an encrypted subvolume that was not repaired"
        } else if !self.odd.in_root.is_empty() || !self.odd.later.is_empty() {
            "a tree that cannot be found"
        } else {
            "a file with an item that cannot be read"
        }
    }
}

/// Checksummed blocks one item maps; `enc` is the encrypted root they belong
/// to and the generation they were written in.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CsumRun {
    start: u64,
    len: u64,
    enc: Option<(u64, u64)>,
    /// The subvolume that maps it, and the inode.
    subvol: u64,
    ino: u64,
}

type SalvageBatch = Vec<(Key, Vec<u8>)>;
/// What a surviving DIR_INDEX item points at.
type IndexTarget = (u64, u8, Vec<u8>);
/// A canonical directory entry rebuilt from surviving twins.
type CanonEntry<'a> = (u64, u64, u8, &'a [u8]);

#[cfg(test)]
std::thread_local! {
    static TEST_STOP_SALVAGE_AFTER_BATCH: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    static TEST_SALVAGE_BATCH_ITEMS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    static TEST_COMMIT_EACH_STEP: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

#[cfg(test)]
impl<D: BlockDevice> Volume<D> {
    pub(crate) fn test_stop_salvage_after_batch(stop: bool) {
        TEST_STOP_SALVAGE_AFTER_BATCH.with(|value| value.set(stop));
    }

    pub(crate) fn test_set_salvage_batch_items(limit: usize) {
        TEST_SALVAGE_BATCH_ITEMS.with(|value| value.set(limit));
    }

    /// Every step of the repair of files makes a commit.
    pub(crate) fn test_commit_each_step(on: bool) {
        TEST_COMMIT_EACH_STEP.with(|value| value.set(on));
    }

    pub(crate) fn test_salvage_one(&mut self, tree: u64) -> Result<()> {
        let mut off = OffLimits::default();
        off.odd = self.find_odd_items(&off)?;
        let (mut told, mut log) = (salvage::Told::default(), RepairLog::default());
        self.salvage_one_subvolume(tree, &off, &mut told, &mut log)
    }
}

/// Repair policy (REPAIR 3).
#[derive(Clone, Copy, Debug, Default)]
pub struct RepairOptions {
    /// Raise a refcount that is too low (hides a double reference; off by
    /// default).
    pub raise_refcounts: bool,
    /// Recompute a missing checksum from the data as found, unless there are
    /// copies that differ or cannot be asked.
    pub trust_data: bool,
    /// Rebuild damaged subvolume trees from their readable leaves.
    pub salvage: bool,
    /// Give up what is left in the root tree of the subvolume, or other tree, with this
    /// number (REPAIR 3.1). A tree that can be found is never touched.
    pub drop_tree: Option<u64>,
}

/// Blocks that a file or the value of an attribute has. In the order of places.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Mapped {
    start: u64,
    len: u64,
    subvol: u64,
    ino: u64,
    /// As the owner in an extent item has it.
    offset: u64,
    generation: u64,
    lz4: bool,
}

/// Blocks in use (see `gather_users`): node -> (owner, level), node ->
/// parent pointers, mappings.
struct Users {
    nodes: BTreeMap<u64, (u64, u8)>,
    /// Node -> its generation and CRC as its parent (or the root pointer) names
    /// them: those of the copy the tree was read from. A header can be stale.
    pointers: BTreeMap<u64, (u64, u32)>,
    parents: BTreeMap<u64, u64>,
    maps: Vec<Mapped>,
    /// Damaged nodes of plain subvolumes (`Odd::damaged`).
    bad: Vec<u64>,
    /// An item that maps blocks does not decode.
    unread: bool,
}

/// Step 1's plan (see `plan_missing_extents`).
#[derive(Default)]
struct ExtentPlan {
    extra: Vec<(u64, u64, ExtentItem)>,
    protect: Vec<(u64, u64)>,
    refused: Vec<String>,
    /// Extent items to remove (`ItemPlaces`).
    strays: Vec<Key>,
    /// The same, because no extent can be there: before a right one with the same
    /// blocks is made or used.
    wrong: Vec<Key>,
    overlap: bool,
    unread: bool,
    /// More may be in use than what was found.
    incomplete: bool,
}

/// Extent items and what has none (see `item_places`).
#[derive(Default)]
struct ItemPlaces {
    /// What the items cover, without `strays`.
    items: RangeSet,
    /// The nodes of the volume's own trees, and the bitmaps.
    own: RangeSet,
    /// Items that cover only blocks of `own`.
    strays: Vec<Key>,
    /// Items where no extent can be.
    wrong: Vec<Key>,
    /// Two items overlap, or one covers a part of `own` and something else.
    overlap: bool,
}

/// What a repair did.
#[derive(Debug, Default)]
pub struct RepairLog {
    pub actions: Vec<String>,
    pub refused: Vec<String>,
    /// Data that is gone, with the files it belonged to.
    pub lost: Vec<String>,
    /// So many of them, from the first one on, were told while repair worked
    /// ([`Volume::set_tell_lost`]).
    pub lost_told: usize,
    /// Set if `salvage` stopped at a node that could not be read, or if the repair after
    /// `drop_tree` ended with an error, and says why. What was done before stays; nothing
    /// was decided from that node.
    pub stopped: Option<String>,
    /// The check after repair.
    pub after: Report,
    /// What became of `drop_tree`. Repair ended there.
    dropped: Option<core::result::Result<String, String>>,
}

/// What an inode with a mark is (`judge_marks`).
enum Mark {
    Deleted,
    Missing,
    /// Not deleted, and nothing is written behind its end.
    Live,
    /// Not deleted, and there is something to free behind its end. `linked`: its
    /// link count is not 0.
    Tail {
        linked: bool,
    },
    /// No links, but something that may hold its name cannot be read; or its own item
    /// cannot.
    Unsure,
}

/// What a tree says about one such inode.
#[derive(Default)]
struct Marked {
    exists: bool,
    /// Its item cannot be decoded.
    unread: bool,
    /// Its link count is not 0.
    linked: bool,
    named: bool,
    /// It has directory entries.
    filled: bool,
    /// Its size, and whether something is written behind that.
    end: u64,
    tail: bool,
}

/// The end of a file of `size` bytes, rounded up to a block.
fn end_of_blocks(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64).saturating_mul(BLOCK as u64)
}

/// The byte of the file at which extent `e` with key `k` ends.
fn extent_end(k: &Key, e: &FileExtent) -> u64 {
    k.offset
        .saturating_add(e.lblocks().saturating_mul(BLOCK as u64))
}

/// Whether `e` lies behind the end of a file of `size` bytes, or reaches over it.
fn reaches_over(k: &Key, e: &FileExtent, size: u64) -> bool {
    extent_end(k, e) > end_of_blocks(size)
}

/// `None` for what is damaged or missing. That the device cannot read it now,
/// or that memory is short, says nothing about it and stays an error.
pub(super) fn unless_damaged<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(x) => Ok(Some(x)),
        Err(e @ (NxfsError::Io | NxfsError::NoSpace | NxfsError::NoMem)) => Err(e),
        Err(_) => Ok(None),
    }
}

/// Directory `top` is `dir`, or `dir` is somewhere in it. `above` has pairs of a
/// directory and one that it is in; on a damaged volume that can be several, and
/// there can be circles.
fn is_above(above: &BTreeSet<(u64, u64)>, top: u64, dir: u64) -> bool {
    let mut seen = BTreeSet::from([dir]);
    let mut open = alloc::vec![dir];
    while let Some(d) = open.pop() {
        if d == top {
            return true;
        }
        for &(_, up) in above.range((d, 0)..=(d, u64::MAX)) {
            if seen.insert(up) {
                open.push(up);
            }
        }
    }
    false
}

/// The block runs an item of a subvolume tree maps. An item that does not
/// decode maps nothing here: fsck reports it.
fn push_mapped_runs(k: &Key, v: &[u8], out: &mut Vec<(u64, u64)>) -> Result<()> {
    if k.ty == T_EXTENT_DATA
        && let Some(e) = but_no_mem(FileExtent::decode(v))?
        && e.is_mapped()
    {
        out.push((e.disk_start, e.disk_len));
    } else if k.ty == T_XATTR
        && let Some((_, list)) = but_no_mem(decode_xattrs(v))?
    {
        for x in list {
            if let XValue::Extent { runs, .. } = x.value {
                out.extend(runs);
            }
        }
    }
    Ok(())
}
