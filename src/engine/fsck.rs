// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Read-only check (docs/v1/REPAIR.md): tree structure,
//! space accounting and metadata ownership. Namespace checks live in
//! `fs::check_namespace`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use super::fallible::{Noted, but_no_mem, no_mem_count, try_boxed_zero_block, try_push};
use super::format::*;
use super::fsck_windows::{LEAVES, WindowPlan};
use super::node::{Body, Node};
use super::store::{
    BackRef, EXT_LZ4, EXT_META, ExtentItem, JOINED_FILL, SLOT_WORK, Store, is_new_tree_id,
    must_join, new_tree_id, new_tree_key, new_tree_owner,
};
use crate::error::{NxfsError, Result};
use crate::format::END_SUBVOL;
use crate::format::FormatError;
use crate::format::items::check_item;
use crate::format::items::extent::ExtentRef;
use crate::format::label::LabelRef;
use crate::format::node::Tree;
use crate::format::registry::{ENCRYPTION_FEATURE, LZ4_FEATURE, SALVAGE};
use crate::storage::BlockDevice;

/// Findings of a check. Empty `problems` means the volume is consistent.
#[derive(Debug, Default)]
pub struct Report {
    pub problems: Vec<String>,
    /// Which of them are a `Severity::Leak`: their numbers.
    leaks: BTreeSet<usize>,
    pub trees: usize,
    pub nodes: u64,
    pub extents: u64,
    pub free_runs: u64,
    /// Problems not recorded once `problems` reached its cap (bounded
    /// memory on badly damaged volumes).
    pub suppressed: u64,
    /// How many of all these are of a kind that does not keep the trees from being
    /// read: names, files and data are checked all the same.
    pub(crate) apart: u64,
    /// Pending work that is normal after a crash or while handles are open
    /// (orphans, truncate tails, subvolume drops): not a problem.
    pub pending: Vec<String>,
    /// Informational notes (e.g. encrypted subvolumes whose contents are
    /// not checked without a key): not a problem.
    pub notes: Vec<String>,
    /// Generations of the valid commit slots older than the mounted one.
    /// After a crash these are a fallback if the newest slot is torn. A
    /// fallback past a newest slot whose trees are damaged needs the older
    /// slot's nodes unreused: kept within a session, and after a clean
    /// unmount until new writes reuse them (FORMAT 8).
    pub older_slots: Vec<u64>,
    /// The volume was mounted read-only from an older slot because the
    /// newest valid-CRC slot (this generation) had damaged trees.
    pub fallback_from: Option<u64>,
    #[doc(hidden)]
    pub(crate) damaged_nodes: Vec<DamagedNode>,
    /// Blocks of file data that cannot be read or are not what was written,
    /// and the files that map them: (subvolume, inode) -> how many blocks.
    pub(crate) damaged_data: BTreeSet<u64>,
    pub(crate) damaged_files: BTreeMap<(u64, u64), u64>,
    /// Memory was short during the check: it is not complete, and the volume
    /// may be in order. `problems` says only this, and what was found besides
    /// is in `notes`, as it may only come from the lack of memory.
    pub no_memory: bool,
    /// Trees of a later version. What no known tree refers to can be theirs.
    pub(crate) later: Vec<u64>,
    /// Extents that can be theirs, and their blocks.
    may_be_later: (u64, u64),
    /// The volume has a feature that this version does not know: it explains unknown
    /// numbers (COMPATIBILITY 5).
    pub(crate) explained: bool,
    /// Items that belong to it.
    pub(crate) unknown_items: u64,
    /// One of them is in a place from where extents are referred to: the root tree or a
    /// subvolume.
    pub(crate) unknown_user: bool,
    /// Blocks with a wrong checksum that no file has: the first, and how many.
    pub(crate) wrong_but_unused: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DamagedNode {
    pub tree: u64,
    /// In one word.
    pub how: &'static str,
    pub block: u64,
    pub low: Key,
    pub high: Option<Key>,
}

/// A node with `error`, in one word. (A read error is not damage: REPAIR 1.)
pub(super) fn what_it_is(error: NxfsError) -> &'static str {
    match error {
        NxfsError::Io => "unreadable",
        _ => "damaged",
    }
}

/// Most problems a report records; the others are only counted, so that a badly
/// damaged volume cannot fill the memory.
pub const MAX_PROBLEMS: usize = 1000;
pub(super) const MAX_DAMAGED_NODES: usize = 64;
/// Most files with damaged data that a report names.
pub(crate) const MAX_DAMAGED_FILES: usize = 1000;

/// Severity of a finding (REPAIR 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Structure wrong; data may be at risk.
    Corruption,
    /// Allocated but unreferenced; safe, repairable by freeing it.
    Leak,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }

    /// Record a problem that does not keep the trees from being read.
    pub(crate) fn bad_apart(&mut self, s: String) {
        self.apart = self.apart.saturating_add(1);
        self.bad(s);
    }

    /// Whether each finding so far is one of `bad_apart`.
    pub(crate) fn can_go_on(&self) -> bool {
        (self.problems.len() as u64).saturating_add(self.suppressed) == self.apart
    }

    /// The severity of `problems[i]`.
    pub fn severity(&self, i: usize) -> Severity {
        match self.leaks.contains(&i) {
            true => Severity::Leak,
            false => Severity::Corruption,
        }
    }

    /// Problems by severity.
    pub fn count(&self, sev: Severity) -> usize {
        let all = 0..self.problems.len();
        all.filter(|i| self.severity(*i) == sev).count()
    }

    /// Record something that is allocated, and nothing refers to it.
    pub(crate) fn leak(&mut self, s: String) {
        if self.problems.len() < MAX_PROBLEMS {
            self.leaks.insert(self.problems.len());
        }
        self.bad(s);
    }

    /// `what` cannot be used, because of `why`.
    pub(crate) fn odd(&mut self, what: String, why: FormatError) {
        if self.explained && matches!(why, FormatError::Unsupported { .. }) {
            self.unknown_items = self.unknown_items.saturating_add(1);
            if self.unknown_items <= MAX_PROBLEMS as u64 {
                self.notes
                    .push(format!("{what}: {why}: belongs to an unknown feature"));
            }
        } else {
            self.bad(format!("{what}: {why}"));
        }
    }

    /// The same for an item of the root tree or of a subvolume: what is unknown there can
    /// refer to extents.
    pub(crate) fn odd_user(&mut self, what: String, why: FormatError) {
        self.unknown_user |= self.explained && matches!(why, FormatError::Unsupported { .. });
        self.odd(what, why);
    }

    /// Whether a tree or an item of a later version can use extents that no known one uses.
    pub(crate) fn has_later_user(&self) -> bool {
        self.unknown_user || !self.later.is_empty()
    }

    /// Whether an extent of `blocks` that is used less than it says can belong to a
    /// tree or an item of a later version.
    pub(crate) fn may_be_later(&mut self, blocks: u64) -> bool {
        if !self.has_later_user() {
            return false;
        }
        self.may_be_later.0 += 1;
        self.may_be_later.1 += blocks;
        true
    }

    /// The notes that need the whole volume.
    pub(crate) fn sum_up(&mut self) {
        if let (extents @ 1.., blocks) = self.may_be_later {
            let mut whose: Vec<String> = self.later.iter().map(|t| format!("tree {t}")).collect();
            if self.unknown_user {
                whose.push("an unknown feature".into());
            }
            self.notes.push(format!(
                "{extents} extents ({blocks} blocks) that are used less than they say may belong to {}",
                whose.join(" or ")
            ));
        }
        if let Some((first, n)) = self.wrong_but_unused {
            self.notes.push(format!(
                "{n} blocks from {first} on do not fit their checksum, but no file has them (harmless)"
            ));
        }
    }

    /// See `no_memory`.
    #[inline(never)]
    pub(crate) fn not_complete(&mut self) {
        if self.no_memory {
            return;
        }
        self.no_memory = true;
        for p in core::mem::take(&mut self.problems) {
            self.notes.push(format!("not certain: {p}"));
        }
        self.leaks.clear();
        self.suppressed = 0;
        self.bad("not enough memory: the check is not complete, run it again".into());
    }

    /// Record a problem of data block `blk`, to name its files later.
    pub(crate) fn bad_data(&mut self, blk: u64, s: String) {
        self.damaged_data.insert(blk);
        self.bad(s);
    }

    /// Record a problem (at most `MAX_PROBLEMS`; the rest are counted).
    pub fn bad(&mut self, s: String) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(s);
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
        }
    }
}

