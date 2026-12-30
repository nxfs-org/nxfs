// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Reference boot reader for NXFS: read-only, `no_std`, and
//! allocation-free. It is written to be vendored by a UEFI loader (NexOS
//! `nex-boot`): every buffer is supplied by the caller in a [`BootScratch`],
//! every loop is bounded, and every byte returned has been verified (node
//! header and CRC; data checksum from the checksum tree).
//!
//! Scope: single-device volumes. A pool label gives `NotSupported` (a raidz
//! member alone does not hold the data). Symlinks in a path give
//! `NotSupported`.
//!
//! ```text
//! let mut sc = BootScratch::new();          // ~144 KiB, caller-owned
//! let mut vol = BootVolume::open(&dev, &mut sc)?;
//! // Not the default subvolume, but an older system: vol.select(id, &mut sc)?;
//! let f = vol.lookup(b"/boot/kernel.elf", &mut sc)?;
//! let n = vol.read(&f, 0, &mut image[..f.size as usize], &mut sc)?;
//! ```
//!
//! A read asks the device for whole runs of blocks (`BlockDevice::read_blocks`), up
//! to 16 MiB in one call: an implementation splits them as its firmware needs it.

use super::format::{
    BLOCK, FIRST_DATA_BLOCK, FeatureSet, Key, RING_SLOTS, ROOT_INO, T_CSUM, T_DEFAULT_SUBVOL,
    T_DIR_HASH, T_EXTENT_DATA, T_INODE, T_SUBVOL, TAIL_BLOCKS, TreePtr, get_u16, get_u32, get_u64,
    siphash24, slot_blocks,
};
use super::node::{Expect, HEADER_LEN, LEAF_ENTRY};
use crate::error::NxfsError;
use crate::format::FormatError;
use crate::format::feature::has_unknown;
use crate::format::items::subvol::SubvolRef;
use crate::format::items::window::Checksums;
use crate::format::label::{LABEL_BLOCKS, LabelRef};
use crate::format::node::NodeRef;
use crate::format::registry::{Class, FIRST_LOCAL_BIT};
use crate::format::slot::SlotRef;
use crate::storage::{BlockDevice, crc32c};

type Result<T> = core::result::Result<T, NxfsError>;

const KEY_LEN: usize = 17;
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const EXT_REGULAR: u8 = 0;
const EXT_PREALLOC: u8 = 2;
const COMPRESS_LZ4: u8 = 1;
const COMPRESS_HDR: usize = 8;
/// Largest compressed extent (16 blocks, NAMESPACE 2).
const COMPRESS_MAX: usize = 16 * BLOCK;
/// Bound on tree depth (FORMAT.md: depth <= 16).
const MAX_DEPTH: usize = 16;
/// Bound on a directory-hash collision chain (NAMESPACE.md 3).
const MAX_HASH_CHAIN: u64 = 1 << 16;
/// Bound on path components.
const MAX_COMPONENTS: usize = 64;
const HASH_CONT: u8 = 1;
const ROOT_TREE: u64 = 1;
const CSUM_TREE: u64 = 4;
const FIRST_SUBVOL: u64 = 256;
/// Bound on the leaves that `next_subvolume` looks at.
const MAX_STEPS: usize = 1 << 16;

/// The last leaf that a search in a tree ended in, so that the next search nearby
/// reads nothing.
struct Leaf {
    block: [u8; BLOCK],
    /// Whether there is one.
    valid: bool,
    count: usize,
    /// The keys that it is responsible for: from `low` to before `high`.
    low: Key,
    high: Option<Key>,
}

impl Leaf {
    const fn new() -> Self {
        Self {
            block: [0; BLOCK],
            valid: false,
            count: 0,
            low: Key::MIN,
            high: None,
        }
    }

    fn is_for(&self, key: Key) -> bool {
        self.valid && self.low <= key && self.high.is_none_or(|h| key < h)
    }
}

const FILES: usize = 0;
const SUMS: usize = 1;

/// What a search in a tree needs.
struct Trees {
    node: [u8; BLOCK],
    /// A node could not be read, or was not the one that the pointer to it means.
    bad_node: bool,
    /// Only within one `read`: of the subvolume (`FILES`), and of the checksum
    /// tree (`SUMS`).
    kept: [Leaf; 2],
}

/// Caller-provided buffers: the reader allocates nothing.
pub struct BootScratch {
    trees: Trees,
    block: [u8; BLOCK],
    comp_in: [u8; COMPRESS_MAX],
    comp_out: [u8; COMPRESS_MAX],
    /// Where the extent decompressed into `comp_out` is stored, and how many blocks (0: none).
    cached: (u64, u64),
    /// Its logical length: bytes of `comp_out` that hold data.
    cached_logical: usize,
}

