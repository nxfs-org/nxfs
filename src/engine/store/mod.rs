// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Store: transactions, CoW B-tree operations, allocation and the
//! commit / recovery protocol (docs/v1/FORMAT.md 3 and 8, SPACE.md).
//!
//! Every mutation happens inside a transaction that copies the nodes it
//! touches to freshly allocated blocks. Allocation and free events are
//! folded into the extent and free-space trees at commit, in a fixpoint
//! loop (those trees are CoW trees too). Commit: write data and nodes,
//! flush, write one commit slot (primary and backup ring), flush.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;

use zeroize::{Zeroize, ZeroizeOnDrop};

use super::closed_node;
use super::crypt::{DataKey, DirHashKey, NodeKey, TAG_LEN};
use super::dataenc::{open_data_block, seal_data_block};
use super::fallible::{
    Noted, but_no_mem, but_no_mem_dev, device_error, no_mem, no_mem_count, try_box,
    try_boxed_zero_block, try_push, try_vec_from_slice, try_vec_with_capacity,
};
use super::format::*;
use super::ncache::{Cell, NodeArc, NodeCache, Origin, zeroize_node_plaintext};
use super::node::{Body, Expect, HeldNode, Node, TreeSort, make_room};
use super::pool::{CommitIds, SlotPut};
use super::sort;
use crate::error::NxfsError;
use crate::format::items::subvol::{Status, SubvolRef};
use crate::storage::BlockDevice;

mod change;
pub(crate) use change::{JOINED_FILL, must_join};
mod check_pin;
pub(crate) use check_pin::{CheckAbort, PinnedNodeVisit};
mod commit;
mod cost;
mod data;
mod drop;
mod enlarge;
mod extent;
mod format;
mod groups;
mod grow;
mod keys;
mod limit;
mod marks;
mod new_tree;
mod node_io;
mod open;
mod read;
mod room;
#[cfg(test)]
pub(crate) use room::{TEST_DATA_PIECES, TEST_NO_NEW_ITEMS, TEST_NO_SPACE_IN};
mod save;
mod slot;
mod space;
mod stand_in;
mod subvol;
mod tags;
mod testing;
mod txn;
mod volume;
mod walk;
mod why;
mod window;

pub use cost::{Class, Cost};

pub use super::ncache::Fault;
pub use extent::{BackRef, EXT_DATA, EXT_LZ4, EXT_META, ExtentItem, Mapping};
use extent::{set_node_crc, set_references};
use groups::{Group, NewGroup, bitmap_blocks};
#[cfg(test)]
pub(crate) use grow::MORE_NODES;
use new_tree::has_subvol_item;
pub(crate) use new_tree::{is_new_tree_id, new_tree_id, new_tree_key, new_tree_owner};
pub use open::{Needs, required_features};
pub(crate) use open::{another_volume, is_pool_member, label_uuid};
use slot::{FeatureUse, Trees, feature_use};
pub(in crate::engine) use slot::{bad_copy, may_come_back, write_alone};
use volume::VolumeNodes;
pub use why::WhyReadOnly;

#[cfg(test)]
std::thread_local! {
    static TEST_PENDING_ALLOC_VISITED: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    static TEST_PHASE6_DIRTY_TREE: core::cell::Cell<Option<u64>> =
        const { core::cell::Cell::new(None) };
}

/// High bit marking an internal per-root encrypted data-tag tree id.
/// Never stored on disk or recorded in `ROOT_TREE` (ENCRYPTION 8).
pub(crate) const TAG_TREE_BIT: u64 = 1u64 << 63;

/// Internal `Store` tree id for encryption root `subvol`'s data-tag tree.
#[inline]
pub(crate) const fn tag_tree_id(subvol: u64) -> u64 {
    subvol | TAG_TREE_BIT
}

/// Whether `tree` is an internal per-root data-tag tree id.
#[inline]
pub(crate) const fn is_tag_tree_id(tree: u64) -> bool {
    (tree & TAG_TREE_BIT) != 0
}

/// On-disk owner subvolume id for a tag-tree id (or `tree` itself).
#[inline]
pub(crate) const fn tag_tree_owner(tree: u64) -> u64 {
    tree & !TAG_TREE_BIT
}

/// A copied leaf item.
type OwnedItem = (Key, Vec<u8>);

/// Per-unlocked-root session keys held on [`Store`]. Heap-allocated and
/// zeroized on drop; never `Clone`.
pub(crate) struct RootSessionKeys {
    pub(crate) node: NodeKey,
    pub(crate) data: DataKey,
    pub(crate) dirhash: DirHashKey,
    /// Of the master key (no secret): what every key slot must have.
    pub(crate) commitment: [u8; 32],
    pub(crate) allow_lz4: bool,
}

impl Zeroize for RootSessionKeys {
    fn zeroize(&mut self) {
        self.node.zeroize();
        self.data.zeroize();
        self.dirhash.zeroize();
        self.allow_lz4 = false;
    }
}

impl ZeroizeOnDrop for RootSessionKeys {}

impl Drop for RootSessionKeys {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// A node in `Txn::dirty`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DirtyNode {
    node: HeldNode,
    /// Once the commit has closed it, as in the pointer to it. 0 before.
    crc: u32,
    tag: [u8; TAG_LEN],
}