/// Format a check report identically to CLI output (`no_std`).
pub fn format_report(report: &Report) -> String {
    use core::fmt::Write as _;
    let mut out = String::new();
    for (i, p) in report.problems.iter().enumerate() {
        if report.no_memory {
            let _ = writeln!(out, "error: {p}");
            continue;
        }
        match report.severity(i) {
            Severity::Leak => {
                let _ = writeln!(out, "leak: {p}");
            }
            Severity::Corruption => {
                let _ = writeln!(out, "CORRUPT: {p}");
            }
        }
    }
    if report.suppressed > 0 {
        let _ = writeln!(out, "... {} more problem(s) not shown", report.suppressed);
    }
    for p in &report.pending {
        let _ = writeln!(out, "pending: {p}");
    }
    for n in &report.notes {
        let _ = writeln!(out, "note: {n}");
    }
    if let Some(g) = report.fallback_from {
        let _ = writeln!(
            out,
            "WARNING: newest commit (generation {g}) cannot be read or has damaged trees; \
             checked an older commit, read-only"
        );
    }
    if !report.older_slots.is_empty() {
        let _ = writeln!(out, "older commit slots: {:?}", report.older_slots);
    }
    if report.no_memory {
        let _ = writeln!(out, "nxfs fsck: not complete");
        return out;
    }
    let _ = writeln!(
        out,
        "nxfs fsck: {} corruption finding(s), {} leak(s), {} pending",
        report.count(Severity::Corruption),
        report.count(Severity::Leak),
        report.pending.len()
    );
    out
}

/// Every tree: those whose roots are in the commit slot, and those that the root
/// tree has. The subvolumes of which a part is given back come last: if one shares a node
/// with another tree, all of that node counts, not only what the deletion has left.
pub fn tree_ids<D: BlockDevice>(s: &mut Store<D>) -> Result<Vec<u64>> {
    let mut ids = alloc::vec![ROOT_TREE, EXTENT_TREE, GROUP_TREE];
    let mut going = Vec::new();
    for (k, _) in s.range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)? {
        // (One that cannot be judged counts: whoever reads it sees what is wrong.)
        let there = is_subvol_key(&k) && !matches!(s.has_tree(k.objectid), Ok(false));
        // (A tree of a later version is not known here, and any other number is damage.)
        let csums = k.objectid == CSUM_TREE && !matches!(s.has_csum_tree(), Ok(false));
        if k.ty == T_ROOT_ITEM && k.offset == 0 && csums || there {
            match there && s.is_partly_gone(k.objectid) {
                true => going.push(k.objectid),
                false => ids.push(k.objectid),
            }
        }
        // (One that cannot be decoded names no tree.)
        if k == new_tree_key(k.objectid) && but_no_mem(s.new_tree(k.objectid))?.is_some() {
            ids.push(new_tree_id(k.objectid));
        }
    }
    if s.is_pool() {
        ids.push(DEVICE_TREE);
    }
    ids.append(&mut going);
    Ok(ids)
}

/// The device tree of a pool (POOLS 10). That groups and chunks fit is seen with the
/// groups.
#[inline(never)]
fn check_device_tree<D: BlockDevice>(s: &mut Store<D>, r: &mut Report) {
    let mut items = match s.range(DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX) {
        Ok(v) => v,
        Err(e) => {
            r.bad(format!("device tree unreadable: {e:?}"));
            return;
        }
    };
    let vol = s.item_volume();
    items.retain(
        |(k, v)| match check_item(&vol, Tree::Plain(DEVICE_TREE), *k, v) {
            Err(why @ FormatError::Unsupported { .. }) => {
                r.odd(format!("device tree: item {k:?}"), why);
                false
            }
            _ => true,
        },
    );
    if let Some(p) = s.dev.pool() {
        for what in p.check(&s.slot_bytes, &items, &[]) {
            r.bad(format!("device tree: {what}"));
        }
    }
}

/// The devices with labels and slots of their own: a name for messages, and blocks.
fn devices<D: BlockDevice>(s: &Store<D>) -> Vec<(String, u64)> {
    match s.dev.pool() {
        Some(p) => p
            .devices()
            .into_iter()
            .map(|(seat, blocks)| (format!("member {seat}: "), blocks))
            .collect(),
        None => alloc::vec![(String::new(), s.committed.total_blocks)],
    }
}

fn read_device<D: BlockDevice>(s: &Store<D>, i: usize, b: u64, buf: &mut [u8; BLOCK]) -> bool {
    let read = match s.dev.pool() {
        Some(p) => p.read_device(i, b, buf),
        None => s.dev.read_block(b, buf),
    };
    read.noted().is_ok()
}

/// The three labels of each device: good, and the same but for their places
/// (FORMAT 2).
#[inline(never)]
pub(super) fn check_labels<D: BlockDevice>(s: &mut Store<D>, r: &mut Report) -> Result<()> {
    let mut first = try_boxed_zero_block()?;
    let mut buf = try_boxed_zero_block()?;
    for (i, (name, total)) in devices(s).into_iter().enumerate() {
        let member = |b: u64| format!("{name}copy at block {b}");
        let mut good: Option<u64> = None;
        for b in label_blocks(total) {
            if !read_device(s, i, b, &mut buf) {
                r.bad_apart(format!("labels: {} unreadable", member(b)));
                continue;
            }
            let l = match LabelRef::parse(&buf, b) {
                Ok(l) => l,
                Err(e) => {
                    r.bad_apart(format!("labels: {} invalid ({e})", member(b)));
                    continue;
                }
            };
            match good.map(|g| LabelRef::parse(&first, g)) {
                None => {
                    good = Some(b);
                    first.copy_from_slice(&buf[..]);
                    if l.volume_uuid() != s.label.volume_uuid {
                        r.bad_apart(format!("labels: {} is of another volume", member(b)));
                    }
                }
                Some(Ok(g)) if g.same_as(&l) => {}
                Some(_) => r.bad_apart(format!("labels: {} differs from the first", member(b))),
            }
        }
    }
    Ok(())
}

/// Numbers in the slot that follow from items: use counts of features and the
/// flag for unfinished work.
pub(super) fn check_uses(
    slot: &CommitSlot,
    lz4: Option<u64>,
    subvols: &BTreeMap<u64, SubvolMeta>,
    r: &mut Report,
) {
    use super::fs::{SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SUBVOL_RECEIVING, SUBVOL_WORK};
    let with = |flags: u32| subvols.values().filter(|s| s.flags & flags != 0).count() as u64;
    let uses = [
        (LZ4_FEATURE, lz4, slot.counts.lz4),
        (
            ENCRYPTION_FEATURE,
            Some(with(SUBVOL_F_ENCRYPTED)),
            slot.counts.encrypted,
        ),
    ];
    for (f, there, said) in uses {
        let Some(there) = there else { continue };
        if there > 0 && !slot.incompat.has(f.bit) {
            r.bad(format!(
                "commit slot: feature {} is in use, but not set",
                f.name
            ));
        } else if there != said {
            r.bad(format!(
                "commit slot: feature {} is used {said} times, there are {there}",
                f.name
            ));
        }
    }
    if with(SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_WORK) > 0 && slot.flags & SLOT_WORK == 0 {
        r.bad("commit slot: it does not say that there is unfinished work".into());
    }
}

