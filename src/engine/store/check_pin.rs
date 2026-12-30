// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Read-only pin of a committed generation (`G0`) for online checking.
//!
//! All pinned state lives strictly in RAM; nothing is written to disk.
//! - Blocks live in `G0` that later commits free are tracked in `held` via
//!   exact `new_since` / `held` induction in `commit_taken`, keeping them from
//!   being reallocated or discarded while the check runs.
//! - Group bitmap blocks modified after `G0` have their `G0` copy moved out of
//!   `Group::bits` into `saved_bitmaps` before the second modification can
//!   overwrite the second on-disk A/B copy.
//! - Uncached node reads bypass `NodeCache` insertion so the check does not
//!   evict live working-set nodes.

use super::drop::{Rest, cut_before, is_whole, keep_readable};
use super::groups::{BITS, Group, bitmap_blocks, change};
use super::node_io::child_index;
use super::*;
use crate::format::items::extent::GroupRef;
use crate::format::items::subvol::{Cursor, State, SubvolRef};
use crate::format::registry::{
    GROUP_DATA, GROUP_METADATA, GROUP_MIXED, GROUP_SYSTEM, POOL_FEATURE,
};

/// Maximum combined range count across `held` and `new_since` before the pin
/// is revoked with `CheckAbort::NoMem`.
pub(crate) const MAX_PIN_RANGES: usize = 65_536;

/// Maximum bytes of saved 4 KiB group bitmap blocks before the pin is revoked
/// with `CheckAbort::NoMem` (32 MiB = 8,192 bitmap blocks).
pub(crate) const MAX_PIN_BITMAP_BYTES: usize = 32 * 1024 * 1024;

/// Reason an active online-check pin was revoked before completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckAbort {
    /// Pinned blocks were needed to satisfy an allocation on a tight volume.
    NoSpace,
    /// Pin tracking exceeded memory bounds or hit an allocation failure.
    NoMem,
    /// A state change invalidated the pinned view (key lock, remount-ro, grow, etc.).
    StateChanged,
}

/// Pinned snapshot metadata for one active online check.
pub(super) struct CheckPin {
    pub(super) id: u64,
    pub(super) slot: CommitSlot,
    pub(super) old_ends: Vec<u64>,
    pub(super) zones: Zones,
    pub(super) pool_chunks: Vec<ChunkItem>,
    pub(super) later: bool,
    pub(super) unlocked_roots: BTreeSet<u64>,
    /// Blocks that belonged to `G0` and were freed by commits `> G0`.
    pub(super) held: RangeSet,
    /// Blocks allocated by commits `> G0` and still live.
    pub(super) new_since: RangeSet,
    /// `G0` copies of modified group bitmap blocks: `(group_start, idx) -> bits`.
    pub(super) saved_bitmaps: BTreeMap<(u64, usize), Box<[u8; BLOCK]>>,
    pub(super) saved_bitmap_bytes: usize,
}

impl CheckPin {
    fn is_pool(&self) -> bool {
        self.slot.incompat.has(POOL_FEATURE.bit)
    }

    fn data_end(&self) -> u64 {
        self.slot.total_blocks.saturating_sub(TAIL_BLOCKS)
    }

    fn alloc_end(&self) -> u64 {
        if self.is_pool() {
            self.pool_chunks
                .iter()
                .map(|c| c.logical.saturating_add(c.len))
                .max()
                .unwrap_or(FIRST_DATA_BLOCK)
        } else {
            self.data_end()
        }
    }

    fn space_of(&self, start: u64, len: u64) -> (u64, u64) {
        let from = start.max(FIRST_DATA_BLOCK);
        (
            from,
            start.saturating_add(len).min(self.data_end()).max(from),
        )
    }

    fn old_runs(&self, from: u64, to: u64) -> Vec<(u64, u64)> {
        let mut at = from;
        let mut out = Vec::new();
        for &n in &self.old_ends {
            if n < TAIL_BLOCKS {
                continue;
            }
            let s = (n - TAIL_BLOCKS).max(at);
            let e = n.min(to);
            at = at.max(e);
            if s < e {
                let _ = try_push(&mut out, (s, e));
            }
        }
        out
    }

    fn is_root_unlocked(&self, root: u64) -> bool {
        self.unlocked_roots.contains(&root)
    }

    fn is_tree_unlocked(&self, tree: u64) -> bool {
        let root = if is_tag_tree_id(tree) {
            tag_tree_owner(tree)
        } else {
            tree
        };
        self.is_root_unlocked(root)
    }

    fn sort_of(&self, tree: u64) -> TreeSort {
        if is_tag_tree_id(tree) {
            TreeSort::Tags
        } else if self.is_tree_unlocked(tree) {
            TreeSort::Encrypted
        } else {
            TreeSort::Plain
        }
    }