impl DirtyNode {
    fn new(node: impl Into<HeldNode>) -> Self {
        Self {
            node: node.into(),
            crc: 0,
            tag: [0; TAG_LEN],
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// Search all free space for every allocation (`Store::full` off).
    pub(crate) static TEST_NO_FULL: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// Check `Store::full` before data allocations and in `settle`.
    pub(crate) static TEST_CHECK_FULL: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    static TEST_ROLLBACK_ASSERTIONS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    static TEST_ORACLE_ENABLED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    static TEST_POISONED_ROLLBACKS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    static TEST_CHANGED_ROLLBACKS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    static TEST_CHANGED_FIELDS: core::cell::RefCell<BTreeMap<&'static str, usize>> =
        const { core::cell::RefCell::new(BTreeMap::new()) };
    static TEST_LAST_UNDO_ENTRIES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-internals"))]
std::thread_local! {
    static TEST_TREE_OPS: core::cell::RefCell<[usize; 5]> =
        const { core::cell::RefCell::new([0; 5]) };
    static TEST_TAG_REMOVALS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    static TEST_SALVAGE_WALK_LOADS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-internals"))]
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestTreeOps {
    pub get: usize,
    pub seek: usize,
    pub insert: usize,
    pub delete: usize,
    pub cow_path: usize,
}

#[cfg(any(test, feature = "test-internals"))]
fn count_tree_op(index: usize) {
    TEST_TREE_OPS.with(|ops| ops.borrow_mut()[index] += 1);
}

/// Block group flag (mixed groups only).
/// Maximum freed ranges discarded per commit. Excess ranges remain in
/// `undiscarded` (and `deferred_all`, so unallocatable) until later commits
/// discard them, or until space pressure drains them before `NoSpace`.
pub const DISCARD_RANGES_PER_COMMIT: usize = 256;

/// With `Discards::OnRequest`: so many ranges can wait. What does not fit is used again
/// without a discard.
pub(crate) const MAX_WAITING_DISCARDS: usize = 16_384;

/// About as many blocks are discarded in one step, by `trim` and `discard_pending`:
/// everybody else waits for it.
pub(crate) const DISCARD_STEP: u64 = 32_768;

/// When the device is told that blocks are free. (It is only a hint. What is not told
/// can be used again all the same.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Discards {
    /// By the commits, up to 256 ranges in each: whoever commits waits for that.
    #[default]
    InCommit,
    /// By `Volume::discard_pending` only.
    OnRequest,
    Never,
}

/// Allocations and frees after which a batch is committed.
pub(crate) const MAX_BATCH_EVENTS: usize = 32_768;

/// A set of block addresses for "seen" tracking in tree walks.
pub trait SeenBlocks {
    /// Insert `b`; true if it was not present.
    fn insert_block(&mut self, b: u64) -> bool;
    fn has_block(&self, b: u64) -> bool;
}

impl SeenBlocks for BTreeSet<u64> {
    fn insert_block(&mut self, b: u64) -> bool {
        self.insert(b)
    }
    fn has_block(&self, b: u64) -> bool {
        self.contains(&b)
    }
}

/// Blocks per bitmap chunk of `BlockBits` (one 4 KiB bitmap).
pub const BITS_CHUNK: u64 = 8 * BLOCK as u64;

/// A block bitmap, 1 bit per block, allocated lazily in 4 KiB chunks of
/// 32,768 blocks (per-group bitmaps, never per-block owner
/// tables). Memory is bounded by the chunks touched, at most
/// total_blocks / 8 bytes.
#[derive(Clone, Debug, Default)]
pub struct BlockBits(BTreeMap<u64, Vec<u64>>);

impl BlockBits {
    pub fn insert(&mut self, b: u64) -> bool {
        let words = self
            .0
            .entry(b / BITS_CHUNK)
            .or_insert_with(|| alloc::vec![0u64; (BITS_CHUNK / 64) as usize]);
        let i = (b % BITS_CHUNK) as usize;
        let (w, m) = (i / 64, 1u64 << (i % 64));
        let new = words[w] & m == 0;
        words[w] |= m;
        new
    }
    pub fn contains(&self, b: u64) -> bool {
        self.0.get(&(b / BITS_CHUNK)).is_some_and(|words| {
            let i = (b % BITS_CHUNK) as usize;
            words[i / 64] & (1u64 << (i % 64)) != 0
        })
    }
    /// Set every block of [s, s+len); returns how many were already set.
    pub fn insert_run(&mut self, s: u64, len: u64) -> u64 {
        let mut dup = 0;
        for b in s..s.saturating_add(len) {
            dup += u64::from(!self.insert(b));
        }
        dup
    }
    /// Set blocks in ascending order.
    pub fn iter_set(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter().flat_map(|(&chunk, words)| {
            words.iter().enumerate().flat_map(move |(wi, &word)| {
                let base = chunk * BITS_CHUNK + wi as u64 * 64;
                let mut bits = word;
                core::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let t = u64::from(bits.trailing_zeros());
                    bits &= bits - 1;
                    Some(base + t)
                })
            })
        })
    }
    /// Bytes held (for the memory model).
    pub fn bytes(&self) -> usize {
        self.0.len() * BLOCK
    }
}

impl SeenBlocks for BlockBits {
    fn insert_block(&mut self, b: u64) -> bool {
        self.insert(b)
    }
    fn has_block(&self, b: u64) -> bool {
        self.contains(b)
    }
}

/// Simple disjoint range set (start -> end exclusive).
#[derive(Clone, Debug, Default)]
pub struct RangeSet(BTreeMap<u64, u64>);

impl RangeSet {
    /// Total blocks in the set.
    pub fn blocks(&self) -> u64 {
        self.0.iter().map(|(a, b)| b - a).sum()
    }
    pub fn insert(&mut self, start: u64, len: u64) {
        // An empty range is never stored: `first_overlap` would return it
        // without advancing a caller's cursor (a zero-length
        // mapping drove an endless loop).
        if len == 0 {
            return;
        }
        let mut s = start;
        let mut e = start.saturating_add(len);
        if let Some((&ps, &pe)) = self.0.range(..=s).next_back()
            && pe >= s
        {
            s = ps;
            e = e.max(pe);
            self.0.remove(&ps);
        }
        let later: Vec<(u64, u64)> = self.0.range(s..=e).map(|(&a, &b)| (a, b)).collect();
        for (a, b) in later {
            e = e.max(b);
            self.0.remove(&a);
        }
        self.0.insert(s, e);
    }
    /// The ranges, as (start, length).
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.0.iter().map(|(&a, &e)| (a, e - a))
    }
    /// First overlap of [s, e) with the set, as (start, end).
    pub fn first_overlap(&self, s: u64, e: u64) -> Option<(u64, u64)> {
        // An empty query overlaps nothing (a cursor at a run's end must not
        // see the range around it again).
        if s >= e {
            return None;
        }
        if let Some((&ps, &pe)) = self.0.range(..=s).next_back()
            && pe > s
        {
            return Some((ps, pe));
        }
        self.0.range(s..e).next().map(|(&a, &b)| (a, b))
    }
    /// Remove [start, start+len) from the set (O(log n) per touched range).
    pub fn remove(&mut self, start: u64, len: u64) {
        let (s, e) = (start, start.saturating_add(len));
        let hit: Vec<(u64, u64)> = self
            .0
            .range(..e)
            .rev()
            .take_while(|(_, b)| **b > s)
            .map(|(&a, &b)| (a, b))
            .collect();
        for (a, b) in hit {
            self.0.remove(&a);
            if a < s {
                self.0.insert(a, s);
            }
            if b > e {
                self.0.insert(e, b);
            }
        }
    }
    pub fn contains_any(&self, s: u64, e: u64) -> bool {
        self.first_overlap(s, e).is_some()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

/// Test-only, allocation-free snapshot of the store state relevant to a
/// reclaim heap measurement.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReclaimHeapState {
    pub cache_nodes: usize,
    pub cache_bytes: usize,
    pub dirty_nodes: usize,
    pub deferred_ranges: usize,
    pub deferred_blocks: u64,
    pub deferred_all_ranges: usize,
    pub deferred_all_blocks: u64,
    pub undiscarded_ranges: usize,
    pub undiscarded_blocks: u64,
    pub older_freed_ranges: usize,
    pub older_freed_blocks: u64,
    pub pending_alloc: usize,
    pub pending_free: usize,
    pub txn_allocated_ranges: usize,
    pub txn_pinned_ranges: usize,
    pub txn_ref_delta: usize,
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
struct AllocEvent {
    start: u64,
    len: u64,
    flags: u32,
    backref: BackRef,
}

#[derive(Clone, Debug, Default)]
struct PendingAllocIndex(BTreeMap<u64, (u64, usize)>);

impl PendingAllocIndex {
    fn find(&self, block: u64) -> Option<usize> {
        self.0
            .range(..=block)
            .next_back()
            .and_then(|(_, &(end, index))| (block < end).then_some(index))
    }

    fn insert(&mut self, start: u64, len: u64, index: usize, undo: &mut Option<txn_undo::Undo>) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len);
        let mut cursor = start;
        let overlaps: Vec<(u64, u64)> = {
            let predecessor = self
                .0
                .range(..=start)
                .next_back()
                .map(|(&a, &(b, _))| (a, b));
            predecessor
                .into_iter()
                .filter(|(_, b)| *b > start)
                .chain(
                    self.0
                        .range(start.saturating_add(1)..end)
                        .map(|(&a, &(b, _))| (a, b)),
                )
                .collect()
        };
        let mut add_gap = |from: u64, to: u64| {
            if from < to
                && self.0.insert(from, (to, index)).is_none()
                && let Some(undo) = undo
            {
                undo.pending_alloc_index_inserted(from);
            }
        };
        for (a, b) in overlaps {
            if cursor < a {
                add_gap(cursor, a.min(end));
            }
            cursor = cursor.max(b);
            if cursor >= end {
                break;
            }
        }
        if cursor < end {
            add_gap(cursor, end);
        }
    }

    fn remove(&mut self, start: u64) {
        self.0.remove(&start);
    }
}

#[cfg(test)]
#[test]
fn pending_alloc_index_preserves_first_matching_event() {
    let events = [(10u64, 5u64), (12, 10), (10, 20), (14, 2), (20, 8)];
    let mut index = PendingAllocIndex::default();
    for (i, &(start, len)) in events.iter().enumerate() {
        index.insert(start, len, i, &mut None);
    }
    for block in 0..32u64 {
        let linear = events
            .iter()
            .position(|&(start, len)| block >= start && block - start < len);
        assert_eq!(index.find(block), linear, "block={block}");
    }
}

mod txn_undo {
    use alloc::collections::{BTreeMap, BTreeSet};
    use alloc::vec::Vec;
    use core::ops::Deref;

    use zeroize::Zeroize;

    use super::{Body, ChunkItem, DirtyNode, Key, Node, RangeSet, TreePtr, Txn, make_room};
    use crate::engine::format::KEY_LEN;
    use crate::error::NxfsError;
    use crate::format::ptr::TAGGED_PTR_LEN;

    #[derive(Clone, Debug)]
    pub(super) struct JournaledMap<K, V, F> {
        map: BTreeMap<K, V>,
        field: core::marker::PhantomData<F>,
    }

    impl<K: Ord, V, F> Default for JournaledMap<K, V, F> {
        fn default() -> Self {
            Self {
                map: BTreeMap::new(),
                field: core::marker::PhantomData,
            }
        }
    }

    impl<K: PartialEq, V: PartialEq, F> PartialEq for JournaledMap<K, V, F> {
        fn eq(&self, other: &Self) -> bool {
            self.map == other.map
        }
    }

    impl<K, V, F> Deref for JournaledMap<K, V, F> {
        type Target = BTreeMap<K, V>;

        fn deref(&self) -> &Self::Target {
            &self.map
        }
    }

    impl<K, V, F> From<BTreeMap<K, V>> for JournaledMap<K, V, F> {
        fn from(map: BTreeMap<K, V>) -> Self {
            Self {
                map,
                field: core::marker::PhantomData,
            }
        }
    }

    impl<'a, K, V, F> IntoIterator for &'a JournaledMap<K, V, F> {
        type Item = (&'a K, &'a V);
        type IntoIter = alloc::collections::btree_map::Iter<'a, K, V>;

        fn into_iter(self) -> Self::IntoIter {
            self.map.iter()
        }
    }

    impl<K, V, F> IntoIterator for JournaledMap<K, V, F> {
        type Item = (K, V);
        type IntoIter = alloc::collections::btree_map::IntoIter<K, V>;

        fn into_iter(self) -> Self::IntoIter {
            self.map.into_iter()
        }
    }

    pub(super) trait MapField {
        type Key: Copy + Ord;
        type Value: Clone;

        fn remember(undo: &mut Undo, key: Self::Key, old: Option<Self::Value>);
        fn seen(undo: &Undo, key: Self::Key) -> bool;
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Dirty;
    impl MapField for Dirty {
        type Key = u64;
        type Value = DirtyNode;

        fn remember(_undo: &mut Undo, _key: Self::Key, _old: Option<Self::Value>) {
            unreachable!("dirty nodes use encoded journal snapshots")
        }