/// A copy of a commit slot that cannot be read: the other one is the only one left
/// of that commit, or a newer commit may be there.
#[inline(never)]
pub(super) fn check_slots_readable<D: BlockDevice>(s: &mut Store<D>, r: &mut Report) -> Result<()> {
    let mut buf = try_boxed_zero_block()?;
    for (i, (name, total)) in devices(s).into_iter().enumerate() {
        for b in (0..RING_SLOTS).flat_map(|k| slot_blocks(total, k)) {
            if !read_device(s, i, b, &mut buf) {
                r.bad_apart(format!("commit slots: {name}copy at block {b} unreadable"));
            }
        }
    }
    Ok(())
}

/// What a volume that has grown says about its old ends, and that nothing stands there
/// (FORMAT 3.3).
#[inline(never)]
pub(super) fn check_old_ends<D: BlockDevice>(s: &mut Store<D>, r: &mut Report) {
    if s.old_sizes_damaged() {
        r.bad(format!(
            "commit slot: {}",
            super::store::WhyReadOnly::OldSizesDamaged
        ));
    }
    for n in s.old_ends_in_use().unwrap_or_default() {
        r.bad_apart(format!(
            "old end at block {n}: it is not empty (the volume was made larger, and that was \
             cut off; the next mount that may write ends it)"
        ));
    }
}

/// Check options (REPAIR 2).
#[derive(Clone, Copy, Debug, Default)]
pub struct CheckOptions {
    /// Blocks per verification window, rounded down to whole block groups
    /// (at least one). Space, ownership and data checks run one window at
    /// a time, each with a fresh tree walk; per-block facts are bitmaps.
    /// 0, the default: windows with about the same number of extents, so that
    /// a large volume with few files is checked in one pass.
    pub window_blocks: u64,
}

/// The size of a window, 4 GiB, if the extent tree does not tell where the
/// extents are.
pub const DEFAULT_WINDOW_BLOCKS: u64 = 1 << 20;

/// The most free runs that the bitmaps of a window can have, and some more for a damaged
/// volume: between two of them is a block in use. Bitmaps of nobody knows whom could
/// have gigabytes of them.
pub(super) fn most_free_runs(held: usize, groups: usize) -> usize {
    let most = held.saturating_add(groups);
    #[cfg(test)]
    if TEST_NO_MORE_RUNS.get() {
        return most;
    }
    most.saturating_mul(2).saturating_add(1 << 16)
}

#[cfg(test)]
std::thread_local! {
    /// No free runs above what an undamaged volume can have.
    pub(super) static TEST_NO_MORE_RUNS: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

/// The finding for a group with which there are more.
pub(super) fn too_many_free_runs(group: u64) -> String {
    format!(
        "block group {group}: far more free runs than the blocks in use can separate; the \
         space map is not compared there"
    )
}

/// One verification window: blocks [start, end) (whole groups) and the key
/// range that selects items keyed by block address in it. The first window
/// starts at `Key::MIN` and the last ends at `Key::MAX`, so items keyed
/// outside the data region are seen (and reported) too.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub start: u64,
    pub end: u64,
    pub lo: Key,
    pub hi: Key,
    pub first: bool,
    pub last: bool,
}

impl Window {
    /// Whether block `b` belongs to this window (blocks outside the data
    /// region belong to the first or last window).
    pub fn holds(&self, b: u64) -> bool {
        (b >= self.start || self.first) && (b < self.end || self.last)
    }
}

/// The windows covering the data region for `opts`.
pub fn windows<D: BlockDevice>(s: &Store<D>, opts: &CheckOptions) -> Result<Vec<Window>> {
    let root = but_no_mem(s.root_ptr_shared(EXTENT_TREE))?
        .map(|root| Store::<D>::root_expect_pub(EXTENT_TREE, root));
    let mut plan = WindowPlan::new(opts, s.group_size(), s.alloc_end(), root, LEAVES)?;
    while plan.step::<D>(|exp| s.load_node(exp))? {}
    plan.windows()
}

/// Items of `tree` in the window's key range (the last window includes
/// `Key::MAX`, which is never a valid item).
fn window_items<D: BlockDevice>(
    s: &mut Store<D>,
    tree: u64,
    w: &Window,
) -> Result<Vec<(Key, Vec<u8>)>> {
    s.range(tree, w.lo, w.hi, usize::MAX)
}

/// What one encryption root has under `T_CRYPT_ROOT` in the root tree.
#[derive(Default)]
pub(super) struct CryptRootCheck {
    has_header: bool,
    /// Items at the offsets of slots, whatever is in them.
    slot_items: usize,
    recovery: usize,
    /// Slots that are not a recovery key, also those of an unknown type.
    others: usize,
    /// The slots that this version knows, and their commitments.
    known: Vec<(u8, [u8; 32])>,
}

/// Validate one `(root_id, T_CRYPT_ROOT, offset)` item and record it into
/// `crypt_roots`. Kept out-of-line so plain `check()` stack frames stay small.
#[inline(never)]
pub(super) fn check_crypt_root_item(
    k: Key,
    v: &[u8],
    crypt_roots: &mut BTreeMap<u64, CryptRootCheck>,
    r: &mut Report,
) -> bool {
    use crate::format::items::crypt::{
        Argon2Params, CIPHER_AES_256_GCM_SIV, CryptHeaderRef, KeySlotRef, SLOT_PASSPHRASE,
        SLOT_RECOVERY,
    };
    use crate::format::unlock::Argon2Cost;
    if k.objectid < FIRST_SUBVOL {
        return false;
    }
    let entry = crypt_roots.entry(k.objectid).or_default();
    if k.offset == 0 {
        entry.has_header = true;
        match CryptHeaderRef::parse(v) {
            Ok(h) if h.cipher() != CIPHER_AES_256_GCM_SIV => r.notes.push(format!(
                "subvolume {}: this version does not know its cipher ({})",
                k.objectid,
                h.cipher()
            )),
            Ok(_) => {}
            Err(e) => r.bad(format!("subvolume {}: key header: {e}", k.objectid)),
        }
        return true;
    }
    let slot = match KeySlotRef::parse(k.offset, v) {
        Ok(s) => s,
        Err(e) => {
            r.bad(format!(
                "subvolume {}: key slot at offset {}: {e}",
                k.objectid, k.offset
            ));
            entry.slot_items += 1;
            return true;
        }
    };
    entry.slot_items += 1;
    let Some(slot) = slot else {
        entry.others += 1;
        r.notes.push(format!(
            "subvolume {}: this version does not know key slot {}",
            k.objectid,
            k.offset - 1
        ));
        return true;
    };
    if slot.kind() == SLOT_RECOVERY {
        entry.recovery += 1;
    } else {
        entry.others += 1;
    }
    if slot.kind() == SLOT_PASSPHRASE
        && let Err(e) = Argon2Params::over(slot.params()).and_then(|p| Argon2Cost::of(&p))
    {
        r.bad(format!(
            "subvolume {}: key slot {}: {e}",
            k.objectid,
            slot.index()
        ));
    }
    entry.known.push((slot.index(), slot.commitment()));
    true
}