impl BootScratch {
    pub const fn new() -> Self {
        Self {
            trees: Trees {
                node: [0; BLOCK],
                bad_node: false,
                kept: [const { Leaf::new() }; 2],
            },
            block: [0; BLOCK],
            comp_in: [0; COMPRESS_MAX],
            comp_out: [0; COMPRESS_MAX],
            cached: (0, 0),
            cached_logical: 0,
        }
    }
}

impl Default for BootScratch {
    fn default() -> Self {
        Self::new()
    }
}

/// A file found by [`BootVolume::lookup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootFile {
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    /// The subvolume that it was found in. It can be read while that one is selected.
    pub subvolume: u64,
}

impl BootFile {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

/// A subvolume that [`BootVolume::next_subvolume`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootSubvolume<'a> {
    pub id: u64,
    pub name: &'a [u8],
    /// The subvolume that it is a snapshot of; 0: of none.
    pub parent: u64,
    /// When it was made, in seconds since 1970.
    pub created: i64,
    /// `Err`: [`BootVolume::select`] will refuse it, and why.
    pub usable: Result<()>,
}

/// The subvolume in which paths are looked up.
#[derive(Clone, Copy)]
struct Selected {
    id: u64,
    root: TreePtr,
    hash_key: [u8; 16],
}

/// What is in a file from one block on.
enum Run {
    Zeros,
    /// All of the file, in this item of the leaf.
    Inline(usize),
    /// In the blocks from this one on.
    Blocks(u64),
    /// In the compressed extent `start`, `len`, from byte `at` on.
    Packed {
        start: u64,
        len: u64,
        at: usize,
    },
}

/// A mounted (read-only) volume.
pub struct BootVolume<'d, D: BlockDevice> {
    dev: &'d D,
    uuid: [u8; 16],
    total: u64,
    generation: u64,
    newest: bool,
    /// It has a feature that this version does not know.
    later: bool,
    root_tree: TreePtr,
    /// `Err`: why the default subvolume could not be selected.
    selected: Result<Selected>,
    /// Root of the checksum tree (resolved once at open); none if there is none.
    csum_root: TreePtr,
    hash_mask: u64,
}

fn rd<D: BlockDevice>(dev: &D, b: u64, buf: &mut [u8; BLOCK]) -> Result<()> {
    dev.read_block(b, buf).map_err(|_| NxfsError::Io)
}

/// The node in `b`, if it is the one that `e` means (`Node::decode`, without
/// building anything).
fn check_node<'a>(b: &'a [u8; BLOCK], uuid: &[u8; 16], e: &Expect) -> Result<NodeRef<'a>> {
    Ok(NodeRef::parse(b, &e.on_disk(uuid))?)
}

/// What the child of the internal node `n` must be that is responsible for
/// `key`; `e` is what `n` was asked to be.
fn child_for(n: &NodeRef<'_>, e: &Expect, key: Key) -> Result<Expect> {
    let i = n.find(key).unwrap_or_else(|i| i.saturating_sub(1));
    let (limits, p) = n.child(i).ok_or(NxfsError::Corrupted)?;
    // At the edges the limits of the parent count, not those of the node.
    let low = if i == 0 { e.low } else { limits.low };
    let high = if i + 1 < n.count() {
        Some(limits.high)
    } else {
        e.high
    };
    Ok(Expect::child(e.owner, p, low, high))
}

fn leaf_key(b: &[u8; BLOCK], i: usize) -> Result<Key> {
    let pos = HEADER_LEN + i * LEAF_ENTRY;
    Key::decode(&b[pos..pos + KEY_LEN])
}

fn leaf_value(b: &[u8; BLOCK], i: usize) -> &[u8] {
    let pos = HEADER_LEN + i * LEAF_ENTRY;
    let off = usize::from(get_u16(b, pos + KEY_LEN));
    let len = usize::from(get_u16(b, pos + KEY_LEN + 2));
    &b[off..off + len]
}

/// The uuid of the volume, and how many blocks it had when it was made.
fn find_label<D: BlockDevice>(dev: &D, buf: &mut [u8; BLOCK]) -> Result<([u8; 16], u64)> {
    let mut last = NxfsError::Corrupted;
    for place in LABEL_BLOCKS {
        if let Err(e) = rd(dev, place, buf) {
            last = e;
            continue;
        }
        match LabelRef::parse(buf, place) {
            Ok(l) => return Ok((l.volume_uuid(), l.format_blocks())),
            // Right, and too new: the other copy says the same.
            Err(e @ FormatError::Unsupported { .. }) => return Err(e.into()),
            Err(FormatError::Damaged(_)) => last = NxfsError::Corrupted,
        }
    }
    Err(last)
}