        fn seen(undo: &Undo, key: Self::Key) -> bool {
            undo.seen_dirty.contains(&key)
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Roots;
    impl MapField for Roots {
        type Key = u64;
        type Value = TreePtr;

        fn remember(undo: &mut Undo, key: Self::Key, old: Option<Self::Value>) {
            if undo.seen_roots.insert(key) {
                undo.events.push(UndoEvent::Roots(key, old));
            }
        }

        fn seen(undo: &Undo, key: Self::Key) -> bool {
            undo.seen_roots.contains(&key)
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct LoadedRoots;
    impl MapField for LoadedRoots {
        type Key = u64;
        type Value = TreePtr;

        fn remember(undo: &mut Undo, key: Self::Key, old: Option<Self::Value>) {
            if undo.seen_loaded_roots.insert(key) {
                undo.events.push(UndoEvent::LoadedRoots(key, old));
            }
        }

        fn seen(undo: &Undo, key: Self::Key) -> bool {
            undo.seen_loaded_roots.contains(&key)
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct RefDelta;
    impl MapField for RefDelta {
        type Key = u64;
        type Value = i64;

        fn remember(undo: &mut Undo, key: Self::Key, old: Option<Self::Value>) {
            if undo.seen_ref_delta.insert(key) {
                undo.events.push(UndoEvent::RefDelta(key, old));
            }
        }

        fn seen(undo: &Undo, key: Self::Key) -> bool {
            undo.seen_ref_delta.contains(&key)
        }
    }

    impl<F: MapField> JournaledMap<F::Key, F::Value, F> {
        pub(super) fn insert(&mut self, undo: &mut Option<Undo>, key: F::Key, value: F::Value) {
            if let Some(undo) = undo {
                let old = self.map.remove(&key);
                F::remember(undo, key, old);
            }
            self.map.insert(key, value);
        }

        pub(super) fn remove(&mut self, undo: &mut Option<Undo>, key: &F::Key) -> Option<F::Value> {
            if let Some(undo) = undo
                && !F::seen(undo, *key)
            {
                F::remember(undo, *key, self.map.get(key).cloned());
            }
            self.map.remove(key)
        }
    }

    impl JournaledMap<u64, DirtyNode, Dirty> {
        pub(super) fn update(
            &mut self,
            undo: &mut Option<Undo>,
            key: u64,
            f: impl FnOnce(&mut DirtyNode) -> core::result::Result<(), NxfsError>,
        ) -> core::result::Result<(), NxfsError> {
            if let Some(undo) = undo
                && !Dirty::seen(undo, key)
            {
                let old = self.map.get(&key).map(DirtySnapshot::new);
                if undo.seen_dirty.insert(key) {
                    undo.push(UndoEvent::Dirty(key, old));
                }
            }
            let node = self.map.get_mut(&key).ok_or(NxfsError::Invalid)?;
            f(node)
        }

        pub(super) fn insert_dirty(
            &mut self,
            undo: &mut Option<Undo>,
            key: u64,
            value: DirtyNode,
        ) -> core::result::Result<(), NxfsError> {
            if let Some(undo) = undo
                && !Dirty::seen(undo, key)
            {
                let old = self.map.get(&key).map(DirtySnapshot::new);
                if undo.seen_dirty.insert(key) {
                    undo.push(UndoEvent::Dirty(key, old));
                }
            }
            self.map.insert(key, value);
            Ok(())
        }

        pub(super) fn remove_dirty(
            &mut self,
            undo: &mut Option<Undo>,
            key: u64,
        ) -> core::result::Result<Option<DirtyNode>, NxfsError> {
            if let Some(undo) = undo
                && !Dirty::seen(undo, key)
            {
                let old = self.map.get(&key).map(DirtySnapshot::new);
                if undo.seen_dirty.insert(key) {
                    undo.push(UndoEvent::Dirty(key, old));
                }
            }
            Ok(self.map.remove(&key))
        }

        /// Every dirty node, to be closed by the commit (without journaling).
        pub(super) fn closing(&mut self) -> impl Iterator<Item = (u64, &mut DirtyNode)> {
            self.map.iter_mut().map(|(&b, dn)| (b, dn))
        }

        /// Insert, replace (`Some`) or remove (`None`) one item of a dirty
        /// leaf; returns whether the key was there. Only the item is
        /// journaled, not the leaf: undo replays the events backwards, so
        /// they can precede a snapshot of the same leaf. A call that changes
        /// many items of one leaf gets the snapshot, which bounds its undo.
        pub(super) fn set_leaf_item(
            &mut self,
            undo: &mut Option<Undo>,
            block: u64,
            key: Key,
            value: Option<Vec<u8>>,
        ) -> core::result::Result<bool, NxfsError> {
            let node = self.map.get_mut(&block).ok_or(NxfsError::Invalid)?;
            if let Some(undo) = undo
                && !Dirty::seen(undo, block)
                && undo.leaf_items.get(&block) == Some(&LEAF_ITEMS_MAX)
            {
                let old = DirtySnapshot::new(node);
                undo.push(UndoEvent::Dirty(block, Some(old)));
                undo.seen_dirty.insert(block);
            }
            let sort = node.node.sort;
            let Body::Leaf(items) = &mut node.node.body else {
                return Err(NxfsError::Corrupted);
            };
            let old = match (items.binary_search_by(|(k, _)| k.cmp(&key)), value) {
                (Ok(i), Some(v)) => Some(core::mem::replace(&mut items[i].1, v)),
                (Ok(i), None) => Some(items.remove(i).1),
                (Err(i), Some(v)) => {
                    // A leaf holds up to some 200 items: growing its list by
                    // doubling would waste several KiB per changed leaf.
                    if items.len() == items.capacity() {
                        make_room(items, LEAF_GROWTH, sort);
                    }
                    items.insert(i, (key, v));
                    None
                }
                (Err(_), None) => return Ok(false),
            };
            let found = old.is_some();
            let old = old.map(|value| OldValue { sort, value });
            if let Some(undo) = undo
                && !Dirty::seen(undo, block)
            {
                undo.push(UndoEvent::LeafItem(block, key, old));
                *undo.leaf_items.entry(block).or_insert(0) += 1;
            }
            Ok(found)
        }
    }

    impl JournaledMap<u64, i64, RefDelta> {
        pub(super) fn add(&mut self, undo: &mut Option<Undo>, key: u64, delta: i64) {
            if let Some(undo) = undo {
                RefDelta::remember(undo, key, self.map.get(&key).copied());
            }
            *self.map.entry(key).or_insert(0) += delta;
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) enum RangeKind {
        Allocated,
        Pinned,
    }

    #[derive(Clone, Debug)]
    pub(super) struct JournaledRange<F> {
        set: RangeSet,
        field: core::marker::PhantomData<F>,
    }

    impl<F> Default for JournaledRange<F> {
        fn default() -> Self {
            Self {
                set: RangeSet::default(),
                field: core::marker::PhantomData,
            }
        }
    }

    impl<F> From<RangeSet> for JournaledRange<F> {
        fn from(set: RangeSet) -> Self {
            Self {
                set,
                field: core::marker::PhantomData,
            }
        }
    }

    impl<F> JournaledRange<F> {
        pub(super) fn into_inner(self) -> RangeSet {
            self.set
        }
    }

    impl<F> Deref for JournaledRange<F> {
        type Target = RangeSet;

        fn deref(&self) -> &Self::Target {
            &self.set
        }
    }

    pub(super) trait RangeField {
        const KIND: RangeKind;
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Allocated;
    impl RangeField for Allocated {
        const KIND: RangeKind = RangeKind::Allocated;
    }
    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Pinned;
    impl RangeField for Pinned {
        const KIND: RangeKind = RangeKind::Pinned;
    }

    fn remember_range(
        undo: &mut Option<Undo>,
        kind: RangeKind,
        set: &RangeSet,
        keys: impl IntoIterator<Item = u64>,
    ) {
        let Some(undo) = undo else {
            return;
        };
        for key in keys {
            if undo.seen_ranges.insert((kind, key)) {
                undo.events
                    .push(UndoEvent::Range(kind, key, set.0.get(&key).copied()));
            }
        }
    }

    impl<F: RangeField> JournaledRange<F> {
        pub(super) fn insert(&mut self, undo: &mut Option<Undo>, start: u64, len: u64) {
            if len == 0 {
                return;
            }
            let end = start.saturating_add(len);
            let mut keys = BTreeSet::new();
            keys.insert(start);
            if let Some((&a, &b)) = self.set.0.range(..=start).next_back()
                && b >= start
            {
                keys.insert(a);
            }
            keys.extend(self.set.0.range(start..=end).map(|(&a, _)| a));
            remember_range(undo, F::KIND, &self.set, keys);
            self.set.insert(start, len);
        }
    }

    /// Single items journaled per leaf and call before the leaf is copied.
    const LEAF_ITEMS_MAX: u8 = 16;

    /// Items a full leaf list grows by.
    const LEAF_GROWTH: usize = 8;

    #[derive(Clone)]
    enum UndoEvent {
        Dirty(u64, Option<DirtySnapshot>),
        /// One item of a dirty leaf (block, key) and its value before the
        /// change; the leaf had no snapshot in this call yet.
        LeafItem(u64, Key, Option<OldValue>),
        Roots(u64, Option<TreePtr>),
        LoadedRoots(u64, Option<TreePtr>),
        RefDelta(u64, Option<i64>),
        Range(RangeKind, u64, Option<u64>),
        PendingAllocIndex(u64),
    }

    impl UndoEvent {
        /// Whether it says something about an encrypted tree.
        fn is_secret(&self) -> bool {
            match self {
                UndoEvent::Dirty(_, Some(old)) => !old.sort.is_plain(),
                UndoEvent::LeafItem(_, _, Some(old)) => !old.sort.is_plain(),
                _ => false,
            }
        }
    }

    /// The value an item had. One of an encrypted tree is overwritten before
    /// its memory is given back.
    #[derive(Clone)]
    struct OldValue {
        sort: super::TreeSort,
        value: Vec<u8>,
    }

    impl Drop for OldValue {
        fn drop(&mut self) {
            if !self.sort.is_plain() {
                self.value.zeroize();
            }
        }
    }

    /// First-touched copy of a dirty node for rolling back a failed call.
    /// It never leaves RAM, so it is packed compactly (one allocation sized
    /// to the node's contents; no zeroed 4 KiB block, no checksum) and is
    /// unpacked only on rollback, which is rare.
    #[derive(Clone)]
    struct DirtySnapshot {
        sort: super::TreeSort,
        owner: u64,
        level: u8,
        low: Key,
        high: Option<Key>,
        kept: super::super::node::Kept,
        leaf: bool,
        count: usize,
        /// Leaf: per item `key | u16 len | data`. Internal: the entries as in
        /// the node on the disk.
        bytes: Vec<u8>,
    }

    impl Drop for DirtySnapshot {
        fn drop(&mut self) {
            if !self.sort.is_plain() {
                self.bytes.zeroize();
            }
        }
    }

    impl DirtySnapshot {
        fn new(dn: &DirtyNode) -> Self {
            let node = &dn.node;
            let entry_len = node.sort.shape().child_entry();
            let (leaf, count, bytes) = match &node.body {
                Body::Leaf(items) => {
                    let size = items
                        .iter()
                        .map(|(_, d)| KEY_LEN + 2 + d.len())
                        .sum::<usize>();
                    let mut b = Vec::with_capacity(size);
                    let mut k = [0u8; KEY_LEN];
                    for (key, d) in items {
                        key.encode(&mut k);
                        b.extend_from_slice(&k);
                        // A leaf value always fits a 4 KiB block.
                        b.extend_from_slice(&(d.len() as u16).to_le_bytes());
                        b.extend_from_slice(d);
                    }
                    (true, items.len(), b)
                }
                Body::Internal(items) => {
                    let mut b = alloc::vec![0; items.len() * entry_len];
                    for (b, (key, ptr)) in b.chunks_exact_mut(entry_len).zip(items) {
                        let mut at = [0; KEY_LEN + TAGGED_PTR_LEN];
                        key.encode(&mut at);
                        ptr.encode_tagged(&mut at[KEY_LEN..]);
                        b.copy_from_slice(&at[..entry_len]);
                    }
                    (false, items.len(), b)
                }
            };
            Self {
                sort: node.sort,
                owner: node.owner,
                level: node.level,
                low: node.low,
                high: node.high,
                kept: node.kept,
                leaf,
                count,
                bytes,
            }
        }

        fn restore(self) -> DirtyNode {
            let b = &self.bytes;
            let mut at = 0usize;
            let key =
                |at: usize| Key::decode(&b[at..at + KEY_LEN]).expect("dirty undo snapshot key");
            let body = if self.leaf {
                let mut items = Vec::with_capacity(self.count);
                for _ in 0..self.count {
                    let k = key(at);
                    let len =
                        usize::from(u16::from_le_bytes([b[at + KEY_LEN], b[at + KEY_LEN + 1]]));
                    let d = at + KEY_LEN + 2;
                    items.push((k, b[d..d + len].to_vec()));
                    at = d + len;
                }
                Body::Leaf(items)
            } else {
                let entry_len = self.sort.shape().child_entry();
                let mut items = Vec::with_capacity(self.count);
                for entry in b.chunks_exact(entry_len) {
                    let mut full = [0; TAGGED_PTR_LEN];
                    full[..entry_len - KEY_LEN].copy_from_slice(&entry[KEY_LEN..]);
                    let p = TreePtr::decode_tagged(&full).expect("dirty undo snapshot pointer");
                    items.push((key(at), p));
                    at += entry_len;
                }
                Body::Internal(items)
            };
            assert_eq!(at, b.len(), "dirty undo snapshot length");
            DirtyNode::new(Node {
                sort: self.sort,
                owner: self.owner,
                level: self.level,
                low: self.low,
                high: self.high,
                kept: self.kept,
                body,
            })
        }
    }

    #[cfg(test)]
    #[test]
    fn dirty_snapshot_round_trips_leaf_and_internal_nodes() {
        use alloc::vec;
        let k = |o: u64, t: u8, off: u64| Key {
            objectid: o,
            ty: t,
            offset: off,
        };
        let kept = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let leaf = DirtyNode::new(Node {
            sort: super::TreeSort::Plain,
            owner: 5,
            level: 0,
            low: k(1, 2, 3),
            high: Some(k(9, 9, u64::MAX)),
            kept,
            body: Body::Leaf(vec![
                (k(1, 2, 3), vec![]),
                (k(1, 2, 4), vec![7]),
                (k(u64::MAX, 255, u64::MAX), vec![0xA5; 3900]),
            ]),
        });
        let internal = DirtyNode::new(Node {
            sort: super::TreeSort::Plain,
            owner: u64::MAX,
            level: 3,
            low: Key::MIN,
            high: None,
            kept: Default::default(),
            body: Body::Internal(vec![
                (Key::MIN, TreePtr::open(1, 2, 2, super::NODE_PLAIN)),
                (k(4, 5, 6), TreePtr::open(u64::MAX, 9, 2, super::NODE_PLAIN)),
            ]),
        });
        let mut enc_internal = internal.clone();
        enc_internal.node.sort = super::TreeSort::Tags;
        if let Body::Internal(v) = &mut enc_internal.node.body {
            for (i, (_, p)) in v.iter_mut().enumerate() {
                p.kind = super::NODE_ENCRYPTED;
                p.tag = [i as u8 + 1; 16];
            }
        }
        let empty = DirtyNode::new(Node {
            sort: super::TreeSort::Encrypted,
            owner: 1,
            level: 0,
            low: Key::MIN,
            high: None,
            kept: Default::default(),
            body: Body::Leaf(vec![]),
        });
        for n in [leaf, internal, enc_internal, empty] {
            assert_eq!(DirtySnapshot::new(&n).restore(), n);
        }
    }

    #[cfg(test)]
    #[test]
    fn a_dropped_snapshot_of_an_encrypted_node_is_wiped() {
        use crate::engine::windows_tests::{leaves_nothing, only_clear_memory};
        static NUMBER: [u8; 8] = [0x91, 0x2c, 0xe5, 0x47, 0x3b, 0xd8, 0x0a, 0x66];
        only_clear_memory();
        let key = Key::new(u64::from_le_bytes(NUMBER), 1, 0);
        let ptr = TreePtr::open(5, 2, 0, super::NODE_ENCRYPTED);
        for body in [
            Body::Leaf(alloc::vec![(key, Vec::new())]),
            Body::Internal(alloc::vec![(key, ptr)]),
        ] {
            let mut n = Node::new_leaf(7, Key::MIN, None);
            (n.sort, n.body) = (super::TreeSort::Encrypted, body);
            let n = DirtyNode::new(n);
            leaves_nothing(&NUMBER, || drop(DirtySnapshot::new(&n)));
        }
    }

    #[derive(Clone)]
    pub(super) struct Undo {
        tgen: u64,
        used: u64,
        poisoned: bool,
        next_subvol: u64,
        meta_cursor: u64,
        data_cursor: u64,
        zone_mode: usize,
        kind_used: super::PerKind,
        kind_pinned: super::PerKind,
        counts: super::TreeCounts,
        pending_alloc_len: usize,
        pending_free_len: usize,
        cuts: u64,
        new_chunks_len: usize,
        events: Vec<UndoEvent>,
        seen_dirty: BTreeSet<u64>,
        /// Leaf -> item events so far (only leaves not in `seen_dirty`).
        leaf_items: BTreeMap<u64, u8>,
        seen_roots: BTreeSet<u64>,
        seen_loaded_roots: BTreeSet<u64>,
        seen_ref_delta: BTreeSet<u64>,
        seen_ranges: BTreeSet<(RangeKind, u64)>,
        work: bool,
        /// An event is of an encrypted tree.
        secret: bool,
    }

    impl Drop for Undo {
        fn drop(&mut self) {
            if self.secret {
                // (The keys: the values are wiped by themselves.)
                self.events.clear();
                self.events.spare_capacity_mut().zeroize();
            }
        }
    }

    impl Undo {
        fn push(&mut self, event: UndoEvent) {
            self.secret |= event.is_secret();
            if self.secret && self.events.len() == self.events.capacity() {
                let more = self.events.len();
                make_room(&mut self.events, more, super::TreeSort::Encrypted);
            }
            self.events.push(event);
        }

        pub(super) fn start(txn: &Txn) -> Self {
            Self {
                tgen: txn.tgen,
                used: txn.used,
                poisoned: txn.poisoned,
                next_subvol: txn.next_subvol,
                meta_cursor: txn.meta_cursor,
                data_cursor: txn.data_cursor,
                zone_mode: txn.zone_mode,
                kind_used: txn.kind_used,
                kind_pinned: txn.kind_pinned,
                counts: txn.counts,
                pending_alloc_len: txn.pending_alloc.len(),
                pending_free_len: txn.pending_free.len(),
                cuts: txn.cuts,
                new_chunks_len: txn.new_chunks.len(),
                events: Vec::new(),
                seen_dirty: BTreeSet::new(),
                leaf_items: BTreeMap::new(),
                seen_roots: BTreeSet::new(),
                seen_loaded_roots: BTreeSet::new(),
                seen_ref_delta: BTreeSet::new(),
                seen_ranges: BTreeSet::new(),
                work: txn.work,
                secret: false,
            }
        }

        #[cfg(test)]
        pub(super) fn entry_count(&self) -> usize {
            self.events.len()
        }

        #[cfg(all(test, not(debug_assertions)))]
        pub(super) fn push_unmatched(&mut self) {
            let event = UndoEvent::LeafItem(u64::MAX, Key::MIN, None);
            self.events.push(event);
        }

        pub(super) fn pending_alloc_index_inserted(&mut self, start: u64) {
            self.events.push(UndoEvent::PendingAllocIndex(start));
        }

        fn restore_map_entry<K: Ord + Copy, V>(map: &mut BTreeMap<K, V>, key: K, old: Option<V>) {
            map.remove(&key);
            if let Some(value) = old {
                map.insert(key, value);
            }
        }

        /// Put one leaf item back. `false`: the leaf is not there, which
        /// the order of the events rules out.
        fn restore_leaf_item(txn: &mut Txn, block: u64, key: Key, old: Option<OldValue>) -> bool {
            let Some(node) = txn.dirty.map.get_mut(&block) else {
                return false;
            };
            let sort = node.node.sort;
            let Body::Leaf(items) = &mut node.node.body else {
                return false;
            };
            // (What is replaced goes into `old`, which wipes it.)
            match (items.binary_search_by(|(k, _)| k.cmp(&key)), old) {
                (Ok(i), Some(mut old)) => core::mem::swap(&mut items[i].1, &mut old.value),
                (Ok(i), None) => {
                    let value = items.remove(i).1;
                    drop(OldValue { sort, value });
                }
                (Err(i), Some(mut old)) => {
                    make_room(items, 1, sort);
                    items.insert(i, (key, core::mem::take(&mut old.value)));
                }
                (Err(_), None) => return false,
            }
            true
        }

        /// A group was closed: also before the call, nobody could have had
        /// these blocks.
        pub(super) fn lose_blocks(&mut self, kind: usize, blocks: u64) {
            self.kind_used[kind] += blocks;
        }

        /// Whether the call allocated blocks.
        pub(super) fn took_blocks(&self) -> bool {
            self.events
                .iter()
                .any(|e| matches!(e, UndoEvent::Range(RangeKind::Allocated, ..)))
        }

        /// Undo the call. Returns the chunks it made, and `false` if an
        /// event did not fit the state: the transaction is then unusable.
        pub(super) fn rollback(mut self, txn: &mut Txn) -> (Vec<ChunkItem>, bool) {
            let mut intact = true;
            txn.known = Default::default();
            while let Some(event) = self.events.pop() {
                match event {
                    UndoEvent::LeafItem(block, key, old) => {
                        if !Self::restore_leaf_item(txn, block, key, old) {
                            intact = false;
                        }
                    }
                    UndoEvent::Dirty(key, old) => {
                        let old = old.map(DirtySnapshot::restore);
                        Self::restore_map_entry(&mut txn.dirty.map, key, old);
                    }
                    UndoEvent::Roots(key, old) => {
                        Self::restore_map_entry(&mut txn.roots.map, key, old)
                    }
                    UndoEvent::LoadedRoots(key, old) => {
                        Self::restore_map_entry(&mut txn.loaded_roots.map, key, old)
                    }
                    UndoEvent::RefDelta(key, old) => {
                        Self::restore_map_entry(&mut txn.ref_delta.map, key, old)
                    }
                    UndoEvent::Range(kind, key, old) => {
                        let set = match kind {
                            RangeKind::Allocated => &mut txn.allocated.set,
                            RangeKind::Pinned => &mut txn.pinned.set,
                        };
                        Self::restore_map_entry(&mut set.0, key, old);
                    }
                    UndoEvent::PendingAllocIndex(start) => {
                        txn.pending_alloc_index.remove(start);
                    }
                }
            }
            txn.tgen = self.tgen;
            txn.used = self.used;
            txn.poisoned = self.poisoned;
            txn.next_subvol = self.next_subvol;
            txn.meta_cursor = self.meta_cursor;
            txn.data_cursor = self.data_cursor;
            txn.zone_mode = self.zone_mode;
            txn.kind_used = self.kind_used;
            txn.kind_pinned = self.kind_pinned;
            txn.counts = self.counts;
            txn.work = self.work;
            txn.pending_alloc.truncate(self.pending_alloc_len);
            txn.pending_free.truncate(self.pending_free_len);
            txn.cuts = self.cuts;
            (txn.new_chunks.split_off(self.new_chunks_len), intact)
        }
    }
}

/// Which tree nodes a commit that frees blocks will change. Frees are
/// queued, and each can lie in another leaf of the extent and free-space
/// trees. A changed node moves, so its old block is freed too, which can
/// change yet another leaf. All changed nodes are in memory until the commit
/// is written.
pub(crate) struct CommitBudget {
    limit: usize,
    /// `limit` is in blocks, by `settle_limit` (`Store::commit_blocks`).
    count_only: bool,
    /// Clean nodes that the commit will copy, by block.
    nodes: BTreeSet<u64>,
    /// Fences of the leaves among them (and of dirty ones), per tree.
    extent: Vec<(Key, Option<Key>)>,
    free: Vec<(Key, Option<Key>)>,
    /// Queued frees looked at.
    seen: usize,
    /// The last count, and the most it has grown between two checks.
    last: Option<usize>,
    most: usize,
}

/// Items a call may always free before it asks `commit_is_full`: so each
/// makes progress, and a small file never leaves work behind only because the
/// batch it is in has already changed much.
pub(crate) const COMMIT_MIN_FREES: usize = 4;

/// The nodes from the root of a tree to a leaf, and the child taken at each inner one.
struct Path {
    blocks: [u64; MAX_TREE_DEPTH as usize],
    idx: [u16; MAX_TREE_DEPTH as usize],
    len: usize,
}

impl Path {
    fn new(root: u64) -> Self {
        let mut path = Self {
            blocks: [0; MAX_TREE_DEPTH as usize],
            idx: [0; MAX_TREE_DEPTH as usize],
            len: 1,
        };
        path.blocks[0] = root;
        path
    }

    /// Go down to `block`, child `i` of the last node.
    fn push(&mut self, i: usize, block: u64) -> Result<()> {
        *self.blocks.get_mut(self.len).ok_or(NxfsError::Corrupted)? = block;
        self.idx[self.len - 1] = u16::try_from(i).map_err(|_| NxfsError::Corrupted)?;
        self.len += 1;
        Ok(())
    }

    fn blocks(&self) -> &[u64] {
        &self.blocks[..self.len]
    }

    fn leaf(&self) -> u64 {
        self.blocks[self.len - 1]
    }

    /// Which child of node `level` (0: the root) is on the path.
    fn child(&self, level: usize) -> usize {
        self.idx[level].into()
    }
}

/// A leaf of `tree` that this transaction has copied, with its limits. While it is
/// there and has them, a change of a key between them needs no way from the root.
#[derive(Clone, Copy)]
struct KnownLeaf {
    tree: u64,
    block: u64,
    low: Key,
    high: Option<Key>,
}

/// Those used last. A write changes the tree of the file, the extent tree, and the
/// checksum tree in two places. (On the heap: a transaction is moved on the stack.)
#[derive(Clone, Default)]
struct KnownLeaves {
    leaves: Vec<KnownLeaf>,
    next: usize,
}

impl KnownLeaves {
    const MOST: usize = 4;

    /// (Without memory for it, the leaf is looked up again.)
    fn add(&mut self, leaf: KnownLeaf) {
        if let Some(old) = self.leaves.get_mut(self.next) {
            *old = leaf;
        } else {
            let full = self.leaves.len() == self.leaves.capacity();
            if full && self.leaves.try_reserve_exact(Self::MOST).is_err() {
                return;
            }
            self.leaves.push(leaf);
        }
        self.next = (self.next + 1) % Self::MOST;
    }

    /// `tree` gets another root, or goes.
    fn forget(&mut self, tree: u64) {
        self.leaves.retain(|l| l.tree != tree);
        self.next = self.leaves.len() % Self::MOST;
    }
}

/// Running transaction.
#[derive(Clone)]
struct Txn {
    tgen: u64,
    /// Working root pointers (tree id -> pointer) for trees touched.
    roots: txn_undo::JournaledMap<u64, TreePtr, txn_undo::Roots>,
    /// Root pointers as recorded in the root tree when first loaded.
    loaded_roots: txn_undo::JournaledMap<u64, TreePtr, txn_undo::LoadedRoots>,
    /// Nodes written in this transaction, by block.
    dirty: txn_undo::JournaledMap<u64, DirtyNode, txn_undo::Dirty>,
    /// Incompat feature bits to set in the labels when this transaction
    /// commits (e.g. `INCOMPAT_ENCRYPTION` with the first encrypted
    /// subvolume).
    work: bool,
    pending_alloc: Vec<AllocEvent>,
    pending_alloc_index: PendingAllocIndex,
    pending_free: Vec<(u64, u64)>,
    /// Extent items that the frees will leave of the items they cut.
    cuts: u64,
    /// Every extent allocated in this transaction (phase-1 invariant).
    allocated: txn_undo::JournaledRange<txn_undo::Allocated>,
    /// Freed in this transaction: not allocatable until the commit is durable.
    pinned: txn_undo::JournaledRange<txn_undo::Pinned>,
    used: u64,
    /// A mutating call failed part-way: the transaction can only abort.
    poisoned: bool,
    /// Pending reference-count changes, by extent start; applied at
    /// commit, and counted by `refcount` so decisions inside the
    /// transaction see them.
    ref_delta: txn_undo::JournaledMap<u64, i64, txn_undo::RefDelta>,
    /// The changed groups, once the commit has settled everything else.
    folded: Vec<NewGroup>,
    next_subvol: u64,
    meta_cursor: u64,
    data_cursor: u64,
    /// Allocation mode in progress (`MODE_*`).
    zone_mode: usize,
    /// Blocks used per kind (`KIND_*`), this transaction's view.
    kind_used: PerKind,
    /// Blocks in `pinned` per kind: `kind_used` no longer counts them, but
    /// this transaction cannot allocate them.
    kind_pinned: PerKind,
    /// The numbers of the trees for the slot, this transaction's view.
    counts: TreeCounts,
    /// Dynamic pool: chunks this transaction made (POOLS 7).
    new_chunks: Vec<ChunkItem>,
    known: KnownLeaves,
    undo: Option<txn_undo::Undo>,
}

impl Txn {
    fn push_pending_alloc(&mut self, event: AllocEvent) {
        let index = self.pending_alloc.len();
        self.pending_alloc_index
            .insert(event.start, event.len, index, &mut self.undo);
        self.pending_alloc.push(event);
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ZoneSnapshot {
    excl: [BTreeMap<u64, u64>; 3],
    kinds: BTreeMap<u64, (u64, usize)>,
    raidz: BTreeMap<u64, (u64, u64)>,
    caps: Option<PerKind>,
    typed: bool,
}

#[cfg(test)]
pub(crate) struct TxnSnapshot {
    txn: Box<Txn>,
    chunks: Vec<ChunkItem>,
    zones: ZoneSnapshot,
}

#[cfg(test)]
impl Txn {
    fn test_changed_fields(&self, expected: &Self) -> Vec<&'static str> {
        let mut changed = Vec::new();
        if self.tgen != expected.tgen {
            changed.push("tgen");
        }
        if self.roots != expected.roots {
            changed.push("roots");
        }
        if self.loaded_roots != expected.loaded_roots {
            changed.push("loaded_roots");
        }
        if self.dirty != expected.dirty {
            changed.push("dirty");
        }
        if self.work != expected.work {
            changed.push("work");
        }
        if self.pending_alloc != expected.pending_alloc {
            changed.push("pending_alloc");
        }
        if self.pending_alloc_index.0 != expected.pending_alloc_index.0 {
            changed.push("pending_alloc_index");
        }
        if self.pending_free != expected.pending_free {
            changed.push("pending_free");
        }
        if self.cuts != expected.cuts {
            changed.push("cuts");
        }
        if self.allocated.0 != expected.allocated.0 {
            changed.push("allocated");
        }
        if self.pinned.0 != expected.pinned.0 {
            changed.push("pinned");
        }
        if self.used != expected.used {
            changed.push("used");
        }
        if self.poisoned != expected.poisoned {
            changed.push("poisoned");
        }
        if self.ref_delta != expected.ref_delta {
            changed.push("ref_delta");
        }
        if self.next_subvol != expected.next_subvol {
            changed.push("next_subvol");
        }
        if self.meta_cursor != expected.meta_cursor {
            changed.push("meta_cursor");
        }
        if self.data_cursor != expected.data_cursor {
            changed.push("data_cursor");
        }
        if self.zone_mode != expected.zone_mode {
            changed.push("zone_mode");
        }
        if self.kind_used != expected.kind_used {
            changed.push("kind_used");
        }
        if self.kind_pinned != expected.kind_pinned {
            changed.push("kind_pinned");
        }
        if self.counts != expected.counts {
            changed.push("counts");
        }
        if self.new_chunks != expected.new_chunks {
            changed.push("new_chunks");
        }
        changed
    }

    fn assert_test_eq(&self, expected: &Self, context: &str) {
        let Txn {
            tgen: actual_tgen,
            roots: actual_roots,
            loaded_roots: actual_loaded_roots,
            dirty: actual_dirty,
            work: actual_work,
            pending_alloc: actual_pending_alloc,
            pending_alloc_index: actual_pending_alloc_index,
            pending_free: actual_pending_free,
            cuts: actual_cuts,
            allocated: actual_allocated,
            pinned: actual_pinned,
            used: actual_used,
            poisoned: actual_poisoned,
            ref_delta: actual_ref_delta,
            folded: _,
            next_subvol: actual_next_subvol,
            meta_cursor: actual_meta_cursor,
            data_cursor: actual_data_cursor,
            zone_mode: actual_zone_mode,
            kind_used: actual_kind_used,
            kind_pinned: actual_kind_pinned,
            counts: actual_counts,
            new_chunks: actual_new_chunks,
            known: _,
            undo: actual_undo,
        } = self;
        let Txn {
            tgen: expected_tgen,
            roots: expected_roots,
            loaded_roots: expected_loaded_roots,
            dirty: expected_dirty,
            work: expected_work,
            pending_alloc: expected_pending_alloc,
            pending_alloc_index: expected_pending_alloc_index,
            pending_free: expected_pending_free,
            cuts: expected_cuts,
            allocated: expected_allocated,
            pinned: expected_pinned,
            used: expected_used,
            poisoned: expected_poisoned,
            ref_delta: expected_ref_delta,
            folded: _,
            next_subvol: expected_next_subvol,
            meta_cursor: expected_meta_cursor,
            data_cursor: expected_data_cursor,
            zone_mode: expected_zone_mode,
            kind_used: expected_kind_used,
            kind_pinned: expected_kind_pinned,
            counts: expected_counts,
            new_chunks: expected_new_chunks,
            known: _,
            undo: expected_undo,
        } = expected;
        assert!(actual_undo.is_none(), "{context}: Txn.undo");
        assert!(expected_undo.is_none(), "{context}: oracle Txn.undo");
        assert_eq!(actual_tgen, expected_tgen, "{context}: Txn.tgen");
        assert_eq!(actual_roots, expected_roots, "{context}: Txn.roots");
        assert_eq!(
            actual_loaded_roots, expected_loaded_roots,
            "{context}: Txn.loaded_roots"
        );
        assert_eq!(actual_dirty, expected_dirty, "{context}: Txn.dirty");
        assert_eq!(actual_work, expected_work, "{context}: Txn.work");
        assert_eq!(
            actual_pending_alloc, expected_pending_alloc,
            "{context}: Txn.pending_alloc"
        );
        assert_eq!(
            actual_pending_alloc_index.0, expected_pending_alloc_index.0,
            "{context}: Txn.pending_alloc_index"
        );
        assert_eq!(
            actual_pending_free, expected_pending_free,
            "{context}: Txn.pending_free"
        );
        assert_eq!(actual_cuts, expected_cuts, "{context}: Txn.cuts");
        assert_eq!(
            actual_allocated.0, expected_allocated.0,
            "{context}: Txn.allocated"
        );
        assert_eq!(actual_pinned.0, expected_pinned.0, "{context}: Txn.pinned");
        assert_eq!(actual_used, expected_used, "{context}: Txn.used");
        assert_eq!(
            actual_poisoned, expected_poisoned,
            "{context}: Txn.poisoned"
        );
        assert_eq!(
            actual_ref_delta, expected_ref_delta,
            "{context}: Txn.ref_delta"
        );
        assert_eq!(
            actual_next_subvol, expected_next_subvol,
            "{context}: Txn.next_subvol"
        );
        assert_eq!(
            actual_meta_cursor, expected_meta_cursor,
            "{context}: Txn.meta_cursor"
        );
        assert_eq!(
            actual_data_cursor, expected_data_cursor,
            "{context}: Txn.data_cursor"
        );
        assert_eq!(
            actual_zone_mode, expected_zone_mode,
            "{context}: Txn.zone_mode"
        );
        assert_eq!(
            actual_kind_used, expected_kind_used,
            "{context}: Txn.kind_used"
        );
        assert_eq!(
            actual_kind_pinned, expected_kind_pinned,
            "{context}: Txn.kind_pinned"
        );
        assert_eq!(actual_counts, expected_counts, "{context}: Txn.counts");
        assert_eq!(
            actual_new_chunks, expected_new_chunks,
            "{context}: Txn.new_chunks"
        );
    }
}

/// `Store::deferred`, `undiscarded` and `deferred_all`.
type HeldBack = (
    VecDeque<(u64, RangeSet)>,
    RangeSet,
    RangeSet,
    Option<BTreeMap<u64, Group>>,
);

/// `Store::node_to_drop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToDrop {
    /// The encrypted node that the item means.
    Its,
    /// A good plain node: an earlier subvolume had this number, and a snapshot
    /// of it still uses the node.
    Plain,
    /// Something else, damaged, or it cannot be read.
    Other,
}

pub struct Store<D: BlockDevice> {
    pub dev: D,
    pub label: Box<Label>,
    /// The last commit, and the bytes of its slot: the next one is a changed copy.
    pub committed: CommitSlot,
    pub(crate) slot_bytes: Box<[u8; BLOCK]>,
    commit_id: u64,
    /// Of this session, if it can write (FORMAT 3.1).
    session_id: u64,
    bad_slot_places: Vec<u64>,
    /// The volume has a feature that this version does not know.
    later: bool,
    read_only: bool,
    /// Only reading was asked for, by the mount or a remount.
    asked_read_only: bool,
    /// Set: `remount_rw` must refuse it.
    why_read_only: Option<WhyReadOnly>,
    /// The first ring has no good slot (`FirstRingLost`), whatever the reason above is.
    first_ring_lost: Option<bool>,
    needs_remount: bool,
    /// The mount is not complete: if memory is missing, it can be done again.
    starting: bool,
    /// mount_count recorded by this session's commits (committed + 1 for a
    /// read-write mount): counts read-write sessions that changed anything.
    session_mount_count: u64,
    /// The newest commit at mount carried the clean-unmount flag.
    was_clean: bool,
    /// Clean-node cache, block scratch and corrected-read count, behind
    /// one cell so the read path takes `&self` (`ncache`).
    nc: Cell<NodeCache>,
    /// (On the heap: a commit moves it around, and it is large for a kernel stack.)
    txn: Option<Box<Txn>>,
    meta_cursor: u64,
    data_cursor: u64,
    /// Locality policy: set for `MODE_META`/`MODE_DATA` once that kind's
    /// preferred half of a single device had no fit, so later allocations
    /// go straight to the whole device instead of rescanning the full half.
    /// Cleared at each commit (frees may have reopened the half).
    locality_full: [bool; 2],
    /// Test builds: how often each kind fell back to the whole device.
    #[cfg(test)]
    pub(crate) locality_fallbacks: [u64; 2],
    /// The locality preference is on (`MountOptions::locality`).
    pub(crate) locality: bool,
    metadata_locality: bool,
    /// Tallest tree root level seen (mount and commits): sizes the
    /// up-front metadata reservation (G1).
    max_level: u8,
    /// Real id of the subvolume the `CUR_SUBVOL` alias names.
    selected: u64,
    /// See `work_in_new_tree`.
    in_new_tree: Option<u64>,
    /// A plain subvolume and the key for the hashes of its names, so that they
    /// need no look into the root tree. (Neither changes as long as it lives.)
    name_key: (u64, [u8; 16]),
    /// During a repair: subvolumes whose fields do not agree, and what they are
    /// in truth; `None` if nobody can tell (REPAIR 2; 3, step 1).
    pub(crate) seen_through: BTreeMap<u64, Option<Status>>,
    /// The same for subvolumes whose root pointer is wrong: the right one.
    pub(crate) right_roots: BTreeMap<u64, TreePtr>,
    /// During a repair of a volume without unknown features: a node that says that it is
    /// of a later version is a damaged one (COMPATIBILITY 5).
    unknown_is_damage: bool,
    /// During a salvage: by its block, what is read in the place of a damaged node
    /// (REPAIR 4.1).
    stand_ins: BTreeMap<u64, (TreePtr, Node)>,
    /// Pool allocation zones (empty on a single device).
    zones: Zones,
    /// Blocks per kind (`KIND_*`) that nobody can have, as of the last commit:
    /// the used ones, and all of closed groups.
    kind_used: PerKind,
    /// The nodes of the volume's own trees, if somebody asked for them since the
    /// last commit.
    volume_nodes: Option<VolumeNodes>,
    /// There is room to join new nodes with old neighbours (`Store::may`).
    join_old: bool,
    /// The class of the running call.
    class: Class,
    /// Pool: the committed chunks and blocked ranges the zones were built
    /// from (dynamic pools rebuild the zones as chunks are made).
    pool_chunks: Vec<ChunkItem>,
    pub(crate) pool_blocked: RangeSet,
    /// Blocks freed by recent commits, by the generation that freed them:
    /// the trees of the older slots still in the commit ring may reference
    /// them, so they are neither reused nor discarded until `COMPLETE_COMMITS - 1`
    /// newer commits are durable.
    deferred: VecDeque<(u64, RangeSet)>,
    /// Freed blocks whose ring hold has ended but which have not been
    /// discarded yet. Kept in `deferred_all` so they remain unallocatable
    /// until `discard_some` discards them or `use_held_back` needs them.
    undiscarded: RangeSet,
    pub(crate) discards: Discards,
    /// See `Volume::set_reclaim_blocks_per_txn`.
    pub(crate) commit_blocks: Option<usize>,
    /// Union of `deferred` and `undiscarded`, for the allocator's overlap
    /// checks.
    deferred_all: RangeSet,
    /// Per data and tree-node allocation mode: ranges in which a search found
    /// nothing to allocate (`alloc_run_once`), so that the next one skips
    /// them. Scattered overwrites leave thousands of gaps that cannot be used
    /// before a later commit, and every search near them walked over them
    /// all. A block leaves these sets when it can become available; that one
    /// is missing here costs time, not space.
    full: [RangeSet; 2],
    /// The block groups by their start, as of the last commit (and those that
    /// the running transaction makes). `None`: not needed so far.
    groups: Option<BTreeMap<u64, Group>>,
    /// Counts what is read into and written from `Group::bits`.
    group_clock: u64,
    /// Most heap bytes of bitmaps (`usize::MAX`: no limit).
    bitmap_bytes: usize,
    /// First bitmap block of each group -> its start.
    bitmap_places: BTreeMap<u64, u64>,
    /// The sets of held blocks and the groups as they were before a repair's
    /// rebuild corrected them, to put back if that transaction aborts.
    held_before_rebuild: Option<HeldBack>,
    /// The old ends of a volume that has grown, ascending (FORMAT 3.3): the 17 blocks
    /// before each are never used.
    old_ends: Vec<u64>,
    /// The running commit makes the volume larger: the records of its slot.
    growth: Option<crate::format::records::Records>,
    /// Generation of the newest valid-CRC slot that mount skipped because
    /// its trees did not validate (read-only fallback); None otherwise.
    fallback_from: Option<u64>,
    /// How often memory had been missing (`no_mem_count`) when the run began that
    /// judges what is on the disk: `watch_memory`.
    memory_watch: Option<usize>,
    /// Unlocked encryption roots' session keys (root id -> heap keys,
    /// zeroized on drop). `None` on plain volumes (8 bytes on `Store`).
    /// Boxed: `Store` is moved through mount frames.
    #[allow(clippy::box_collection)]
    crypt_keys: Option<Box<BTreeMap<u64, RootSessionKeys>>>,
    /// Active online metadata-check pin (8 bytes when idle).
    check_pin: Option<Box<check_pin::CheckPin>>,
    next_pin_id: u64,
    last_pin_abort: Option<(u64, check_pin::CheckAbort)>,
}

/// Allocation zones of a pool (POOLS 3, 5.2 and 7):
/// system chunks hold only the device tree; in a raidz pool, metadata
/// chunks hold only tree nodes and raidz chunks only data; blocked ranges
/// (chunks with a missing member) take no new allocations.
#[derive(Clone, Debug, Default)]
pub struct Zones {
    /// Excluded ranges per allocation mode (`MODE_*`).
    excl: [RangeSet; 3],
    /// Typed chunks: start -> (length, kind). Ranges not listed are mixed.
    kinds: BTreeMap<u64, (u64, usize)>,
    /// Raidz data chunks: start -> (length, data blocks per row).
    raidz: BTreeMap<u64, (u64, u64)>,
    /// Usable capacity per kind (blocked ranges excluded); `None` on a
    /// single device (all mixed).
    caps: Option<PerKind>,
    /// The pool has typed (metadata / raidz data) chunks.
    typed: bool,
    /// Chunks that take no new blocks.
    shut: RangeSet,
}

/// Block kinds (zones): mixed (data and metadata), metadata only, raidz
/// data only, system (device tree).
pub const KIND_MIXED: usize = 0;
pub const KIND_META: usize = 1;
pub const KIND_DATA: usize = 2;
pub const KIND_SYS: usize = 3;
/// Only for counting: blocks of chunks that take no new ones.
const KIND_SHUT: usize = 4;
/// Blocks of each kind.
type PerKind = [u64; 5];
/// Allocation modes: tree nodes, file data, device-tree nodes.
pub const MODE_META: usize = 0;
pub const MODE_DATA: usize = 1;
pub const MODE_DEVICE: usize = 2;

/// Kinds each mode may allocate from.
fn mode_kinds(mode: usize) -> &'static [usize] {
    match mode {
        MODE_META => &[KIND_MIXED, KIND_META],
        MODE_DATA => &[KIND_MIXED, KIND_DATA],
        _ => &[KIND_SYS],
    }
}

impl Zones {
    /// Zones from the pool's chunks and the blocked ranges, for a data
    /// region ending at `data_end`.
    pub fn new(chunks: &[ChunkItem], blocked: &RangeSet, data_end: u64) -> Self {
        let mut z = Zones::default();
        let mut caps: PerKind = [0; 5];
        let mut by_kind: [RangeSet; 4] = Default::default();
        for c in chunks {
            let kind = match c.flags {
                CHUNK_SYSTEM => KIND_SYS,
                CHUNK_METADATA => KIND_META,
                CHUNK_DATA => KIND_DATA,
                _ => KIND_MIXED,
            };
            if kind != KIND_MIXED {
                z.kinds.insert(c.logical, (c.len, kind));
            }
            if let Some((_, d)) = c.raidz() {
                z.raidz.insert(c.logical, (c.len, d));
            }
            if kind == KIND_META || kind == KIND_DATA {
                z.typed = true;
            }
            by_kind[kind].insert(c.logical, c.len);
            let usable = c.len - overlap_len(blocked, c.logical, c.len);
            caps[kind] += usable;
        }
        // A mode excludes every range of a kind it may not use, and
        // blocked ranges.
        for (mode, excl) in z.excl.iter_mut().enumerate() {
            let allowed = mode_kinds(mode);
            for (kind, set) in by_kind.iter().enumerate() {
                if !allowed.contains(&kind) {
                    for (&a, &b) in &set.0 {
                        excl.insert(a, b - a);
                    }
                }
            }
            for (&a, &b) in &blocked.0 {
                excl.insert(a, b - a);
            }
        }
        let _ = data_end;
        z.caps = Some(caps);
        z.shut = blocked.clone();
        z
    }

    /// `kind_of`, or `KIND_SHUT`: what a used or free block counts as.
    fn counts_as(&self, b: u64) -> usize {
        match self.shut.first_overlap(b, b.saturating_add(1)) {
            Some(_) => KIND_SHUT,
            None => self.kind_of(b),
        }
    }

    /// Kind of block `b`.
    pub fn kind_of(&self, b: u64) -> usize {
        match self.kinds.range(..=b).next_back() {
            Some((&s, &(l, k))) if b < s + l => k,
            _ => KIND_MIXED,
        }
    }

    /// Raidz geometry of block `b`'s chunk: (start, length, row size).
    pub fn raidz_at(&self, b: u64) -> Option<(u64, u64, u64)> {
        match self.raidz.range(..=b).next_back() {
            Some((&s, &(l, d))) if b < s + l => Some((s, l, d)),
            _ => None,
        }
    }
}

/// Blocks of [s, s+len) that `set` covers.
fn overlap_len(set: &RangeSet, s: u64, len: u64) -> u64 {
    let e = s + len;
    let mut n = 0;
    let mut cur = s;
    while let Some((a, b)) = set.first_overlap(cur, e) {
        let (lo, hi) = (a.max(cur), b.min(e));
        n += hi - lo;
        cur = hi;
    }
    n
}

/// Default node-cache capacity (cached nodes, at most about 9 KiB each;
/// `docs/API.md` 7).
pub const CACHE_LIMIT: usize = 4096;

/// Alias tree id for the selected subvolume: public tree-taking
/// calls map it to `selected`. Never stored on disk.
pub const CUR_SUBVOL: u64 = 0;

pub use crate::format::slot::{SLOT_CLEAN, SLOT_DEGRADED, SLOT_WORK};

/// How many of the newest commits stay complete (FORMAT 8, "Reuse").
pub const COMPLETE_COMMITS: u64 = 4;

/// Opaque snapshot of a running transaction.
/// The transaction, and the device's mark (pending RAID-Z rows).
pub struct SavePoint(u64, (usize, usize));

#[cfg(test)]
pub(crate) struct TestFullSavePoint(Txn, u64);

/// Blocks of `total` for metadata that ordinary work leaves free (SPACE 5). A
/// choice: what deletions need is worked out apart from it (`Shape`).
pub fn reserve_for(total: u64) -> u64 {
    (total / 100).min(262_144)
}

impl<D: BlockDevice> Store<D> {
    // ------------------------------------------------------------------
    // Device helpers
    // ------------------------------------------------------------------

    fn read_raw_into(&self, block: u64, buf: &mut [u8; BLOCK]) -> Result<()> {
        self.dev.read_block(block, buf).map_err(device_error)
    }

    fn write_raw(&mut self, block: u64, b: &[u8; BLOCK]) -> Result<()> {
        self.dev.write_block(block, b).map_err(device_error)
    }

    /// Switch an active session to read-only (no transaction may be running).
    pub fn remount_ro(&mut self) -> Result<()> {
        if self.txn.is_some() {
            return Err(NxfsError::Invalid);
        }
        self.read_only = true;
        self.asked_read_only = true;
        self.forget_deferred();
        Ok(())
    }

    /// Switch a clean read-only session to read-write, healing backup labels
    /// and protecting older ring slots before accepting writes.
    #[inline(never)]
    pub fn remount_rw(&mut self, now: (u64, u32), extra: &[u8]) -> Result<()> {
        if self.needs_remount {
            return Err(NxfsError::Io);
        }
        if self.why_read_only.is_some() {
            return Err(NxfsError::ReadOnly);
        }
        if !self.read_only {
            return Ok(()); // (also with an open transaction)
        }
        if self.txn.is_some() {
            return Err(NxfsError::Invalid);
        }
        self.enough_members();
        if self.why_read_only.is_some() {
            return Err(NxfsError::ReadOnly);
        }
        // (A pool may write new slots at once, and they name the session.)
        self.start_session(now, extra);
        // (Counted only when it has worked: it can be tried again.)
        self.start_writing()?;
        if self.needs_remount {
            return Err(NxfsError::Io);
        }
        if self.why_read_only.is_some() {
            return Err(NxfsError::ReadOnly);
        }
        self.session_mount_count = self.committed.mount_count.saturating_add(1);
        self.read_only = false;
        self.asked_read_only = false;
        Ok(())
    }

    /// A run begins that judges what is on the disk (repair, resilver, scrub).
    /// Until `end_memory_watch` with what this returned, nothing is committed
    /// once memory was missing anywhere: some layer may have taken that for
    /// damage. The run fails with `NoMem` then, and can be tried again.
    pub(crate) fn watch_memory(&mut self) -> Option<usize> {
        let outer = self.memory_watch;
        self.memory_watch = outer.or_else(|| Some(no_mem_count()));
        outer
    }

    pub(crate) fn end_memory_watch(&mut self, outer: Option<usize>) {
        self.memory_watch = outer;
    }

    /// In such a run: nothing that was judged so far is used any more.
    pub(crate) fn restart_memory_watch(&mut self) {
        if let Some(n) = &mut self.memory_watch {
            *n = no_mem_count();
        }
    }

    /// In such a run: `NoMem` if memory was missing since it began. To be asked
    /// before anything is judged or written that no commit of this run carries.
    pub(crate) fn enough_memory(&self) -> Result<()> {
        match self.memory_watch {
            Some(n) if n != no_mem_count() => Err(NxfsError::NoMem),
            _ => Ok(()),
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn needs_remount(&self) -> bool {
        self.needs_remount
    }

    pub fn generation(&self) -> u64 {
        self.committed.generation
    }

    pub fn in_txn(&self) -> bool {
        self.txn.is_some()
    }

    fn txn(&mut self) -> Result<&mut Txn> {
        self.txn.as_deref_mut().ok_or(NxfsError::Invalid)
    }

    /// Pool: install allocation zones (system chunks from the label, and
    /// `blocked` chunk ranges with a missing member).
    /// Must run before the first transaction of the session.
    pub fn set_zones(&mut self, chunks: &[ChunkItem], blocked: &[(u64, u64)]) -> Result<()> {
        if !self.is_pool() || self.txn.is_some() {
            return Err(NxfsError::Invalid);
        }
        let mut b = RangeSet::default();
        for &(s, l) in blocked {
            b.insert(s, l);
        }
        self.zones = Zones::new(chunks, &b, self.data_end());
        self.forget_full();
        self.pool_chunks = chunks.to_vec();
        self.pool_blocked = b;
        // Use per kind from the numbers in the groups. Without them it can still be read
        // (`begin_session`), and nothing counts as available.
        if but_no_mem(self.load_groups())?.is_none() {
            self.kind_used = self.caps();
        }
        self.count_kinds();
        Ok(())
    }

    /// Pool: a member failed since the last call, so more chunks may take writes
    /// now. Also inside a transaction, and before the space is checked: a call
    /// that is refused for lack of space never gets to `begin`.
    pub(crate) fn refresh_blocked(&mut self) {
        if let Some(blocked) = self.dev.pool_mut().and_then(|p| p.newly_blocked()) {
            self.block_ranges(blocked);
        }
    }

    /// Whether the groups on members that are being removed can be used and count, as
    /// they do for deletions if the others have no room (POOLS 7).
    pub(crate) fn use_leaving(&mut self, on: bool) {
        if self.dev.pool_mut().is_some_and(|p| p.use_leaving(on)) {
            self.refresh_blocked();
        }
    }

    fn block_ranges(&mut self, blocked: Vec<(u64, u64)>) {
        let mut b = RangeSet::default();
        for (s, l) in blocked {
            b.insert(s, l);
        }
        self.zones = Zones::new(&self.all_chunks(), &b, self.data_end());
        self.forget_full();
        self.pool_blocked = b;
        self.count_kinds();
    }

    /// Allocatable region end (exclusive).
    pub fn data_end(&self) -> u64 {
        self.committed.total_blocks - TAIL_BLOCKS
    }
}

/// Where each part of a split leaf starts (item indices; the first is 0).
/// The fewest parts that can hold the bytes (at least 2), cut at the item
/// boundaries nearest to equal shares, so no part is a near-empty
/// remainder; one more part is tried only when large items leave a part
/// over-full. (Before: parts were filled to half a block, so a leaf over by
/// one item split 27 + 27 + 1 for extent items, and the stray one-item leaf
/// stayed until a delete reached it.)
///
/// `last`: this is the last leaf of its tree, where new files and data written in order
/// go. Nothing is added to the left part then, so it gets five parts of six.
fn leaf_split_starts(sizes: &[usize], cap: usize, last: bool) -> Result<Vec<usize>> {
    let total: usize = sizes.iter().sum();
    if last {
        let target = total * 5 / 6;
        let (mut cum, mut i) = (0, 0);
        while i + 1 < sizes.len() && (cum + sizes[i]).abs_diff(target) <= cum.abs_diff(target) {
            cum += sizes[i];
            i += 1;
        }
        if i > 0 && cum <= cap && total - cum <= cap {
            return Ok(alloc::vec![0, i]);
        }
    }
    let mut k = total.div_ceil(cap).max(2);
    while k <= sizes.len() {
        let mut starts = alloc::vec![0usize];
        let mut cum = 0usize;
        let mut i = 0usize;
        for j in 1..k {
            let target = total * j / k;
            // Advance while the next boundary is no farther from the target.
            while i < sizes.len() && (cum + sizes[i]).abs_diff(target) <= cum.abs_diff(target) {
                cum += sizes[i];
                i += 1;
            }
            starts.push(i);
        }
        let ok = (0..k).all(|j| {
            let s = starts[j];
            let e = starts.get(j + 1).copied().unwrap_or(sizes.len());
            e > s && sizes[s..e].iter().sum::<usize>() <= cap
        });
        if ok {
            return Ok(starts);
        }
        k += 1;
    }
    // Fallback (any mix of items that each fit): fill each part to capacity.
    let mut starts = alloc::vec![0usize];
    let mut size = 0usize;
    for (i, &sz) in sizes.iter().enumerate() {
        if sz > cap {
            return Err(NxfsError::Invalid);
        }
        if size + sz > cap {
            starts.push(i);
            size = 0;
        }
        size += sz;
    }
    Ok(starts)
}

/// Split an over-full node into parts that each fit. Fences are set so that
/// part i covers [low_i, low_{i+1}).
#[inline(never)]
pub(crate) fn split_node(node: impl Into<HeldNode>) -> Result<Vec<HeldNode>> {
    let mut whole = node.into();
    let starts = match &whole.body {
        Body::Leaf(items) => {
            let sizes: Vec<usize> = items
                .iter()
                .map(|(_, v)| super::node::LEAF_ENTRY + v.len())
                .collect();
            leaf_split_starts(&sizes, whole.sort.room(), whole.high.is_none())?
        }
        Body::Internal(items) => alloc::vec![0, items.len().div_ceil(2)],
    };
    // From the last part to the first: the list keeps only what is left.
    let mut parts = Vec::with_capacity(starts.len());
    for &s in starts.iter().rev() {
        let body = match &mut whole.body {
            Body::Leaf(items) => Body::Leaf(items.drain(s..).collect()),
            Body::Internal(items) => Body::Internal(items.drain(s..).collect()),
        };
        parts.push(HeldNode::from(Node {
            sort: whole.sort,
            owner: whole.owner,
            level: whole.level,
            low: whole.low,
            high: whole.high,
            kept: whole.kept,
            body,
        }));
    }
    parts.reverse();
    // Assign fences.
    let mut low = whole.low;
    let n = parts.len();
    for i in 0..n {
        let high = match parts.get(i + 1).map(|p| &p.body) {
            None => whole.high,
            Some(Body::Leaf(v)) => Some(v.first().ok_or(NxfsError::Invalid)?.0),
            Some(Body::Internal(v)) => Some(v.first().ok_or(NxfsError::Invalid)?.0),
        };
        let p = &mut parts[i];
        (p.low, p.high) = (low, high);
        if let Body::Internal(v) = &mut p.body
            && let Some(first) = v.first_mut()
        {
            first.0 = low;
        }
        if !p.fits() {
            return Err(NxfsError::Invalid);
        }
        low = high.unwrap_or(Key::MAX);
    }
    Ok(parts)
}

pub fn next_key(k: Key) -> Option<Key> {
    if k.offset < u64::MAX {
        return Some(Key::new(k.objectid, k.ty, k.offset + 1));
    }
    if k.ty < u8::MAX {
        return Some(Key::new(k.objectid, k.ty + 1, 0));
    }
    if k.objectid < u64::MAX {
        return Some(Key::new(k.objectid + 1, 0, 0));
    }
    None
}

pub fn prev_key(k: Key) -> Option<Key> {
    if k.offset > 0 {
        return Some(Key::new(k.objectid, k.ty, k.offset - 1));
    }
    if k.ty > 0 {
        return Some(Key::new(k.objectid, k.ty - 1, u64::MAX));
    }
    if k.objectid > 0 {
        return Some(Key::new(k.objectid - 1, u8::MAX, u64::MAX));
    }
    None
}