/// Finish cross-item validation of all encryption roots recorded in `ROOT_TREE`.
#[inline(never)]
pub(super) fn finish_crypt_root_checks(
    crypt_roots: &BTreeMap<u64, CryptRootCheck>,
    subvols: &BTreeMap<u64, SubvolMeta>,
    unlocked_encrypted: &BTreeSet<u64>,
    master_commitment: impl Fn(u64) -> Option<[u8; 32]>,
    encryption: bool,
    r: &mut Report,
) {
    // (An encrypted one that is being deleted loses its items one after the other:
    // FORMAT 7.5.)
    let is = |id: &u64, flag: u32| subvols.get(id).is_some_and(|sm| sm.flags & flag != 0);
    let encrypted = |id: &u64| is(id, super::fs::SUBVOL_F_ENCRYPTED);
    let going = |id: &u64| is(id, super::fs::SUBVOL_DELETING);
    for (&id, st) in crypt_roots {
        if !subvols.contains_key(&id) {
            r.bad(format!("crypt root {id}: no matching subvolume item"));
        } else if !encrypted(&id) {
            r.bad(format!(
                "crypt root {id}: subvolume does not have SUBVOL_F_ENCRYPTED"
            ));
        }
        // With the key, each slot is compared with it; without, with the first.
        let right = master_commitment(id);
        let first = st.known.first();
        for (slot, c) in &st.known {
            match (right, first) {
                (Some(right), _) if *c != right => r.bad(format!(
                    "subvolume {id}: key slot {slot} is not of its master key"
                )),
                (None, Some((first, right))) if c != right => r.bad(format!(
                    "subvolume {id}: key slots {first} and {slot} are not of the same master key"
                )),
                _ => {}
            }
        }
        if going(&id) {
            continue;
        }
        if !st.has_header {
            r.bad(format!(
                "crypt root {id}: slot item(s) without T_CRYPT_ROOT header at offset 0"
            ));
        }
        if st.slot_items == 0 {
            r.bad(format!(
                "crypt root {id}: T_CRYPT_ROOT header without any slot items"
            ));
        } else {
            if st.recovery != 1 {
                r.bad(format!(
                    "subvolume {id}: {} recovery keys instead of 1",
                    st.recovery
                ));
            }
            if st.others == 0 {
                r.bad(format!(
                    "subvolume {id}: no key slot but that of the recovery key"
                ));
            }
        }
    }
    for &id in subvols.keys().filter(|id| encrypted(id)) {
        if !crypt_roots.contains_key(&id) && !going(&id) && !r.later.contains(&id) {
            r.bad(format!(
                "subvolume {id}: SUBVOL_F_ENCRYPTED set without T_CRYPT_ROOT item"
            ));
        }
        if !unlocked_encrypted.contains(&id) && !r.later.contains(&id) {
            r.notes
                .push(format!("subvolume {id}: encrypted, contents not checked"));
        }
    }
    if (!crypt_roots.is_empty() || subvols.keys().any(encrypted)) && !encryption {
        r.bad("crypt root present without the feature encryption".into());
    }
}

/// Summary of one `T_SUBVOL` item kept for structural checks.
#[derive(Clone, Copy)]
pub(super) struct SubvolMeta {
    pub(super) flags: u32,
    pub(super) root: TreePtr,
}

/// One item of a subvolume, right in itself.
#[inline(never)]
fn check_subvol_item<D: BlockDevice>(
    s: &mut Store<D>,
    id: u64,
    item: &[u8],
    subvols: &mut BTreeMap<u64, SubvolMeta>,
    r: &mut Report,
) {
    use super::fs::{SUBVOL_READ_ONLY, SUBVOL_RECEIVING};
    use crate::format::items::subvol::SubvolRef;
    // One at or past it would be handed out again by the next snapshot.
    let next = s.peek_next_subvol_id();
    if id >= next {
        r.bad(format!(
            "root tree: subvolume {id} is not below the next subvolume id {next}"
        ));
    }
    let sv = match super::fs::SubvolItem::decode(item, id, s.later()) {
        Ok(sv) => sv,
        // (With the keys of another one: `SubvolRef::status`.)
        Err(NxfsError::NotSupported) if s.later() => {
            r.later.push(id);
            r.notes
                .push(format!("subvolume {id}: of a later version, not checked"));
            if let Ok(item) = SubvolRef::parse(item) {
                let (flags, root) = (item.flags(), item.tree().0);
                subvols.insert(id, SubvolMeta { flags, root });
            }
            return;
        }
        Err(e) => {
            r.bad(format!(
                "root tree: subvolume {id}: its fields contradict each other ({e:?})"
            ));
            return;
        }
    };
    if sv.flags & SUBVOL_RECEIVING != 0 && sv.flags & SUBVOL_READ_ONLY != 0 {
        r.bad(format!(
            "root tree: subvolume {id} is read-only, and still being received"
        ));
    }
    let vol = s.item_volume();
    if let Some(field) = SubvolRef::over(item).ok().and_then(|i| i.odd_field(&vol)) {
        let field = field.trim_start_matches("subvolume: ");
        r.bad_apart(format!(
            "root tree: subvolume {id}: wrong value in its item: {field}"
        ));
    }
    subvols.insert(
        id,
        SubvolMeta {
            flags: sv.flags,
            root: sv.root,
        },
    );
}

/// Structural and space check of the committed state.
pub fn check<D: BlockDevice>(s: &mut Store<D>) -> Report {
    check_with(s, &CheckOptions::default())
}

/// Structural and space check, one window of block groups at a time.
/// Memory: per-group counters, the window's items and nodes, and a "seen"
/// bitmap of 1 bit per metadata block for each tree walk.
pub fn check_with<D: BlockDevice>(s: &mut Store<D>, opts: &CheckOptions) -> Report {
    let before = no_mem_count();
    let mut r = check_inner(s, opts);
    if no_mem_count() != before {
        r.not_complete();
    }
    r
}