#[derive(Clone, Copy)]
struct Best {
    generation: u64,
    total: u64,
    block: u64,
}

/// The newest good slot of a commit before `below`.
fn newest_slot<D: BlockDevice>(
    dev: &D,
    uuid: &[u8; 16],
    format_blocks: u64,
    below: u64,
    buf: &mut [u8; BLOCK],
) -> Option<Best> {
    let mut at = |block: u64, index: u64| {
        rd(dev, block, buf).ok()?;
        let s = SlotRef::parse(buf, uuid, index).ok()?;
        Some(Best {
            generation: s.generation(),
            total: s.total_blocks(),
            block,
        })
    };
    let newer = |s: &Best, best: &Option<Best>| {
        s.generation < below && best.is_none_or(|b| s.generation > b.generation)
    };
    let mut best: Option<Best> = None;
    let mut ring_a = false;
    for i in 0..RING_SLOTS {
        let found = at(slot_blocks(format_blocks, i)[0], i);
        ring_a |= found.is_some();
        best = found.filter(|s| newer(s, &best)).or(best);
    }
    if !ring_a {
        for i in 0..RING_SLOTS {
            let found = at(slot_blocks(format_blocks, i)[1], i);
            let found = found.filter(|s| s.total == format_blocks && newer(s, &best));
            best = found.or(best);
        }
        return best;
    }
    // The place of the next one may have gone bad in ring A.
    for _ in 0..RING_SLOTS {
        let b = best?;
        let index = (b.generation + 1) % RING_SLOTS;
        let found = at(slot_blocks(b.total, index)[1], index);
        match found.filter(|s| s.total == b.total && newer(s, &best)) {
            Some(s) => best = Some(s),
            None => break,
        }
    }
    best
}

impl<'d, D: BlockDevice> BootVolume<'d, D> {
    /// Mount `dev` read-only (FORMAT 9): label, newest commit slot, default
    /// subvolume. If a node that this needs is bad, the next older slot is taken.
    ///
    /// If only the default subvolume cannot be read, the volume is opened without:
    /// [`Self::subvolume`] and [`Self::lookup`] say why, and [`Self::select`] can take
    /// another one.
    pub fn open(dev: &'d D, sc: &mut BootScratch) -> Result<Self> {
        let (uuid, format_blocks) = find_label(dev, &mut sc.block)?;
        let mut below = u64::MAX;
        let mut without_default = None;
        // (Each round takes an older one of at most 32.)
        for _ in 0..2 * RING_SLOTS {
            let found = newest_slot(dev, &uuid, format_blocks, below, &mut sc.block);
            let Some(best) = found else { break };
            let first = below == u64::MAX;
            below = best.generation;
            // The block has something else now: read it again, check it again.
            if rd(dev, best.block, &mut sc.block).is_err() {
                continue;
            }
            let place = best.generation % RING_SLOTS;
            let Ok(slot) = SlotRef::parse(&sc.block, &uuid, place) else {
                continue;
            };
            // (A cache can have forgotten it since, and shows an older one of this place.)
            if slot.generation() != best.generation {
                continue;
            }
            // Every feature that is not local stops this reader; also pools, for
            // one device does not have all of the data. An older slot that it does
            // not know is passed over.
            if FeatureSet(slot.incompat())
                .bits()
                .any(|b| b < FIRST_LOCAL_BIT)
            {
                if first {
                    return Err(NxfsError::NotSupported);
                }
                continue;
            }
            if slot.check_ranges_single(u64::MAX).is_err() {
                continue;
            }
            let mut v = BootVolume {
                dev,
                uuid,
                total: slot.total_blocks(),
                generation: slot.generation(),
                newest: first,
                later: has_unknown(&slot, Class::Incompat) || has_unknown(&slot, Class::RoCompat),
                root_tree: slot.root_tree().0,
                selected: Err(NxfsError::NotFound),
                csum_root: TreePtr::default(),
                hash_mask: u64::MAX >> 1,
            };
            sc.trees.bad_node = false;
            match v.find_checksums(&mut sc.trees) {
                Ok(()) => {}
                Err(_) if sc.trees.bad_node => continue,
                Err(e) => return without_default.ok_or(e),
            }
            v.selected = v.default_subvolume(&mut sc.trees);
            // If the nodes are good and what they say cannot be opened, an older
            // commit would be another system, without a word.
            if v.selected.is_ok() || !sc.trees.bad_node && without_default.is_none() {
                return Ok(v);
            }
            without_default.get_or_insert(v);
        }
        without_default.ok_or(NxfsError::Corrupted)
    }