    /// Save the `G0` bitmap block `(group_start, idx)` if not already saved.
    /// Returns `false` if saving would exceed `MAX_PIN_BITMAP_BYTES`.
    #[inline(never)]
    pub(super) fn save_bitmap(
        &mut self,
        group_start: u64,
        idx: usize,
        bits: Box<[u8; BLOCK]>,
    ) -> bool {
        if self.saved_bitmaps.contains_key(&(group_start, idx)) {
            return true;
        }
        let next = self.saved_bitmap_bytes.saturating_add(BLOCK);
        if next > MAX_PIN_BITMAP_BYTES {
            return false;
        }
        self.saved_bitmaps.insert((group_start, idx), bits);
        self.saved_bitmap_bytes = next;
        true
    }
}

/// What a pinned walk reads before yielding.
pub(crate) enum PinnedNodeVisit {
    /// Loaded node (caller records stats and calls `children` if descending).
    Ok { node: HeldNode, first: bool },
    /// Damaged/unreadable node (already skipped if deleting).
    Bad { exp: Expect, error: NxfsError },
    /// Deleting tree: node was corrupted and silently skipped.
    Skip,
}

impl<D: BlockDevice> Store<D> {
    /// Pin the currently committed generation `G0` for an online metadata check.
    /// Only one online check pin may be active at a time.
    pub(crate) fn pin_check(&mut self) -> Result<u64> {
        if self.check_pin.is_some() {
            return Err(NxfsError::Invalid);
        }
        let mut old_ends = try_vec_with_capacity(self.old_ends.len())?;
        old_ends.extend_from_slice(&self.old_ends);
        let mut pool_chunks = try_vec_with_capacity(self.pool_chunks.len())?;
        pool_chunks.extend(self.pool_chunks.iter().cloned());
        let mut unlocked_roots = BTreeSet::new();
        if let Some(keys) = self.crypt_keys.as_ref() {
            for &id in keys.keys() {
                unlocked_roots.insert(id);
            }
        }
        let id = self.next_pin_id.wrapping_add(1).max(1);
        self.next_pin_id = id;
        let pin = try_box(CheckPin {
            id,
            slot: self.committed,
            old_ends,
            zones: self.zones.clone(),
            pool_chunks,
            later: self.later,
            unlocked_roots,
            held: RangeSet::default(),
            new_since: RangeSet::default(),
            saved_bitmaps: BTreeMap::new(),
            saved_bitmap_bytes: 0,
        })?;
        self.check_pin = Some(pin);
        self.last_pin_abort = None;
        Ok(id)
    }

    /// Release the online-check pin `id` if still active.
    pub(crate) fn unpin_check(&mut self, id: u64) {
        if self.check_pin.as_ref().is_some_and(|p| p.id == id) {
            if let Some(pin) = self.check_pin.take() {
                self.release_pin_held(pin.held, false);
            }
            self.forget_full();
        }
        if self.last_pin_abort.is_some_and(|(pid, _)| pid == id) {
            self.last_pin_abort = None;
        }
    }

    /// Forcibly revoke the active online-check pin (e.g. space pressure or
    /// incompatible state change).
    #[cold]
    #[inline(never)]
    pub(crate) fn revoke_check_pin(&mut self, why: CheckAbort) {
        let Some(pin) = self.check_pin.take() else {
            return;
        };
        self.last_pin_abort = Some((pin.id, why));
        let immediate = why == CheckAbort::NoSpace;
        self.release_pin_held(pin.held, immediate);
        self.forget_full();
    }

    /// Release blocks formerly held by a pin. Blocks still covered by
    /// `deferred_all` stay held until their ring hold ends; others go to
    /// `undiscarded` (unless `immediate` or `Discards::Never`, where they are
    /// immediately reusable via `not_full`).
    fn release_pin_held(&mut self, held: RangeSet, immediate: bool) {
        let queue_discard = !immediate && self.discards != Discards::Never;
        for (&a, &e) in &held.0 {
            let mut at = a;
            while at < e {
                let (gap_end, next) = match self.deferred_all.first_overlap(at, e) {
                    Some((ds, de)) if ds <= at => {
                        at = de;
                        continue;
                    }
                    Some((ds, de)) => (ds.min(e), de),
                    None => (e, e),
                };
                if at < gap_end {
                    let len = gap_end - at;
                    if queue_discard
                        && (self.discards != Discards::OnRequest
                            || self.undiscarded.len() < MAX_WAITING_DISCARDS)
                    {
                        self.undiscarded.insert(at, len);
                        self.deferred_all.insert(at, len);
                    } else {
                        self.not_full(at, len);
                    }
                }
                at = next;
            }
        }
    }