#[inline(never)]
fn check_inner<D: BlockDevice>(s: &mut Store<D>, opts: &CheckOptions) -> Report {
    let mut r = Report {
        explained: s.item_volume().later,
        ..Report::default()
    };
    if s.in_txn() {
        r.bad("check called inside a transaction".into());
        return r;
    }
    // Without memory (which is noted) the report is not complete.
    if check_labels(s, &mut r)
        .and_then(|()| check_slots_readable(s, &mut r))
        .is_err()
    {
        return r;
    }
    check_old_ends(s, &mut r);
    r.older_slots = s.older_slot_generations();
    r.fallback_from = s.fallback_from();
    let ids = match tree_ids(s) {
        Ok(v) => v,
        Err(e) => {
            r.bad(format!("root tree unreadable: {e:?}"));
            return r;
        }
    };
    // Root tree contents: core root items, subvolumes, default subvolume,
    // received-identity items and encryption
    // roots.
    let mut root_subvols: BTreeMap<u64, SubvolMeta> = BTreeMap::new();
    let mut names: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    let mut received_items: Vec<u64> = Vec::new();
    let mut salvaged: Vec<u64> = Vec::new();
    let mut crypt_roots: BTreeMap<u64, CryptRootCheck> = BTreeMap::new();
    let next = s.peek_next_subvol_id();
    if next > END_SUBVOL {
        r.bad(format!(
            "next subvolume id {next} is no number of a subvolume"
        ));
    }
    match s.range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX) {
        Ok(items) => {
            let vol = s.item_volume();
            for (k, v) in items {
                // (That says more about what is wrong with a key slot.)
                if k.ty == T_CRYPT_ROOT && check_crypt_root_item(k, &v, &mut crypt_roots, &mut r) {
                    continue;
                }
                if let Err(why) = check_item(&vol, Tree::Plain(ROOT_TREE), k, &v) {
                    r.odd_user(format!("root tree: item {k:?}"), why);
                    continue;
                }
                match k.ty {
                    T_ROOT_ITEM if k.objectid != CSUM_TREE => {
                        r.later.push(k.objectid);
                        r.notes.push(format!(
                            "tree {}: of a later version, not checked",
                            k.objectid
                        ));
                    }
                    T_SUBVOL => {
                        check_subvol_item(s, k.objectid, &v, &mut root_subvols, &mut r);
                        // (FORMAT 7.1: the second one could not be found by its name.)
                        let name = crate::format::items::subvol::SubvolRef::parse(&v)
                            .map_or(&[][..], |i| i.name());
                        let known = root_subvols.contains_key(&k.objectid);
                        if known && let Some(first) = names.insert(name.to_vec(), k.objectid) {
                            r.bad_apart(format!(
                                "root tree: subvolumes {first} and {} have the same name",
                                k.objectid
                            ));
                        }
                    }
                    T_RECEIVED => received_items.push(k.objectid),
                    SALVAGE => salvaged.push(k.objectid),
                    _ => {}
                }
            }
        }
        Err(e) => r.bad(format!("root tree unreadable: {e:?}")),
    }
    for sv_id in &received_items {
        match root_subvols.get(sv_id) {
            Some(sm) if sm.flags & super::fs::SUBVOL_RECEIVING == 0 => {}
            Some(_) => r.bad(format!(
                "root tree: T_RECEIVED item for subvolume {sv_id} still flagged RECEIVING"
            )),
            None => r.bad(format!(
                "root tree: T_RECEIVED item for missing subvolume {sv_id}"
            )),
        }
    }
    for id in salvaged {
        if root_subvols.contains_key(&id) {
            r.pending.push(format!(
                "a salvage of subvolume {id} is not finished; run repair with --salvage again"
            ));
        } else {
            r.bad(format!(
                "root tree: item SALVAGE for missing subvolume {id}"
            ));
        }
    }
    let encrypted_subvols: BTreeSet<u64> = root_subvols
        .iter()
        .filter(|&(_, sm)| sm.flags & super::fs::SUBVOL_F_ENCRYPTED != 0)
        .map(|(&id, _)| id)
        .collect();
    let unlocked_encrypted: BTreeSet<u64> = root_subvols
        .iter()
        .filter(|&(&id, sm)| {
            sm.flags & super::fs::SUBVOL_F_ENCRYPTED != 0
                && sm.flags & super::fs::SUBVOL_DELETING == 0
                && s.is_root_unlocked(id)
        })
        .map(|(&id, _)| id)
        .collect();
    let locked_encrypted: BTreeSet<u64> = encrypted_subvols
        .difference(&unlocked_encrypted)
        .copied()
        .collect();
    finish_crypt_root_checks(
        &crypt_roots,
        &root_subvols,
        &unlocked_encrypted,
        |id| s.key_commitment(id),
        s.committed.incompat.has(ENCRYPTION_FEATURE.bit),
        &mut r,
    );
    // An encrypted default subvolume makes the volume unmountable.
    if !encrypted_subvols.is_empty()
        && let Ok(Some(v)) = s.get(ROOT_TREE, &Key::new(0, T_DEFAULT_SUBVOL, 0))
        && v.len() >= 8
        && encrypted_subvols.contains(&get_u64(&v, 0))
    {
        r.bad(format!(
            "default subvolume {} is encrypted (a volume mounts with a plain one)",
            get_u64(&v, 0)
        ));
    }
    // The default subvolume, not necessarily 256 (256 may
    // be deleted after a rollback), must exist and be live.
    if let Err(e) = s.committed_default_subvol() {
        r.bad(format!(
            "default subvolume missing, deleting or malformed: {e:?}"
        ));
    }
    r.trees = ids.len();
    if s.is_pool() {
        check_device_tree(s, &mut r);
    }

    let data_end = s.data_end();
    let g = u64::from(s.label.block_group_blocks);
    if g == 0 {
        r.bad("label: block group size 0".into());
        return r;
    }
    let gid = |x: u64| x / g;
    let in_region = |a: u64, l: u64| {
        a >= FIRST_DATA_BLOCK && l > 0 && a.checked_add(l).is_some_and(|e| e <= data_end)
    };

    // Block groups (without their bits).
    let mut groups: Vec<(Key, Vec<u8>)> = Vec::new();
    let mut spaces: Vec<(u64, u64)> = Vec::new();
    // (And the old ends of a volume that has grown.)
    let mut bitmaps: Vec<(u64, u64)> = Vec::new();
    let vol = s.item_volume();
    match s.range(GROUP_TREE, Key::MIN, Key::MAX, usize::MAX) {
        Ok(items) => {
            for (k, v) in items {
                if let Err(why @ FormatError::Unsupported { .. }) =
                    check_item(&vol, Tree::Plain(GROUP_TREE), k, &v)
                {
                    r.odd(format!("group tree: item {k:?}"), why);
                    continue;
                }
                match s.decode_group(&k, &v) {
                    Ok(b) => {
                        bitmaps.push(b.bitmaps(g));
                        let (from, to) = s.space_of(b.start, b.len);
                        spaces.push((from, to));
                        bitmaps.extend(s.old_runs(from, to).map(|(s, e)| (s, e - s)));
                        groups.push((k, v));
                    }
                    Err(_) => r.bad(format!("block group {k:?}: malformed item")),
                }
            }
        }
        Err(e) => r.bad(format!("group tree unreadable: {e:?}")),
    }
    bitmaps.sort_unstable();
    // Each chunk of a pool is a group (POOLS 3).
    let mut expected = s.expected_groups();
    if s.is_pool()
        && let Ok(items) = s.range(DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX)
    {
        let chunks = items.iter().filter(|(k, _)| k.ty == T_CHUNK);
        expected = chunks.map(|(k, _)| (k.objectid, k.offset)).collect();
    }
    let there: BTreeSet<(u64, u64)> = groups.iter().map(|(k, _)| (k.objectid, k.offset)).collect();
    let expected: BTreeSet<(u64, u64)> = expected.into_iter().collect();
    for (gs, gl) in expected.difference(&there) {
        r.bad(format!("block group ({gs}, {gl}) is missing"));
    }
    for (gs, gl) in there.difference(&expected) {
        r.bad(format!("block group ({gs}, {gl}): wrong place or size"));
    }
    let space_end = spaces.last().map_or(0, |x| x.1);
    // The next block of group space at or after `c`.
    let skip_gap = |c: u64| -> u64 {
        let next = spaces.get(spaces.partition_point(|&(_, end)| end <= c));
        next.map_or(c, |&(from, _)| c.max(from))
    };

    // Per window: every tree walked (nodes validated against their parents
    // by `load`), the window's extents and free runs, the space partition
    // (cursor carried across windows), group usage and metadata ownership.
    // Nodes may be shared only between subvolume trees (snapshots).
    let mut used = 0u64;
    let mut cur = 0;
    let mut seen_counts = SeenCounts::default();
    let Ok(wins) = windows(s, opts) else {
        r.not_complete();
        return r;
    };
    for (wi, w) in wins.iter().enumerate() {
        // Nodes of this window: owner/level and parent pointers.
        let mut meta: BTreeMap<u64, (u64, u8)> = BTreeMap::new();
        let mut parents: BTreeMap<u64, u64> = BTreeMap::new();
        // The generation and the CRC that the pointer to each node has.
        let mut pointers: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
        // The nodes of the volume's own trees, with the tree, also damaged ones:
        // they have no extent items.
        let own = RefCell::new(Vec::<(u64, u64)>::new());
        let mut seen = super::store::BlockBits::default();
        let mut nodes = 0u64;
        for &t in &ids {
            if locked_encrypted.contains(&t) {
                if wi == 0
                    && let Some(sm) = root_subvols.get(&t)
                    && sm.flags & super::fs::SUBVOL_DELETING == 0
                    && let Err(err) = s.check_closed_root(t, &sm.root)
                {
                    r.bad(format!(
                        "tree {t}: {} encrypted root node {} ({err:?})",
                        what_it_is(err),
                        sm.root.block
                    ));
                }
                continue;
            }
            let mut bad_share = false;
            // (Of one that is being deleted, only a part is walked; `Store::rest_of`.)
            let goes = super::fs::SUBVOL_DELETING | super::fs::SUBVOL_RECEIVING;
            let deleted = |sm: &SubvolMeta| sm.flags & goes != 0;
            let whole_tree = !root_subvols.get(&t).is_some_and(deleted) && !s.is_going(t);
            let mut fills = (wi == 0 && whole_tree).then(Fills::default);
            if let Ok(root) = s.root_ptr_shared(t) {
                pointers.insert(root.block, (root.generation, root.crc));
                seen_counts.height(t, root.level);
                if fills.is_some() && root.fill != 0 {
                    r.bad(format!("tree {t}: the pointer to its root has a fill"));
                }
            }
            let (mut wrong_fills, mut apart) = (Vec::new(), Vec::new());
            let before = nodes;
            let whole = Cell::new(true);
            // (What an unknown item uses must be known before the extents are judged.)
            let item_vol = (r.explained && t >= FIRST_SUBVOL).then(|| s.item_volume());
            let kind = match unlocked_encrypted.contains(&t) {
                true => Tree::Encrypted(t),
                false => Tree::Plain(t),
            };
            let mut unknown = false;
            let res = s.walk_shared_resilient(
                t,
                &mut seen,
                &mut |b, n, first| {
                    if first {
                        nodes += 1;
                    } else if t < FIRST_SUBVOL || n.owner < FIRST_SUBVOL {
                        bad_share = true;
                    }
                    if w.holds(b) && is_volume_tree(t) {
                        own.borrow_mut().push((b, t));
                    } else if w.holds(b) {
                        *parents.entry(b).or_default() += 1;
                        if first {
                            meta.insert(b, (n.owner, n.level));
                        }
                    }
                    child_pointers(n, w, &mut pointers);
                    if let (Some(vol), Body::Leaf(items)) = (&item_vol, &n.body) {
                        unknown |= items.iter().any(|(k, v)| {
                            matches!(
                                check_item(vol, kind, *k, v),
                                Err(FormatError::Unsupported { .. })
                            )
                        });
                    }
                    if let Some(said) = fills.as_mut().and_then(|f| f.visit(b, n, first))
                        && wrong_fills.len() < MAX_DAMAGED_NODES
                    {
                        wrong_fills.push((b, said, n.fill()));
                    }
                    if wi == 0 && first && apart.len() < MAX_DAMAGED_NODES {
                        apart.extend(unjoined(t, n).map(|(_, l, r, bytes)| (l, r, bytes)));
                    }
                    Ok(())
                },
                &mut |exp, error| {
                    whole.set(false);
                    if is_volume_tree(t) && w.holds(exp.block) {
                        own.borrow_mut().push((exp.block, t));
                    }
                    if wi == 0 && is_new_tree_id(t) {
                        r.pending.push(format!(
                            "damaged node {} in the new tree of the unfinished salvage of subvolume {} ({error:?})",
                            exp.block,
                            new_tree_owner(t)
                        ));
                    } else if wi == 0 {
                        let high = exp
                            .high
                            .map_or_else(|| "+infinity".into(), |k| format!("{k:?}"));
                        let blocks = match t {
                            EXTENT_TREE | GROUP_TREE | CSUM_TREE => {
                                let end = exp.high.map_or_else(
                                    || "+infinity".into(),
                                    |k| alloc::format!("{}", k.objectid),
                                );
                                alloc::format!(
                                    ", affected block range {}..{end}",
                                    exp.low.objectid
                                )
                            }
                            _ => String::new(),
                        };
                        let how = what_it_is(error);
                        r.bad(format!(
                            "tree {t}: {how} node {} (level {}, key range {:?}..{high}{blocks}, {error:?})",
                            exp.block, exp.level, exp.low
                        ));
                        if r.damaged_nodes.len() < MAX_DAMAGED_NODES {
                            r.damaged_nodes.push(DamagedNode {
                                tree: t,
                                how,
                                block: exp.block,
                                low: exp.low,
                                high: exp.high,
                            });
                        } else {
                            r.suppressed = r.suppressed.saturating_add(1);
                        }
                    }
                },
            );
            r.unknown_user |= unknown;
            if is_volume_tree(t) && wi == 0 {
                let n = (whole.get() && res.is_ok()).then_some(nodes - before);
                seen_counts.nodes.insert(t, n);
            }
            for (b, said, is) in wrong_fills {
                r.bad(format!(
                    "tree {t}: node {b} uses {is} bytes, its pointer says {said}"
                ));
            }
            for (left, right, bytes) in apart {
                r.bad(format!(
                    "tree {t}: nodes {left} and {right} use {bytes} bytes together, and should be one"
                ));
            }
            // Walk failures and sharing are reported once (first window).
            if wi == 0 {
                if let Err(e) = res
                    && !(e == NxfsError::NotSupported && r.later.contains(&t))
                {
                    r.bad(format!("tree {t}: root lookup failed ({e:?})"));
                }
                if bad_share {
                    r.bad(format!("tree {t}: node shared outside subvolume trees"));
                }
            }
            // Unlocked encrypted subvolumes also own an internal data-tag tree
            // whose `NXE1` nodes have `EXT_META` extents with `owner = t`.
            if unlocked_encrypted.contains(&t) {
                walk_unlocked_tag_tree(
                    s,
                    t,
                    w,
                    wi == 0,
                    &mut TagWalkState {
                        seen: &mut seen,
                        nodes: &mut nodes,
                        parents: &mut parents,
                        meta: &mut meta,
                        pointers: &mut pointers,
                        counts: &mut seen_counts,
                    },
                    &mut r,
                );
            }
        }
        if wi == 0 {
            r.nodes = nodes;
        }

        // Extents of this window.
        let mut extents: Vec<(u64, u64, ExtentItem)> = Vec::new();
        // Those of an unknown kind only take up space.
        let mut later: Vec<(u64, u64)> = Vec::new();
        match window_items(s, EXTENT_TREE, w) {
            Ok(items) => {
                seen_counts.extents += items.len() as u64;
                let lz4 = |v: &[u8]| ExtentRef::over(v).is_ok_and(|e| e.flags() & EXT_LZ4 != 0);
                seen_counts.lz4 += items.iter().filter(|(_, v)| lz4(v)).count() as u64;
                for (k, v) in items {
                    match k.ty {
                        T_EXTENT => {
                            if let Err(why) = check_item(&vol, Tree::Plain(EXTENT_TREE), k, &v) {
                                if r.explained && matches!(why, FormatError::Unsupported { .. }) {
                                    later.push((k.objectid, k.offset));
                                }
                                r.odd(format!("extent {k:?}: bad item"), why);
                            }
                            // (One that does not fit the volume is judged below, too.)
                            if let Ok(e) = ExtentItem::decode(&k, &v) {
                                extents.push((k.objectid, k.offset, e));
                            }
                        }
                        _ => {
                            if let Err(why) = check_item(&vol, Tree::Plain(EXTENT_TREE), k, &v) {
                                r.odd(format!("extent tree: unexpected key {k:?}"), why);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                seen_counts.nodes.insert(EXTENT_TREE, None);
                r.bad(format!("extent tree unreadable: {e:?}"));
            }
        }
        r.extents += extents.len() as u64;

        // Bounds first (crafted values: never an overflow).
        extents.retain(|&(a, l, _)| {
            let ok = in_region(a, l);
            if !ok {
                r.bad(format!("extent ({a},{l}) outside the data region"));
            }
            ok
        });
        // Every extent lies inside one block group (FORMAT 7.2; the
        // allocator and repair never cross one). This also means the data
        // pass, which runs only on a structurally clean volume, never sees
        // an extent spanning two windows.
        for &(a, l, _) in &extents {
            if gid(a) != gid(a + l - 1) {
                r.bad(format!("extent ({a},{l}) crosses a block group"));
            }
        }
        let mut own = own.into_inner();
        own.sort_unstable();
        own.dedup();
        own.retain(|&(b, tree)| {
            let ok = in_region(b, 1);
            if !ok {
                r.bad(format!("tree {tree}: node {b} outside the data region"));
            }
            ok
        });
        // The bitmaps of the groups in this window: what they show as free.
        let mut free: Vec<(u64, u64)> = Vec::new();
        let held: Vec<(u64, u64)> = extents
            .iter()
            .map(|&(a, l, _)| (a, l))
            .chain(later.into_iter().filter(|&(a, l)| in_region(a, l)))
            .chain(bitmaps.iter().copied().filter(|b| w.holds(b.0)))
            .chain(own.iter().map(|&(b, _)| (b, 1)))
            .collect();
        let here = groups.iter().filter(|(k, _)| w.holds(k.objectid));
        let most = most_free_runs(held.len(), here.clone().count());
        for (k, v) in here {
            let b = match s.group_on_disk(k, v) {
                Ok(b) => b,
                Err(e) => {
                    r.bad(format!("block group {}: not checked ({e:?})", k.objectid));
                    continue;
                }
            };
            if let Some(fault) = s.group_fault(&b) {
                r.bad(format!("block group {}: {fault}", b.start));
            }
            let (mut at, end) = s.space_of(b.start, b.len);
            let counted = if b.has_lost_bits() {
                // Everything that nothing uses is free, for all that is known.
                let mut taken = super::store::RangeSet::default();
                for &(a, l) in held.iter().filter(|x| gid(x.0) == gid(b.start)) {
                    taken.insert(a, l);
                }
                while at < end {
                    let (from, to) = taken.first_overlap(at, end).unwrap_or((end, end));
                    if at < from {
                        free.push((at, from - at));
                    }
                    at = to;
                }
                taken.blocks()
            } else {
                while free.len() <= most
                    && let Some((from, to)) = b.free_run(at, end, u64::MAX)
                {
                    free.push((from, to - from));
                    if free.len() > most {
                        r.bad(too_many_free_runs(b.start));
                    }
                    at = to;
                }
                s.counted(&b)
            };
            used = used.saturating_add(b.used);
            if b.used != counted {
                r.bad(format!(
                    "block group {}: the item counts {} used blocks, there are {counted}",
                    b.start, b.used
                ));
            }
        }
        r.free_runs += free.len() as u64;

        // Extents, the volume's own nodes, bitmaps and free runs partition the group space exactly.
        let too_many = free.len() > most;
        if too_many {
            cur = cur.max(w.end.min(space_end));
            free = Vec::new();
        }
        let mut all: Vec<(u64, u64, bool)> = held
            .iter()
            .filter(|_| !too_many)
            .map(|&(a, l)| (a, l, true))
            .chain(free.iter().map(|&(a, l)| (a, l, false)))
            .collect();
        all.sort_unstable();
        for &(a, l, is_ext) in &all {
            cur = skip_gap(cur);
            if a != cur {
                let what = if is_ext { "blocks in use" } else { "free run" };
                let at = format!("space map: {what} at {a} (expected {cur})");
                match a < cur {
                    true => r.bad(format!("{at}: overlap (double allocation)")),
                    false => r.leak(format!("{at}: gap (leak)")),
                }
            }
            cur = cur.max(a + l);
        }

        // Typed pools: metadata extents only in metadata or
        // mixed space (device-tree nodes in system chunks), data extents
        // only in data or mixed space; raidz data extents start on a row
        // boundary and span whole rows (or end at the chunk's end).
        use super::store::{KIND_DATA, KIND_META, KIND_MIXED, KIND_SYS};
        for &(b, tree) in own.iter().filter(|_| s.is_pool()) {
            let (kind, typed) = s.zone_kind(b);
            let ok = match kind {
                KIND_SYS => tree == DEVICE_TREE,
                k => k == KIND_MIXED || k == KIND_META,
            };
            if (typed || kind == KIND_SYS) && !ok {
                r.bad(format!(
                    "tree {tree}: node {b}: wrong kind of space for its contents"
                ));
            }
        }
        for &(a, l, e) in &extents {
            let (kind, typed) = s.zone_kind(a);
            let meta = e.flags & EXT_META != 0;
            let ok = match (meta, kind) {
                (true, k) => k == KIND_MIXED || k == KIND_META,
                (false, k) => k == KIND_MIXED || k == KIND_DATA,
            };
            if s.is_pool() && (typed || kind == KIND_SYS) && !ok {
                r.bad(format!(
                    "extent ({a},{l}): wrong kind of space for its contents"
                ));
            }
            if let Some((cs, cl, d)) = s.raidz_at(a)
                && ((a - cs) % d != 0 || (l % d != 0 && a + l != cs + cl))
            {
                r.bad(format!("extent ({a},{l}): not whole raidz rows"));
            }
        }

        // Metadata ownership: every node of a subvolume or tag tree has exactly one metadata extent
        // with the right owner and level; every metadata extent is a live
        // node. Locked encrypted subvolumes cannot be walked, so their
        // `EXT_META` extents are verified by the open part of their nodes
        // instead of parent-pointer matching.
        let mut meta_ext: BTreeSet<u64> = BTreeSet::new();
        for &(a, l, e) in &extents {
            if e.flags & EXT_META != 0 {
                match (l, e.backref) {
                    (1, BackRef::Meta { owner, level }) => {
                        meta_ext.insert(a);
                        if is_volume_tree(owner) {
                            r.bad(format!(
                                "meta extent {a}: of tree {owner}, whose nodes have no extent items"
                            ));
                            continue;
                        }
                        if locked_encrypted.contains(&owner) {
                            if let Some(sm) = root_subvols.get(&owner)
                                && sm.flags & super::fs::SUBVOL_DELETING == 0
                            {
                                let root = (sm.root.block == a).then_some(&sm.root);
                                let at = (a, level, e.generation);
                                if let Err(err) = s.check_closed(owner, at, e.crc, root) {
                                    r.bad(format!(
                                        "meta extent {a}: invalid encrypted node for tree {owner} ({err:?})"
                                    ));
                                }
                                if e.refcount == 0 {
                                    r.bad(format!(
                                        "meta extent {a}: zero refcount on locked encrypted tree {owner}"
                                    ));
                                }
                            }
                            continue;
                        }
                        let p = parents.get(&a).copied().unwrap_or(0);
                        let more = e.refcount > p && r.may_be_later(1);
                        match meta.get(&a) {
                            None if more => {}
                            Some(&(o, lv)) if o == owner && lv == level => {}
                            Some(&(o, lv)) => r.bad(format!(
                                "meta extent {a}: backref ({owner},{level}) but node is ({o},{lv})"
                            )),
                            None if p == 0 => {
                                r.leak(format!("meta extent {a}: no live node (leak)"));
                            }
                            None => r.bad(format!("meta extent {a}: no live node")),
                        }
                        // Scrub and a rebuild know a current copy of an
                        // encrypted node by it.
                        if let Some(&(g, crc)) = pointers.get(&a)
                            && meta.contains_key(&a)
                        {
                            if g != e.generation {
                                r.bad(format!(
                                    "meta extent {a}: generation {} but the node has {g}",
                                    e.generation
                                ));
                            }
                            if crc != e.crc {
                                r.bad(format!(
                                    "meta extent {a}: CRC {:#010x} but the node has {crc:#010x}",
                                    e.crc
                                ));
                            }
                        }
                        // (Of a leak all is said.)
                        let leak = p == 0 && !meta.contains_key(&a);
                        if e.refcount != p && !more && !leak {
                            r.bad(format!(
                                "meta extent {a}: refcount {} but {p} parent pointers",
                                e.refcount
                            ));
                        }
                    }
                    _ => r.bad(format!("meta extent ({a},{l}): bad length or backref")),
                }
            }
        }
        for (&id, sm) in &root_subvols {
            if locked_encrypted.contains(&id)
                && sm.flags & super::fs::SUBVOL_DELETING == 0
                && w.holds(sm.root.block)
                && !meta_ext.contains(&sm.root.block)
            {
                r.bad(format!(
                    "node {}: no metadata extent for locked encrypted root {id}",
                    sm.root.block
                ));
            }
        }
        for b in meta.keys() {
            if !meta_ext.contains(b) {
                r.bad(format!(
                    "node {b}: no metadata extent (would be reallocated)"
                ));
            }
        }
    }
    seen_counts.compare(&s.committed.counts, &mut r);
    let whole = matches!(seen_counts.nodes.get(&EXTENT_TREE), Some(Some(_)));
    let lz4 = whole.then_some(seen_counts.lz4);
    check_uses(&s.committed, lz4, &root_subvols, &mut r);
    let cur = skip_gap(cur);
    if cur != space_end {
        r.bad(format!("space map ends at {cur}, expected {space_end}"));
    }
    if used != s.committed.total_used_blocks {
        r.bad(format!(
            "block groups count {used} used blocks, commit slot says {}",
            s.committed.total_used_blocks
        ));
    }
    r
}

struct TagWalkState<'a> {
    seen: &'a mut super::store::BlockBits,
    nodes: &'a mut u64,
    parents: &'a mut BTreeMap<u64, u64>,
    meta: &'a mut BTreeMap<u64, (u64, u8)>,
    pointers: &'a mut BTreeMap<u64, (u64, u32)>,
    counts: &'a mut SeenCounts,
}

/// The numbers of the slot about trees (FORMAT 3.1), as the check finds them.
#[derive(Default)]
pub(super) struct SeenCounts {
    /// Volume tree -> its nodes, if all of it could be read.
    pub(super) nodes: BTreeMap<u64, Option<u64>>,
    pub(super) extents: u64,
    pub(super) lz4: u64,
    pub(super) heights: [u8; 2],
}

impl SeenCounts {
    pub(super) fn height(&mut self, tree: u64, level: u8) {
        if !is_volume_tree(tree) {
            let h = &mut self.heights[usize::from(super::store::is_tag_tree_id(tree))];
            *h = (*h).max(level + 1);
        }
    }

    pub(super) fn compare(&self, slot: &TreeCounts, r: &mut Report) {
        for (said, tree) in slot.nodes.iter().zip(1u64..) {
            let there = self.nodes.get(&tree).copied().unwrap_or(Some(0));
            if there.is_some_and(|n| n != *said) {
                r.bad(format!(
                    "commit slot: tree {tree} has {said} nodes, there are {}",
                    there.unwrap_or(0)
                ));
            }
        }
        let whole = matches!(self.nodes.get(&EXTENT_TREE), Some(Some(_)));
        if whole && self.extents != slot.extents {
            r.bad(format!(
                "commit slot: {} items in the extent tree, there are {}",
                slot.extents, self.extents
            ));
        }
        // (They may be too large.)
        let kinds = ["subvolume", "tag"];
        for ((said, seen), kind) in slot.heights.iter().zip(self.heights).zip(kinds) {
            if *said < seen {
                r.bad(format!(
                    "commit slot: {kind} trees of height {said}, there is one of {seen}"
                ));
            }
        }
    }
}

/// What pointers say about how full their nodes are (FORMAT 4), compared while
/// a tree is walked. Only the pointers beside the present path are kept.
#[derive(Default)]
pub(super) struct Fills(BTreeMap<u64, u16>);

impl Fills {
    /// The number in the pointer, if the node is not so full.
    pub(super) fn visit(&mut self, block: u64, n: &Node, first: bool) -> Option<u16> {
        if first && let Body::Internal(children) = &n.body {
            self.0
                .extend(children.iter().map(|(_, p)| (p.block, p.fill)));
        }
        self.0.remove(&block).filter(|&said| said != n.fill())
    }
}

/// Neighbours below `n`, a node of `tree`, that should be one node (SPACE 5): the
/// first key of the left one, both blocks, and how many bytes they use.
pub(super) fn unjoined(tree: u64, n: &Node) -> impl Iterator<Item = (Key, u64, u64, usize)> {
    let children = match &n.body {
        Body::Internal(children) if must_join(tree) => &children[..],
        _ => &[],
    };
    children.windows(2).filter_map(|two| {
        let (l, r) = (&two[0].1, &two[1].1);
        let bytes = usize::from(l.fill) + usize::from(r.fill);
        (bytes <= JOINED_FILL).then_some((two[0].0, l.block, r.block, bytes))
    })
}

/// Where the pointers of `tree` have a wrong `fill`, and where neighbours should
/// have been joined: the first key of each such node. What cannot be read is left
/// out.
#[inline(never)]
pub(crate) fn odd_nodes<D: BlockDevice>(s: &mut Store<D>, tree: u64) -> Result<[Vec<Key>; 2]> {
    let (mut fills, mut wrong, mut apart) = (Fills::default(), Vec::new(), Vec::new());
    if s.root_ptr_shared(tree)?.fill != 0 {
        try_push(&mut wrong, Key::MIN)?;
    }
    s.walk_shared_resilient(
        tree,
        &mut BTreeSet::new(),
        &mut |b, n, first| {
            if fills.visit(b, n, first).is_some() {
                try_push(&mut wrong, n.low)?;
            }
            for (key, ..) in unjoined(tree, n) {
                try_push(&mut apart, key)?;
            }
            Ok(())
        },
        &mut |_, _| {},
    )?;
    Ok([wrong, apart])
}

/// Note what `n` says of its children in window `w`: generation and CRC.
pub(super) fn child_pointers(n: &Node, w: &Window, out: &mut BTreeMap<u64, (u64, u32)>) {
    if let Body::Internal(children) = &n.body {
        let here = children.iter().filter(|(_, p)| w.holds(p.block));
        out.extend(here.map(|(_, p)| (p.block, (p.generation, p.crc))));
    }
}

/// Out-of-line tag-tree walk for an unlocked encrypted subvolume so plain
/// `fsck` frames pay zero stack overhead. Rejects duplicate/shared tag-tree
/// node pointers (no snapshots share tag trees in E2).
#[inline(never)]
fn walk_unlocked_tag_tree<D: BlockDevice>(
    s: &mut Store<D>,
    t: u64,
    w: &Window,
    first_window: bool,
    st: &mut TagWalkState<'_>,
    r: &mut Report,
) {
    match s.tag_tree_root(t) {
        Ok(Some(_)) => {
            let tt = super::store::tag_tree_id(t);
            let mut dup_node = false;
            let mut fills = first_window.then(Fills::default);
            if let Ok(root) = s.root_ptr_shared(tt) {
                st.pointers.insert(root.block, (root.generation, root.crc));
                st.counts.height(tt, root.level);
                if fills.is_some() && root.fill != 0 {
                    r.bad(format!(
                        "tree {t} tag tree: the pointer to its root has a fill"
                    ));
                }
            }
            let mut wrong_fills = Vec::new();
            let tres = s.walk_shared_resilient(
                tt,
                st.seen,
                &mut |b, n, first| {
                    if first {
                        *st.nodes += 1;
                    } else {
                        dup_node = true;
                    }
                    if w.holds(b) {
                        *st.parents.entry(b).or_default() += 1;
                        if first {
                            st.meta.insert(b, (n.owner, n.level));
                        }
                    }
                    child_pointers(n, w, st.pointers);
                    if let Some(said) = fills.as_mut().and_then(|f| f.visit(b, n, first))
                        && wrong_fills.len() < MAX_DAMAGED_NODES
                    {
                        wrong_fills.push((b, said, n.fill()));
                    }
                    Ok(())
                },
                &mut |exp, error| {
                    if first_window {
                        r.bad(format!(
                            "tree {t} tag tree: {} node {} (level {}, {error:?})",
                            what_it_is(error),
                            exp.block,
                            exp.level
                        ));
                    }
                },
            );
            for (b, said, is) in wrong_fills {
                r.bad(format!(
                    "tree {t} tag tree: node {b} uses {is} bytes, its pointer says {said}"
                ));
            }
            if first_window {
                if let Err(e) = tres {
                    r.bad(format!("tree {t}: tag tree root lookup failed ({e:?})"));
                }
                if dup_node {
                    r.bad(format!(
                        "tree {t} tag tree: duplicate or shared node pointer"
                    ));
                }
            }
        }
        Ok(None) => {}
        Err(crate::error::NxfsError::NotSupported) => {
            if first_window {
                r.bad(format!(
                    "tree {t}: this version does not know its T_CRYPT_META item, tag tree not checked"
                ));
            }
        }
        Err(e) => {
            if first_window {
                r.bad(format!(
                    "tree {t}: T_CRYPT_META item missing or malformed, tag tree not checked ({e:?})"
                ));
            }
        }
    }
}