    /// The checksum tree, whose root node must be good.
    fn find_checksums(&mut self, t: &mut Trees) -> Result<()> {
        self.csum_root = self.root_csum(t)?;
        if !self.csum_root.is_none() {
            self.node(&Expect::root(CSUM_TREE, self.csum_root), t)?;
        } // (else no file has data)
        Ok(())
    }

    /// Is this the newest commit whose slot is good? If not, a node of a newer one is
    /// bad, and what is read here is older: a loader should say so.
    pub fn is_newest(&self) -> bool {
        self.newest
    }

    /// Generation of the commit mounted.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Id of the subvolume in which paths are looked up. `Err`: none is selected,
    /// because the default one cannot be opened for this reason.
    pub fn subvolume(&self) -> Result<u64> {
        self.selected.map(|s| s.id)
    }

    /// Look up paths in subvolume `id` from now on, for example in a snapshot of an
    /// older system. After an error the same one stays selected as before.
    /// `NotFound`: there is none, or it is being deleted or received. `Locked`: it is
    /// encrypted.
    pub fn select(&mut self, id: u64, sc: &mut BootScratch) -> Result<()> {
        self.selected = Ok(self.find_subvolume(id, &mut sc.trees)?);
        Ok(())
    }

    /// The first subvolume with an id above `after`, without those that are being
    /// deleted or received. For a list, begin with 0 and go on with the id found.
    pub fn next_subvolume<'s>(
        &self,
        after: u64,
        sc: &'s mut BootScratch,
    ) -> Result<Option<BootSubvolume<'s>>> {
        let t = &mut sc.trees;
        let Some(from) = after.checked_add(1) else {
            return Ok(None);
        };
        let mut key = Key::new(from.max(FIRST_SUBVOL), T_SUBVOL, 0);
        let mut found = None;
        let mut steps = 0;
        while found.is_none() {
            steps += 1;
            if steps > MAX_STEPS {
                return Err(NxfsError::Corrupted);
            }
            let (n, _, high) = self.descend(self.root_tree, ROOT_TREE, key, t)?;
            for i in 0..n {
                let k = leaf_key(&t.node, i)?;
                if k < key || k.ty != T_SUBVOL {
                    continue;
                }
                let flags =
                    super::fs::SubvolItem::to_open(leaf_value(&t.node, i), k.objectid, self.later);
                let usable = flags.and_then(|(_, flags)| can_open(flags));
                if usable != Err(NxfsError::NotFound) {
                    found = Some((i, k.objectid, usable));
                    break;
                }
            }
            match high {
                Some(h) => key = h,
                None => break,
            }
        }
        let Some((i, id, usable)) = found else {
            return Ok(None);
        };
        // (Of a damaged item, what can be read of it.)
        let item = SubvolRef::parse(leaf_value(&t.node, i)).ok();
        Ok(Some(BootSubvolume {
            id,
            name: item.as_ref().map_or(&[], |s| s.name()),
            parent: item.as_ref().map_or(0, |s| s.parent()),
            created: item.as_ref().map_or(0, |s| s.created_seconds()),
            usable,
        }))
    }

    #[cfg(test)]
    pub(crate) fn set_hash_mask_for_tests(&mut self, m: u64) {
        self.hash_mask = m;
    }

    fn default_subvolume(&self, t: &mut Trees) -> Result<Selected> {
        let mut id = None;
        let key = Key::new(0, T_DEFAULT_SUBVOL, 0);
        let there = self.with_item(self.root_tree, ROOT_TREE, key, t, |v| {
            id = (v.len() >= 8).then(|| get_u64(v, 0));
        })?;
        match id {
            None if !there => self.find_subvolume(FIRST_SUBVOL, t),
            Some(id) if id >= FIRST_SUBVOL => self.find_subvolume(id, t),
            _ => Err(NxfsError::Corrupted),
        }
    }

    /// Subvolume `id`, if it can be read here and the root node of its tree is good.
    fn find_subvolume(&self, id: u64, t: &mut Trees) -> Result<Selected> {
        use super::fs::SubvolItem;
        if id < FIRST_SUBVOL {
            return Err(NxfsError::NotFound);
        }
        // The engine's own (allocation-free) item validation.
        let mut item = Err(NxfsError::NotFound);
        let key = Key::new(id, T_SUBVOL, 0);
        self.with_item(self.root_tree, ROOT_TREE, key, t, |v| {
            item = SubvolItem::to_open(v, id, self.later)
                .and_then(|(root, flags)| Ok((root, flags, SubvolItem::dir_hash_key_of(v)?)));
        })?;
        let (root, flags, hash_key) = item?;
        can_open(flags)?;
        self.node(&Expect::root(id, root), t)?;
        Ok(Selected { id, root, hash_key })
    }

    /// The node that `e` means, in `t.node`.
    fn node<'a>(&self, e: &Expect, t: &'a mut Trees) -> Result<NodeRef<'a>> {
        t.bad_node = true;
        if e.block < FIRST_DATA_BLOCK || e.block >= self.total - TAIL_BLOCKS {
            return Err(NxfsError::Corrupted);
        }
        rd(self.dev, e.block, &mut t.node)?;
        let n = check_node(&t.node, &self.uuid, e);
        // (One of a later version is good: an older commit would be no answer.)
        t.bad_node = !matches!(n, Ok(_) | Err(NxfsError::NotSupported));
        n
    }

    /// Descend `tree` (rooted at `root`, owned by `owner`) to the leaf that
    /// holds or would hold `key`; leaves it in `t.node` and returns its
    /// entry count and the keys that it is responsible for.
    fn descend(
        &self,
        root: TreePtr,
        owner: u64,
        key: Key,
        t: &mut Trees,
    ) -> Result<(usize, Key, Option<Key>)> {
        let mut e = Expect::root(owner, root);
        for _ in 0..=MAX_DEPTH {
            let n = self.node(&e, t)?;
            if e.level == 0 {
                return Ok((n.count(), e.low, e.high));
            }
            e = child_for(&n, &e, key)?;
        }
        Err(NxfsError::Corrupted)
    }

    /// Call `f` with the value of `key` if present; returns whether it was.
    fn with_item(
        &self,
        root: TreePtr,
        owner: u64,
        key: Key,
        t: &mut Trees,
        f: impl FnOnce(&[u8]),
    ) -> Result<bool> {
        let (n, ..) = self.descend(root, owner, key, t)?;
        for i in 0..n {
            if leaf_key(&t.node, i)? == key {
                f(leaf_value(&t.node, i));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The leaf responsible for `key`, in `t.kept[to]`.
    fn keep(
        &self,
        (root, owner): (TreePtr, u64),
        key: Key,
        to: usize,
        t: &mut Trees,
    ) -> Result<()> {
        if t.kept[to].is_for(key) {
            return Ok(());
        }
        t.kept[to].valid = false;
        let (count, low, high) = self.descend(root, owner, key, t)?;
        let l = &mut t.kept[to];
        l.block.copy_from_slice(&t.node);
        (l.count, l.low, l.high, l.valid) = (count, low, high, true);
        Ok(())
    }

    /// The greatest item <= `key`: its place in `t.kept[FILES]`. And a key after `key`
    /// before which there is no other item.
    fn file_item(
        &self,
        sv: &Selected,
        key: Key,
        t: &mut Trees,
    ) -> Result<(Option<usize>, Option<Key>)> {
        let mut k = key;
        let mut next = None;
        for _ in 0..=MAX_DEPTH {
            self.keep((sv.root, sv.id), k, FILES, t)?;
            let l = &t.kept[FILES];
            let mut at = None;
            let mut after = l.high;
            for i in 0..l.count {
                let ki = leaf_key(&l.block, i)?;
                if ki > k {
                    after = Some(ki);
                    break;
                }
                at = Some(i);
            }
            if k == key {
                next = after;
            }
            if at.is_some() {
                return Ok((at, next));
            }
            // Nothing <= k in this leaf: continue just below its keys.
            match super::store::prev_key(l.low) {
                Some(p) if l.low != Key::MIN => k = p,
                _ => return Ok((None, next)),
            }
        }
        Err(NxfsError::Corrupted)
    }

    fn inode(&self, sv: &Selected, ino: u64, t: &mut Trees) -> Result<BootFile> {
        // The engine's decoder: a malformed item is
        // corruption, not a missing file.
        let mut out = Err(NxfsError::NotFound);
        self.with_item(sv.root, sv.id, Key::new(ino, T_INODE, 0), t, |v| {
            let item = super::fs::InodeItem::decode(v).and_then(|i| i.understood());
            out = item.map(|i| BootFile {
                ino,
                size: i.size,
                mode: i.mode,
                subvolume: sv.id,
            });
        })?;
        out
    }

    /// Resolve an absolute or relative path in the selected subvolume.
    pub fn lookup(&self, path: &[u8], sc: &mut BootScratch) -> Result<BootFile> {
        let sv = &self.selected?;
        let t = &mut sc.trees;
        let mut cur = self.inode(sv, ROOT_INO, t)?;
        let mut parts = 0;
        for name in path
            .split(|&c| c == b'/')
            .filter(|p| !p.is_empty() && *p != b".")
        {
            parts += 1;
            if name.len() > super::format::MAX_NAME {
                return Err(NxfsError::NameTooLong);
            }
            if parts > MAX_COMPONENTS {
                return Err(NxfsError::Invalid);
            }
            if !cur.is_dir() {
                return Err(NxfsError::NotDir);
            }
            let ino = self.find_entry(sv, cur.ino, name, t)?;
            cur = self.inode(sv, ino, t)?;
            if cur.mode & S_IFMT == S_IFLNK {
                return Err(NxfsError::NotSupported);
            }
        }
        Ok(cur)
    }

    fn find_entry(&self, sv: &Selected, dir: u64, name: &[u8], t: &mut Trees) -> Result<u64> {
        let h = siphash24(&sv.hash_key, name) & self.hash_mask;
        for j in 0..MAX_HASH_CHAIN {
            let key = Key::new(
                dir,
                T_DIR_HASH,
                h.checked_add(j).ok_or(NxfsError::Corrupted)?,
            );
            let mut result: Result<(Option<u64>, bool)> = Ok((None, false));
            let found = self.with_item(sv.root, sv.id, key, t, |v| {
                result = scan_hash(v, name);
            })?;
            if !found {
                return Err(NxfsError::NotFound);
            }
            match result? {
                (Some(ino), _) => return Ok(ino),
                (None, false) => return Err(NxfsError::NotFound),
                (None, true) => {}
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// The checksum tree's root from its root item.
    fn root_csum(&self, t: &mut Trees) -> Result<TreePtr> {
        let key = Key::new(CSUM_TREE, super::format::T_ROOT_ITEM, 0);
        let mut p = Ok(TreePtr::default());
        self.with_item(self.root_tree, ROOT_TREE, key, t, |v| {
            p = TreePtr::decode_tagged(v);
        })?;
        p
    }

    /// The data blocks from `b` on into `out`, verified. After an error there is
    /// nothing in `out` that was not.
    fn data_blocks(&self, b: u64, out: &mut [u8], t: &mut Trees) -> Result<()> {
        let end = b.checked_add((out.len() / BLOCK) as u64);
        if b < FIRST_DATA_BLOCK || end.is_none_or(|e| e > self.total - TAIL_BLOCKS) {
            return Err(NxfsError::Corrupted);
        }
        let read = self.dev.read_blocks(b, out).map_err(|_| NxfsError::Io);
        let good = read.and_then(|()| self.verify(b, out, t));
        if good.is_err() {
            out.fill(0);
        }
        good
    }

    /// Does the checksum tree say the same of each of the blocks from `b` on?
    fn verify(&self, mut b: u64, data: &[u8], t: &mut Trees) -> Result<()> {
        let mut blocks = data.as_chunks::<BLOCK>().0;
        while !blocks.is_empty() {
            let first = Checksums::start(b);
            let n = blocks.len().min((first + Checksums::BLOCKS - b) as usize);
            let (now, later) = blocks.split_at(n);
            let key = Key::new(first, T_CSUM, 0);
            self.keep((self.csum_root, CSUM_TREE), key, SUMS, t)?;
            let l = &t.kept[SUMS];
            let mut item = None;
            for i in 0..l.count {
                if leaf_key(&l.block, i)? == key {
                    item = Some(Checksums::parse(key, leaf_value(&l.block, i))?);
                }
            }
            let sums = item.ok_or(NxfsError::Corrupted)?;
            for block in now {
                if sums.get(b).map(u32::from_le_bytes) != Some(crc32c(block)) {
                    return Err(NxfsError::Corrupted);
                }
                b += 1;
            }
            blocks = later;
        }
        Ok(())
    }

    /// Read file `f` from byte `off` into `out` (up to its size); returns
    /// the bytes read. Holes and preallocated space read as zeros; every
    /// other byte is checksum-verified. `Stale`: another subvolume is selected than
    /// the one that `f` was found in.
    pub fn read(
        &self,
        f: &BootFile,
        off: u64,
        out: &mut [u8],
        sc: &mut BootScratch,
    ) -> Result<usize> {
        let sv = &self.selected?;
        if f.subvolume != sv.id {
            return Err(NxfsError::Stale);
        }
        if f.mode & S_IFMT != S_IFREG {
            return Err(NxfsError::Invalid);
        }
        let len = f.size.saturating_sub(off).min(out.len() as u64) as usize;
        let mut rest = &mut out[..len];
        let mut pos = off;
        // What is kept may be from another volume.
        sc.cached = (0, 0);
        sc.trees.kept.iter_mut().for_each(|l| l.valid = false);
        while !rest.is_empty() {
            let (blocks, run) = self.run_at(sv, f.ino, pos / BLOCK as u64, &mut sc.trees)?;
            let skip = (pos % BLOCK as u64) as usize;
            let bytes = usize::try_from(blocks.saturating_mul(BLOCK as u64)).unwrap_or(usize::MAX);
            let mut n = rest.len().min(bytes - skip);
            match run {
                Run::Zeros => rest[..n].fill(0),
                Run::Inline(i) => {
                    let e =
                        super::fs::FileExtent::parse(leaf_value(&sc.trees.kept[FILES].block, i))?;
                    let data = e.inline.get(skip..).unwrap_or(&[]);
                    let (a, z) = rest[..n].split_at_mut(data.len().min(n));
                    a.copy_from_slice(&data[..a.len()]);
                    z.fill(0);
                }
                Run::Blocks(b) if skip == 0 && n >= BLOCK => {
                    n -= n % BLOCK;
                    self.data_blocks(b, &mut rest[..n], &mut sc.trees)?;
                }
                Run::Blocks(b) => {
                    n = n.min(BLOCK - skip);
                    self.data_blocks(b, &mut sc.block, &mut sc.trees)?;
                    rest[..n].copy_from_slice(&sc.block[skip..skip + n]);
                }
                Run::Packed { start, len, at } => {
                    if sc.cached != (start, len) || start == 0 {
                        self.decompress(start, len, sc)?;
                    }
                    // Only the decompressed bytes, as the engine (never the
                    // zero padding behind them).
                    let whole = at.checked_add((skip + n).next_multiple_of(BLOCK));
                    if whole.is_none_or(|end| end > sc.cached_logical) {
                        return Err(NxfsError::Corrupted);
                    }
                    rest[..n].copy_from_slice(&sc.comp_out[at + skip..][..n]);
                }
            }
            pos += n as u64;
            rest = &mut rest[n..];
        }
        Ok(len)
    }

    /// What is in file `ino` from block `fb` on, and for how many blocks (at least
    /// one). The extent item is validated by the engine's decoder and every offset
    /// derived from it is checked.
    fn run_at(&self, sv: &Selected, ino: u64, fb: u64, t: &mut Trees) -> Result<(u64, Run)> {
        let bs = BLOCK as u64;
        // (Its last byte: an item that starts inside the block is damaged, and
        // not a hole.)
        let last = fb.checked_mul(bs).ok_or(NxfsError::Invalid)? | (bs - 1);
        let (at, next) = self.file_item(sv, Key::new(ino, T_EXTENT_DATA, last), t)?;
        // Up to the block in which the next item begins.
        let free = match next {
            Some(k) if k.objectid == ino && k.ty == T_EXTENT_DATA => {
                (k.offset / bs).saturating_sub(fb).max(1)
            }
            _ => u64::MAX,
        };
        let hole = Ok((free, Run::Zeros));
        let Some(at) = at else { return hole };
        let k = leaf_key(&t.kept[FILES].block, at)?;
        if k.objectid != ino || k.ty != T_EXTENT_DATA {
            return hole;
        }
        // (`Unsupported` is never turned into `Corrupted`.)
        let e = super::fs::FileExtent::parse(leaf_value(&t.kept[FILES].block, at))?;
        if e.kind == super::fs::EXT_INLINE {
            // Inline data of a small file (`INLINE_DATA`): its whole content. Later
            // blocks are past EOF.
            return match (k.offset, fb) {
                _ if e.inline.len() >= BLOCK => Err(NxfsError::Corrupted),
                (0, 0) => Ok((1, Run::Inline(at))),
                (0, _) => hole,
                _ => Err(NxfsError::Corrupted),
            };
        }
        if !k.offset.is_multiple_of(bs) {
            return Err(NxfsError::Corrupted);
        }
        let s = k.offset / bs;
        let past = s
            .checked_add(e.num_bytes / bs)
            .ok_or(NxfsError::Corrupted)?;
        if fb >= past {
            return hole; // past the extent
        }
        let i = fb - s;
        let mut blocks = free.min(past - fb);
        // The whole extent must lie in the data region, as the engine's
        // `extent_at` checks (`run_end`) before serving any of its blocks.
        if e.kind == EXT_REGULAR {
            let end = e.disk_start.checked_add(e.disk_len);
            if e.disk_len == 0
                || e.disk_start < FIRST_DATA_BLOCK
                || end.is_none_or(|x| x > self.total - TAIL_BLOCKS)
            {
                return Err(NxfsError::Corrupted);
            }
        }
        let run = match (e.kind, e.compression) {
            (EXT_PREALLOC, 0) => Run::Zeros,
            // Data that a repair could not find.
            (super::fs::EXT_LOST, 0) => return Err(NxfsError::Io),
            (EXT_REGULAR, 0) => {
                if i >= e.disk_len {
                    return Err(NxfsError::Corrupted);
                }
                blocks = blocks.min(e.disk_len - i);
                Run::Blocks(e.disk_start + i)
            }
            (EXT_REGULAR, COMPRESS_LZ4) => Run::Packed {
                start: e.disk_start,
                len: e.disk_len,
                at: i
                    .checked_mul(bs)
                    .and_then(|x| x.checked_add(e.extent_offset))
                    .and_then(|x| usize::try_from(x).ok())
                    .ok_or(NxfsError::Corrupted)?,
            },
            _ => return Err(NxfsError::Corrupted),
        };
        Ok((blocks, run))
    }

    /// Verify and decompress a compressed extent into `sc.comp_out`.
    fn decompress(&self, start: u64, len: u64, sc: &mut BootScratch) -> Result<()> {
        sc.cached = (0, 0);
        sc.cached_logical = 0;
        let n = usize::try_from(len).map_err(|_| NxfsError::Corrupted)?;
        if n == 0 || n.checked_mul(BLOCK).is_none_or(|x| x > COMPRESS_MAX) {
            return Err(NxfsError::Corrupted);
        }
        self.data_blocks(start, &mut sc.comp_in[..n * BLOCK], &mut sc.trees)?;
        // Only the blocks just read and verified are input (never
        // stale bytes of an earlier extent).
        let raw = &sc.comp_in[..n * BLOCK];
        let logical = get_u32(raw, 0) as usize;
        let comp = get_u32(raw, 4) as usize;
        if logical == 0 || logical > COMPRESS_MAX || !logical.is_multiple_of(BLOCK) {
            return Err(NxfsError::Corrupted);
        }
        let input = raw
            .get(COMPRESS_HDR..COMPRESS_HDR.checked_add(comp).ok_or(NxfsError::Corrupted)?)
            .ok_or(NxfsError::Corrupted)?;
        let got = crate::lz4::decompress_block(input, &mut sc.comp_out[..logical])
            .map_err(|_| NxfsError::Corrupted)?;
        if got != logical {
            return Err(NxfsError::Corrupted);
        }
        sc.cached = (start, len);
        sc.cached_logical = logical;
        Ok(())
    }
}

/// May a subvolume with these flags be read here?
fn can_open(flags: u32) -> Result<()> {
    if flags & (super::fs::SUBVOL_DELETING | super::fs::SUBVOL_RECEIVING) != 0 {
        return Err(NxfsError::NotFound);
    }
    super::fs::SubvolItem::understood(flags)?;
    if flags & super::fs::SUBVOL_F_ENCRYPTED != 0 {
        return Err(NxfsError::Locked); // no key here
    }
    Ok(())
}

/// Find `name` in a directory-hash item: (inode if found, continued flag).
fn scan_hash(v: &[u8], name: &[u8]) -> Result<(Option<u64>, bool)> {
    // The whole item is validated before any entry is used, by the rules of
    // the engine's `decode_hash`; the first match wins,
    // as in the engine's lookup.
    let flags = *v.first().ok_or(NxfsError::Corrupted)?;
    let cont = flags & HASH_CONT != 0;
    let mut found = None;
    let mut p = 1;
    while p < v.len() {
        let h = v.get(p..p + 18).ok_or(NxfsError::Corrupted)?;
        let nl = usize::from(h[17]);
        let n = v.get(p + 18..p + 18 + nl).ok_or(NxfsError::Corrupted)?;
        if nl == 0 {
            return Err(NxfsError::Corrupted);
        }
        if found.is_none() && n == name {
            found = Some(get_u64(h, 0));
        }
        p += 18 + nl;
    }
    Ok((found, cont))
}