    /// Check whether pin `id` is still active; maps abort reasons to errors.
    pub(crate) fn check_pin_status(&self, id: u64) -> Result<()> {
        if self.check_pin.as_ref().is_some_and(|p| p.id == id) {
            return Ok(());
        }
        match self.last_pin_abort {
            Some((pid, CheckAbort::NoSpace)) if pid == id => Err(NxfsError::NoSpace),
            Some((pid, CheckAbort::NoMem)) if pid == id => Err(NxfsError::NoMem),
            _ => Err(NxfsError::Invalid),
        }
    }

    /// Whether an online-check pin is currently active.
    #[cfg(any(test, feature = "fuse"))]
    pub(crate) fn has_check_pin(&self) -> bool {
        self.check_pin.is_some()
    }

    /// Whether the active online-check pin currently holds any freed `G0` blocks.
    pub(super) fn has_check_pin_held(&self) -> bool {
        self.check_pin.as_ref().is_some_and(|p| !p.held.is_empty())
    }

    /// Blocks currently held by the active online-check pin (for tests/metrics).
    #[cfg(test)]
    pub(crate) fn check_pin_held_blocks(&self) -> u64 {
        self.check_pin.as_ref().map_or(0, |p| p.held.blocks())
    }

    /// Maintain exact `new_since` / `held` induction after a durable commit.
    #[inline(never)]
    pub(super) fn record_commit_for_pin(&mut self, allocated: &RangeSet, pinned: &RangeSet) {
        let over_limit = 'pin: {
            let Some(pin) = self.check_pin.as_deref_mut() else {
                break 'pin false;
            };
            for (&a, &e) in &allocated.0 {
                pin.new_since.insert(a, e - a);
            }
            for (&s, &e) in &pinned.0 {
                let mut at = s;
                let mut to_remove = Vec::new();
                let mut failed = false;
                while let Some((ns, ne)) = pin.new_since.first_overlap(at, e) {
                    let lo = ns.max(at);
                    let hi = ne.min(e);
                    if at < lo {
                        pin.held.insert(at, lo - at);
                    }
                    if try_push(&mut to_remove, (lo, hi - lo)).is_err() {
                        failed = true;
                        break;
                    }
                    at = hi;
                }
                if failed {
                    break 'pin true;
                }
                if at < e {
                    pin.held.insert(at, e - at);
                }
                for (rs, rl) in to_remove {
                    pin.new_since.remove(rs, rl);
                }
            }
            pin.held.len().saturating_add(pin.new_since.len()) > MAX_PIN_RANGES
        };
        if over_limit {
            self.revoke_check_pin(CheckAbort::NoMem);
        }
    }

    /// Helper for `release_oldest_deferred`: queue `[a, e)` into `undiscarded`
    /// except sub-ranges currently protected by `check_pin.held`.
    #[inline(never)]
    pub(super) fn release_deferred_range(&mut self, a: u64, e: u64) {
        let Some(pin) = self.check_pin.as_ref() else {
            self.undiscarded.insert(a, e - a);
            return;
        };
        if !pin.held.contains_any(a, e) {
            self.undiscarded.insert(a, e - a);
            return;
        }
        let mut at = a;
        let mut keep: Vec<(u64, u64)> = Vec::new();
        while let Some((hs, he)) = pin.held.first_overlap(at, e) {
            if at < hs {
                let _ = try_push(&mut keep, (at, hs));
            }
            at = he;
        }
        if at < e {
            let _ = try_push(&mut keep, (at, e));
        }
        for &(s, end) in &keep {
            self.undiscarded.insert(s, end - s);
        }
        self.deferred_all.remove(a, e - a);
        for (s, end) in keep {
            self.deferred_all.insert(s, end - s);
        }
        for (_, r) in &self.deferred {
            let mut s = a;
            while let Some((oa, oe)) = r.first_overlap(s, e) {
                let lo = oa.max(a);
                let hi = oe.min(e);
                self.deferred_all.insert(lo, hi - lo);
                s = hi;
            }
        }
    }

    /// Look up the active pin matching `pin_id`.
    fn active_pin(&self, pin_id: u64) -> Result<&CheckPin> {
        match self.check_pin.as_deref() {
            Some(p) if p.id == pin_id => Ok(p),
            _ => match self.last_pin_abort {
                Some((pid, CheckAbort::NoSpace)) if pid == pin_id => Err(NxfsError::NoSpace),
                Some((pid, CheckAbort::NoMem)) if pid == pin_id => Err(NxfsError::NoMem),
                _ => Err(NxfsError::Invalid),
            },
        }
    }

    pub(crate) fn pinned_slot(&self, pin_id: u64) -> Result<&CommitSlot> {
        Ok(&self.active_pin(pin_id)?.slot)
    }

    pub(crate) fn pinned_data_end(&self, pin_id: u64) -> Result<u64> {
        Ok(self.active_pin(pin_id)?.data_end())
    }

    pub(crate) fn pinned_alloc_end(&self, pin_id: u64) -> Result<u64> {
        Ok(self.active_pin(pin_id)?.alloc_end())
    }

    pub(crate) fn pinned_space_of(&self, pin_id: u64, start: u64, len: u64) -> Result<(u64, u64)> {
        Ok(self.active_pin(pin_id)?.space_of(start, len))
    }

    pub(crate) fn pinned_old_runs(
        &self,
        pin_id: u64,
        from: u64,
        to: u64,
    ) -> Result<Vec<(u64, u64)>> {
        Ok(self.active_pin(pin_id)?.old_runs(from, to))
    }

    pub(crate) fn pinned_expected_groups(&self, pin_id: u64) -> Result<Vec<(u64, u64)>> {
        let pin = self.active_pin(pin_id)?;
        if pin.is_pool() {
            Ok(pin.pool_chunks.iter().map(|c| (c.logical, c.len)).collect())
        } else {
            let total = pin.slot.total_blocks;
            let size = self.group_size();
            let least = (size / 4).min(1024);
            let end = total.saturating_sub(TAIL_BLOCKS);
            let mut out = Vec::new();
            for i in 0..total.div_ceil(size) {
                let s = i * size;
                let l = size.min(total - s);
                if (s + l).min(end).saturating_sub(s.max(FIRST_DATA_BLOCK)) >= least {
                    try_push(&mut out, (s, l))?;
                }
            }
            Ok(out)
        }
    }

    pub(crate) fn pinned_item_volume(&self, pin_id: u64) -> Result<crate::format::items::Volume> {
        let pin = self.active_pin(pin_id)?;
        Ok(crate::format::items::Volume {
            generation: pin.slot.generation,
            end_block: pin.data_end(),
            group_blocks: self.label.block_group_blocks,
            later: pin.later,
        })
    }

    pub(crate) fn pinned_zone_kind(&self, pin_id: u64, block: u64) -> Result<(usize, bool)> {
        let pin = self.active_pin(pin_id)?;
        Ok((pin.zones.kind_of(block), pin.zones.typed))
    }

    pub(crate) fn pinned_raidz_at(
        &self,
        pin_id: u64,
        block: u64,
    ) -> Result<Option<(u64, u64, u64)>> {
        Ok(self.active_pin(pin_id)?.zones.raidz_at(block))
    }

    pub(crate) fn pinned_is_root_unlocked(&self, pin_id: u64, root: u64) -> Result<bool> {
        Ok(self.active_pin(pin_id)?.is_root_unlocked(root))
    }

    pub(crate) fn pinned_is_pool(&self, pin_id: u64) -> Result<bool> {
        Ok(self.active_pin(pin_id)?.is_pool())
    }

    pub(crate) fn pinned_later(&self, pin_id: u64) -> Result<bool> {
        Ok(self.active_pin(pin_id)?.later)
    }

    /// Load a node of `G0`, bypassing `self.txn.dirty` and never inserting
    /// into `NodeCache`. Encrypted nodes remain wrapped in `HeldNode` so
    /// plaintext is zeroized on drop.
    #[inline(never)]
    pub(crate) fn load_pinned_node(&self, pin_id: u64, exp: &Expect) -> Result<HeldNode> {
        let pin = self.active_pin(pin_id)?;
        if exp.block < FIRST_DATA_BLOCK || exp.block >= pin.data_end() {
            return Err(NxfsError::Corrupted);
        }
        // Read-only cache peek: no LRU mutation and no cache insertion on miss.
        if let Some((origin, node)) = self.nc.with(|c| c.peek(exp.block))
            && origin.ptr == exp.ptr()
            && Self::fits(&node, exp)
            && (origin.as_root || !exp.root)
        {
            return NodeArc::try_unwrap_or_clone(node);
        }
        let mut buf = self.nc.with(|c| c.try_take_scratch())?;
        let read = self.decode_pinned_copies(pin, exp, &mut buf);
        self.nc.with(|c| c.put_scratch(buf));
        let (n, _) = read?;
        Ok(n.into())
    }

    fn decode_pinned_copies(
        &self,
        pin: &CheckPin,
        exp: &Expect,
        buf: &mut [u8; BLOCK],
    ) -> Result<(Node, bool)> {
        let uuid = &self.label.volume_uuid;
        let exp = &Expect {
            later: pin.later,
            ..*exp
        };
        self.first_good_copy(exp.block, buf, |b| {
            if exp.sort.is_plain() {
                return Node::decode(b, uuid, exp);
            }
            let keys = self.get_crypt_keys(exp.owner).ok_or(NxfsError::Locked)?;
            closed_node::open(&keys.node, b, uuid, exp)
        })
    }

    fn pinned_find_leaf<R>(
        &self,
        pin_id: u64,
        tree: u64,
        root: TreePtr,
        key: &Key,
        f: impl FnOnce(&Node) -> Result<R>,
    ) -> Result<R> {
        let mut exp = self.pinned_root_expect(pin_id, tree, root)?;
        let mut f = Some(f);
        for _ in 0..=MAX_TREE_DEPTH {
            let n = self.load_pinned_node(pin_id, &exp)?;
            if n.is_leaf() {
                let f = f.take().ok_or(NxfsError::Invalid)?;
                return f(&n);
            }
            exp = Self::child_expect(&n, child_index(&n, key))?;
        }
        Err(NxfsError::Corrupted)
    }

    pub(crate) fn pinned_root_expect(
        &self,
        pin_id: u64,
        tree: u64,
        root: TreePtr,
    ) -> Result<Expect> {
        let pin = self.active_pin(pin_id)?;
        let owner = self.tree_owner(tree)?;
        Ok(Self::root_expect(owner, root).of(pin.sort_of(tree)))
    }

    pub(crate) fn pinned_root_ptr(&self, pin_id: u64, tree: u64) -> Result<TreePtr> {
        let pin = self.active_pin(pin_id)?;
        if tree == ROOT_TREE {
            return Ok(pin.slot.root_tree);
        }
        if tree == EXTENT_TREE {
            return Ok(pin.slot.extent_tree);
        }
        if tree == GROUP_TREE {
            return Ok(pin.slot.group_tree);
        }
        if tree == DEVICE_TREE {
            if !pin.is_pool() {
                return Err(NxfsError::Corrupted);
            }
            return Ok(pin.slot.device_tree);
        }
        if is_tag_tree_id(tree) {
            let ptr = self.pinned_tag_tree_root(pin_id, tag_tree_owner(tree))?;
            return ptr.ok_or(NxfsError::NotFound);
        }
        if is_new_tree_id(tree) {
            let new = self.pinned_new_tree(pin_id, new_tree_owner(tree))?;
            return Ok(new.ok_or(NxfsError::Corrupted)?.root);
        }
        if tree >= FIRST_SUBVOL {
            let val = self
                .pinned_get(pin_id, ROOT_TREE, &Key::new(tree, T_SUBVOL, 0))?
                .ok_or(NxfsError::Corrupted)?;
            let (ptr, flags) = super::super::fs::SubvolItem::to_open(&val, tree, pin.later)?;
            let encrypted = flags & super::super::fs::SUBVOL_F_ENCRYPTED != 0;
            return match (encrypted, pin.is_root_unlocked(tree)) {
                (true, false) => Err(NxfsError::Locked),
                (false, true) => Err(NxfsError::Corrupted),
                _ => Ok(ptr),
            };
        }
        let val = self.pinned_get(pin_id, ROOT_TREE, &Key::new(tree, T_ROOT_ITEM, 0))?;
        let ptr = val.map(|v| TreePtr::decode_tagged(&v)).transpose()?;
        match ptr.filter(|p| !p.is_none()) {
            Some(p) => Ok(p),
            None if tree == CSUM_TREE => Err(NxfsError::NotFound),
            None => Err(NxfsError::Corrupted),
        }
    }

    pub(crate) fn pinned_has_csum_tree(&self, pin_id: u64) -> Result<bool> {
        match self.pinned_root_ptr(pin_id, CSUM_TREE) {
            Ok(_) => Ok(true),
            Err(NxfsError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn pinned_new_tree(
        &self,
        pin_id: u64,
        owner: u64,
    ) -> Result<Option<super::new_tree::NewTree>> {
        let vol = self.pinned_item_volume(pin_id)?;
        let Some(v) = self.pinned_get(pin_id, ROOT_TREE, &new_tree_key(owner))? else {
            return Ok(None);
        };
        let s = crate::format::items::root::SalvageRef::parse(&vol, &v)
            .map_err(|_| NxfsError::Corrupted)?;
        Ok(Some(super::new_tree::NewTree {
            root: s.new_tree().0,
            old: s.old_tree().0,
            copied: s.copied(),
        }))
    }

    pub(crate) fn pinned_tag_tree_root(&self, pin_id: u64, subvol: u64) -> Result<Option<TreePtr>> {
        let pin = self.active_pin(pin_id)?;
        if !pin.is_root_unlocked(subvol) {
            return Err(NxfsError::Locked);
        }
        let val = self
            .pinned_get(pin_id, subvol, &Key::new(0, T_CRYPT_META, 0))?
            .ok_or(NxfsError::Corrupted)?;
        let root = super::super::fs::CryptMetaItem::decode(&val)?.tags;
        Ok((!root.is_none()).then_some(root))
    }

    pub(crate) fn pinned_get(&self, pin_id: u64, tree: u64, key: &Key) -> Result<Option<Vec<u8>>> {
        let root = self.pinned_root_ptr(pin_id, tree)?;
        self.pinned_find_leaf(pin_id, tree, root, key, |n| {
            let Body::Leaf(v) = &n.body else {
                return Err(NxfsError::Corrupted);
            };
            match v.binary_search_by(|(k, _)| k.cmp(key)) {
                Ok(i) => Ok(Some(try_vec_from_slice(&v[i].1)?)),
                Err(_) => Ok(None),
            }
        })
    }

    pub(crate) fn pinned_range(
        &self,
        pin_id: u64,
        tree: u64,
        lo: Key,
        hi: Key,
        limit: usize,
    ) -> Result<Vec<(Key, Vec<u8>)>> {
        let root = self.pinned_root_ptr(pin_id, tree)?;
        let mut out = Vec::new();
        out.try_reserve(limit.min(256)).map_err(|_| no_mem())?;
        let mut k = lo;
        while out.len() < limit {
            let rem = limit - out.len();
            let (high, at_hi, chunk) = self.pinned_find_leaf(pin_id, tree, root, &k, |node| {
                let Body::Leaf(items) = &node.body else {
                    return Err(NxfsError::Corrupted);
                };
                let start = match items.binary_search_by(|(key, _)| key.cmp(&k)) {
                    Ok(at) | Err(at) => at,
                };
                let take = rem.min(items.len() - start);
                let end = items[start..]
                    .iter()
                    .take(take)
                    .take_while(|(key, _)| *key < hi)
                    .count();
                let at_hi = items.get(start + end).is_some_and(|(key, _)| *key >= hi);
                let mut copied = try_vec_with_capacity(end)?;
                for (ck, cv) in &items[start..start + end] {
                    copied.push((*ck, try_vec_from_slice(cv)?));
                }
                Ok((node.high, at_hi, copied))
            })?;
            for item in chunk {
                try_push(&mut out, item)?;
            }
            if out.len() == limit || at_hi || high.is_none_or(|next| next >= hi) {
                break;
            }
            let next = high.ok_or(NxfsError::Corrupted)?;
            if next <= k {
                return Err(NxfsError::Corrupted);
            }
            k = next;
        }
        Ok(out)
    }

    pub(super) fn pinned_rest_of(&self, pin_id: u64, tree: u64) -> Result<Rest> {
        if has_subvol_item(tree) {
            let key = Key::new(tree, T_SUBVOL, 0);
            if let Some(v) = self.pinned_get(pin_id, ROOT_TREE, &key)? {
                let sv = SubvolRef::parse(&v)?;
                let plain = sv.flags() & super::super::fs::SUBVOL_F_ENCRYPTED == 0;
                let (nothing, begin) = (sv.tree().0.is_none(), Cursor::BEGIN);
                let at = match sv.plain_state() {
                    Some(State::Living) => None,
                    Some(State::Deleted) => Some(sv.cursor()),
                    Some(State::Receiving) => Some(begin),
                    None => Some(sv.cursor()).filter(|at| nothing || *at != begin),
                };
                if let Some(at) = at.filter(|_| plain) {
                    let root = sv.tree().0;
                    if root.is_none() {
                        return Ok(Rest::Nothing);
                    }
                    let root = match self.pinned_root_ptr(pin_id, tree) {
                        Err(NxfsError::Corrupted) => root,
                        r => r?,
                    };
                    return Ok(Rest::From(
                        self.pinned_root_expect(pin_id, tree, root)?,
                        Some(at),
                    ));
                }
            }
        }
        let root = self.pinned_root_ptr(pin_id, tree)?;
        Ok(Rest::From(
            self.pinned_root_expect(pin_id, tree, root)?,
            None,
        ))
    }

    pub(crate) fn pinned_has_tree(&self, pin_id: u64, tree: u64) -> Result<bool> {
        Ok(!matches!(self.pinned_rest_of(pin_id, tree)?, Rest::Nothing))
    }

    pub(crate) fn pinned_is_going(&self, pin_id: u64, tree: u64) -> bool {
        matches!(
            self.pinned_rest_of(pin_id, tree),
            Ok(Rest::From(_, Some(_)))
        )
    }

    pub(crate) fn pinned_is_partly_gone(&self, pin_id: u64, tree: u64) -> bool {
        matches!(self.pinned_rest_of(pin_id, tree), Ok(Rest::From(_, Some(at))) if at != Cursor::BEGIN)
    }

    pub(crate) fn pinned_default_subvol(&self, pin_id: u64) -> Result<u64> {
        let pin = self.active_pin(pin_id)?;
        let later = pin.later;
        let id = match self.pinned_get(pin_id, ROOT_TREE, &Key::new(0, T_DEFAULT_SUBVOL, 0))? {
            Some(v) if v.len() >= 8 => get_u64(&v, 0),
            Some(_) => return Err(NxfsError::Corrupted),
            None => FIRST_SUBVOL,
        };
        if id < FIRST_SUBVOL {
            return Err(NxfsError::Corrupted);
        }
        let val = self
            .pinned_get(pin_id, ROOT_TREE, &Key::new(id, T_SUBVOL, 0))?
            .ok_or(NxfsError::Corrupted)?;
        let (_, flags) = super::super::fs::SubvolItem::validate(&val, id, later)?;
        if flags & (super::super::fs::SUBVOL_DELETING | super::super::fs::SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::Corrupted);
        }
        Ok(id)
    }

    /// Decode a group item strictly against `G0`'s `total_blocks`.
    pub(crate) fn pinned_decode_group(&self, pin_id: u64, key: &Key, v: &[u8]) -> Result<Group> {
        let pin = self.active_pin(pin_id)?;
        let g = GroupRef::parse_in(
            self.group_size(),
            pin.slot.total_blocks,
            crate::format::Key {
                objectid: key.objectid,
                ty: key.ty,
                offset: key.offset,
            },
            v,
        )
        .map_err(|_| NxfsError::Corrupted)?;
        if key.ty != T_GROUP {
            return Err(NxfsError::Corrupted);
        }
        Ok(Group::from_parts(
            key.objectid,
            key.offset,
            g.used(),
            g.kind(),
            g.bitmap_start(),
            g.valid(),
            g.written(),
            g.crcs(),
        ))
    }

    /// Read a group and its bitmap blocks as of `G0`, preferring
    /// `pin.saved_bitmaps` whenever a later commit modified a bitmap block.
    pub(crate) fn pinned_group_on_disk(&self, pin_id: u64, key: &Key, v: &[u8]) -> Result<Group> {
        let pin = self.active_pin(pin_id)?;
        let mut g = self.pinned_decode_group(pin_id, key, v)?;
        let size = self.group_size();
        let n = bitmap_blocks(size);
        let mut bits = try_vec_with_capacity(n as usize)?;
        for i in 0..n {
            let idx = i as usize;
            let b = if g.written_bit(i) == 0 {
                Some(self.pinned_unwritten_bits(pin, &g, idx)?)
            } else if let Some(saved) = pin.saved_bitmaps.get(&(g.start, idx)) {
                if crate::storage::crc32c(&saved[..]) == g.crc_at(idx) {
                    let mut copy = try_boxed_zero_block()?;
                    copy.copy_from_slice(&saved[..]);
                    Some(copy)
                } else {
                    None
                }
            } else {
                let block = g.place_at(i, n);
                self.read_pinned_bitmap(block, g.crc_at(idx))?
            };
            try_push(&mut bits, b)?;
        }
        g.set_bits(bits);
        let closed = self.pinned_must_be_closed(pin, &g);
        g.set_closed(closed);
        Ok(g)
    }

    fn read_pinned_bitmap(&self, block: u64, crc: u32) -> Result<Option<Box<[u8; BLOCK]>>> {
        let mut b = try_boxed_zero_block()?;
        let read = self.dev.read_block(block, &mut b);
        if but_no_mem_dev(read)?.is_some() && crate::storage::crc32c(&b[..]) == crc {
            return Ok(Some(b));
        }
        for i in 0..self.dev.copies(block) {
            let read = self.dev.read_copy(block, i, &mut b);
            if but_no_mem_dev(read)?.is_some() && crate::storage::crc32c(&b[..]) == crc {
                return Ok(Some(b));
            }
        }
        Ok(None)
    }

    fn pinned_unwritten_bits(
        &self,
        pin: &CheckPin,
        g: &Group,
        i: usize,
    ) -> Result<Box<[u8; BLOCK]>> {
        let mut b = try_boxed_zero_block()?;
        let from = g.start + i as u64 * BITS;
        let to = from + BITS;
        let (first, end) = pin.space_of(g.start, g.len);
        let (own, n) = g.bitmaps(self.group_size());
        let fixed = [(from, first), (end, to), (own, own + n)];
        for (s, e) in fixed.into_iter().chain(pin.old_runs(from, to)) {
            let (s, e) = (s.max(from), e.min(to));
            if s < e {
                change(&mut b, s - from, e - from, true);
            }
        }
        Ok(b)
    }

    fn pinned_must_be_closed(&self, pin: &CheckPin, g: &Group) -> bool {
        let (from, to) = pin.space_of(g.start, g.len);
        g.has_lost_bits()
            || g.count_range(from, to) != g.used
            || pin
                .old_runs(from, to)
                .into_iter()
                .any(|(s, e)| g.find_bit(s, e, false).is_some())
    }

    pub(crate) fn pinned_counted(&self, pin_id: u64, g: &Group) -> Result<u64> {
        let (from, to) = self.pinned_space_of(pin_id, g.start, g.len)?;
        Ok(g.count_range(from, to))
    }

    pub(crate) fn pinned_group_fault(
        &self,
        pin_id: u64,
        g: &Group,
    ) -> Result<Option<&'static str>> {
        let pin = self.active_pin(pin_id)?;
        let (from, to) = pin.space_of(g.start, g.len);
        let kind = |b| match pin.zones.kind_of(b) {
            KIND_META => GROUP_METADATA,
            KIND_DATA => GROUP_DATA,
            KIND_SYS => GROUP_SYSTEM,
            _ => GROUP_MIXED,
        };
        let (bitmap, n) = g.bitmaps(self.group_size());
        let place = if g.kind() == GROUP_DATA {
            kind(bitmap) == GROUP_METADATA
        } else {
            from <= bitmap && bitmap + n <= to
        };
        let last = g.start + n / 2 * BITS;
        Ok(if g.has_lost_bits() {
            Some("a block of the bitmap cannot be read")
        } else if g.kind() != kind(from) {
            Some("wrong kind")
        } else if !place {
            Some("the bitmaps lie in the wrong place")
        } else if g.find_bit(g.start, from, false).is_some()
            || g.find_bit(to, last, false).is_some()
        {
            Some("the bitmap shows blocks as free that do not exist")
        } else {
            None
        })
    }

    pub(crate) fn pinned_check_closed_root(
        &self,
        pin_id: u64,
        id: u64,
        ptr: &TreePtr,
    ) -> Result<()> {
        self.pinned_check_closed(
            pin_id,
            id,
            (ptr.block, ptr.level, ptr.generation),
            ptr.crc,
            Some(ptr),
        )
    }

    pub(crate) fn pinned_check_closed(
        &self,
        pin_id: u64,
        owner: u64,
        at: (u64, u8, u64),
        crc: u32,
        root: Option<&TreePtr>,
    ) -> Result<()> {
        let pin = self.active_pin(pin_id)?;
        if at.0 < FIRST_DATA_BLOCK || at.0 >= pin.data_end() {
            return Err(NxfsError::Corrupted);
        }
        let uuid = self.label.volume_uuid;
        let mut buf = self.nc.with(|c| c.try_take_scratch())?;
        let res = self.first_good_copy(at.0, &mut buf, |b| {
            if crate::format::node::HeadRef::over(b)?.crc() != crc {
                return Err(NxfsError::Corrupted);
            }
            closed_node::stands_here(b, &uuid, owner, at, root)
        });
        self.nc.with(|c| {
            c.put_scratch(buf);
            res.map(|_| ()).inspect_err(|&e| c.note_unread(at.0, e))
        })
    }

    /// Execute one node step of a pinned shared-tree walk (mirrors
    /// `walk_shared_resilient`).
    pub(crate) fn pinned_walk_load(
        &self,
        pin_id: u64,
        exp: &Expect,
        cursor: Option<Cursor>,
        deleted: bool,
        seen: &mut BlockBits,
    ) -> Result<PinnedNodeVisit> {
        let pin = self.active_pin(pin_id)?;
        let cursor = cursor.filter(|at| !is_whole(exp, at));
        let first = match cursor {
            Some(_) => !seen.has_block(exp.block),
            None => seen.insert_block(exp.block),
        };
        let mut n = match self.load_pinned_node(pin_id, exp) {
            Ok(n) => n,
            Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
            Err(NxfsError::Corrupted) if deleted => return Ok(PinnedNodeVisit::Skip),
            Err(error) => {
                return Ok(PinnedNodeVisit::Bad { exp: *exp, error });
            }
        };
        if let Some(at) = &cursor {
            cut_before(&mut n, at)?;
        }
        if deleted {
            keep_readable(&mut n, pin.later)?;
        }
        Ok(PinnedNodeVisit::Ok { node: n, first })
    }

    /// Build the `(Expect, Option<Cursor>)` entry for a tree root in a pinned
    /// walk, matching `Store::rest_of`.
    pub(crate) fn pinned_walk_root(
        &self,
        pin_id: u64,
        tree: u64,
    ) -> Result<Option<(Expect, Option<Cursor>)>> {
        match self.pinned_rest_of(pin_id, tree)? {
            Rest::Nothing => Ok(None),
            Rest::From(exp, cursor) => Ok(Some((exp, cursor))),
        }
    }

    /// Whether `exp`'s subtree is still partially cut by `cursor`.
    pub(crate) fn pinned_cursor_after(exp: &Expect, cursor: Option<Cursor>) -> Option<Cursor> {
        cursor.filter(|at| !is_whole(exp, at))
    }

    /// `child_expect` exposed for the resumable online walker.
    pub(crate) fn pinned_child_expect(parent: &Node, i: usize) -> Result<Expect> {
        Self::child_expect(parent, i)
    }
}
