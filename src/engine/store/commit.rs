// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::root::SalvageRef;
use crate::format::registry::{ENCRYPTION_FEATURE, LZ4_FEATURE};
use crate::format::slot::SlotRef;

impl<D: BlockDevice> Store<D> {
    #[inline(never)]
    fn apply_alloc(&mut self, ev: AllocEvent) -> Result<()> {
        self.run_end(ev.start, ev.len)?;
        let item = ExtentItem {
            refcount: 1,
            flags: ev.flags,
            generation: self.txn()?.tgen,
            backref: ev.backref,
            crc: 0, // (`write_nodes`)
        };
        let key = Key::new(ev.start, T_EXTENT, ev.len);
        self.insert(EXTENT_TREE, key, &item.encode())
    }

    /// Apply a reference-count change to the extent starting at `start`; at
    /// 0 the node is freed.
    fn apply_ref(&mut self, start: u64, d: i64) -> Result<()> {
        let (k, mut v) = self.extent_containing(start)?;
        if k.objectid != start {
            return Err(NxfsError::Corrupted);
        }
        let item = ExtentItem::decode(&k, &v)?;
        let rc = item
            .refcount
            .checked_add_signed(d)
            .ok_or(NxfsError::Corrupted)?;
        if rc == 0 {
            // The last mapping of data goes by `unmap_data`, which also takes the
            // checksums and tags.
            if !item.is_node() {
                return Err(NxfsError::Corrupted);
            }
            // (One change of the extent tree, as `settle_limit` counts it.)
            self.delete(EXTENT_TREE, &k)?;
            self.give_back(start, k.offset)
        } else {
            set_references(&mut v, rc)?;
            self.insert(EXTENT_TREE, k, &v)
        }
    }

    /// Take the blocks of `frees`, (start, length) in order, out of the extent items
    /// that hold them. All that is freed of one item goes in one step.
    #[inline(never)]
    fn apply_frees(&mut self, mut frees: &[(u64, u64)]) -> Result<()> {
        /// So many at most in one step: the leaf gets too full only by that.
        const MOST: usize = 32;
        while let Some(&(first, _)) = frees.first() {
            let (ek, ev) = self.extent_containing(first)?;
            let ext_end = self.run_end(ek.objectid, ek.offset)?;
            let key = |from: u64, to: u64| Key::new(from, T_EXTENT, to - from);
            // What stays keeps its item as it is, also the offset: that says where
            // the first creator had the beginning (FORMAT 7.2).
            let mut stays = Vec::new();
            let (mut at, mut n) = (ek.objectid, 0);
            for &(start, len) in frees.iter().take(MOST) {
                let end = self.run_end(start, len)?;
                if start >= ext_end && n > 0 {
                    break;
                }
                if start < at || end > ext_end {
                    return Err(NxfsError::Corrupted);
                }
                if at < start {
                    stays.push((key(at, start), &ev[..]));
                }
                (at, n) = (end, n + 1);
            }
            if at < ext_end {
                stays.push((key(at, ext_end), &ev[..]));
            }
            self.replace(EXTENT_TREE, &ek, &stays)?;
            frees = &frees[n..];
        }
        Ok(())
    }

    /// The extent item whose range contains `block`, or the last one before it.
    pub fn extent_containing(&mut self, block: u64) -> Result<(Key, Vec<u8>)> {
        let k = Key::new(block, T_EXTENT, u64::MAX);
        let root = self.own_root(EXTENT_TREE)?;
        let hit = self.seek_le_in(EXTENT_TREE, root, &k)?;
        let (fk, fv) = hit.ok_or(NxfsError::Corrupted)?;
        if fk.ty != T_EXTENT {
            return Err(NxfsError::Corrupted);
        }
        Ok((fk, fv))
    }

    /// Fold allocation/free events and root pointers into the trees until
    /// nothing changes (each node is copied at most once per transaction,
    /// so this terminates). From then on no tree changes any more: what is
    /// still missing in the pointers, the commit adds when it writes the nodes.
    #[inline(never)]
    pub(super) fn settle(&mut self) -> Result<()> {
        // Groups whose items lie in changed nodes already.
        let mut touched = BTreeSet::new();
        for _round in 0..10_000 {
            let allocs = core::mem::take(&mut self.txn()?.pending_alloc);
            self.txn()?.pending_alloc_index = PendingAllocIndex::default();
            let mut frees = core::mem::take(&mut self.txn()?.pending_free);
            sort::sort(&mut frees);
            let mut changed = !allocs.is_empty() || !frees.is_empty();
            #[cfg(test)]
            self.test_check_full("settle");
            for ev in allocs {
                self.apply_alloc(ev)?;
            }
            // Frees (splits) first: every delta is keyed by the start of a
            // live piece, which is then the start of an extent item (applied before the split, a delta counted for both
            // pieces).
            self.apply_frees(&frees)?;
            let refs = core::mem::take(&mut self.txn()?.ref_delta);
            changed |= !refs.is_empty();
            for (start, d) in refs {
                if d != 0 {
                    self.apply_ref(start, d)?;
                }
            }
            // Record changed roots: those of tag trees in their subvolume, the
            // others in the root tree. Four trees are found from the slot.
            let roots: Vec<(u64, TreePtr)> = {
                let t = self.txn.as_ref().ok_or(NxfsError::Invalid)?;
                t.roots
                    .iter()
                    .filter(|&(tree, p)| {
                        !SLOT_TREES.contains(tree) && t.loaded_roots.get(tree) != Some(p)
                    })
                    .map(|(tree, p)| (*tree, *p))
                    .collect()
            };
            for (tree, p) in roots {
                self.record_root(tree, p)?;
                let t = self.txn()?;
                t.loaded_roots.insert(&mut t.undo, tree, p);
                changed = true;
            }
            // Last: a new node of the volume's own trees changes only bits.
            let groups = self.changed_groups()?;
            changed |= self.touch_groups(&groups, &mut touched)?;
            if !changed {
                return self.fold_groups(&touched);
            }
        }
        // An engine invariant failed (each node is copied at most once per
        // transaction, so this cannot happen on any input): not on-disk
        // damage, so not `Corrupted`.
        Err(NxfsError::Invalid)
    }

    /// Put the pointer to the root of `tree` into the item that has it.
    fn record_root(&mut self, tree: u64, p: TreePtr) -> Result<()> {
        let (tree, key, at, len) = if is_tag_tree_id(tree) {
            let key = Key::new(0, T_CRYPT_META, 0);
            let len = super::super::fs::CRYPT_META_LEN;
            (tag_tree_owner(tree), key, CRYPT_META_TAGS, len)
        } else if is_new_tree_id(tree) {
            let key = new_tree_key(new_tree_owner(tree));
            (ROOT_TREE, key, 0, SalvageRef::LEN)
        } else if tree >= FIRST_SUBVOL {
            let len = SubvolRef::LEN;
            (ROOT_TREE, Key::new(tree, T_SUBVOL, 0), 0, len)
        } else {
            let len = super::super::fs::ROOT_ITEM_LEN;
            (ROOT_TREE, Key::new(tree, T_ROOT_ITEM, 0), 0, len)
        };
        let mut val = self.get(tree, &key)?.unwrap_or_default();
        if val.len() < len {
            if key.ty != T_ROOT_ITEM {
                return Err(NxfsError::Corrupted);
            }
            val.resize(len, 0);
        }
        p.encode_tagged(&mut val[at..]);
        self.insert(tree, key, &val)
    }

    /// Commit the running transaction (FORMAT 8).
    pub fn commit(&mut self, time: (u64, u32)) -> Result<()> {
        self.use_leaving(false);
        self.refresh_blocked();
        // (Of a batch, only the deletions may have counted on that.)
        if self.room(MODE_META) < self.settle_limit() {
            self.use_leaving(true);
        }
        let r = self.commit_running(time);
        self.use_leaving(false);
        self.refresh_blocked();
        // However it ended, no node is being changed any more.
        self.nc.get_mut().free_room();
        // What a commit freed is held back; a failed one gives back what it
        // allocated.
        if r.is_err() {
            self.forget_full();
        } else {
            self.keep_device_tree_room(time);
            self.refresh_blocked();
        }
        #[cfg(test)]
        self.test_kinds_agree();
        r
    }

    pub(super) fn commit_running(&mut self, time: (u64, u32)) -> Result<()> {
        debug_assert!(
            self.txn.as_ref().is_none_or(|txn| txn.undo.is_none()),
            "commit with active savepoint journal"
        );
        // A transaction with a failed mutating call, or an invalid commit
        // time, never commits.
        let poisoned = self.txn()?.poisoned;
        if poisoned || self.needs_remount || time.1 >= 1_000_000_000 {
            self.abort();
            return Err(NxfsError::Invalid);
        }
        #[cfg(test)]
        let (limit, before) = {
            let t = self.txn.as_ref().ok_or(NxfsError::Invalid)?;
            (self.settle_limit(), t.allocated.blocks())
        };
        // Pending space events and the roots of all trees.
        if let Err(e) = self.settle() {
            self.abort();
            return Err(e);
        }
        #[cfg(test)]
        {
            let wrote = self.txn()?.allocated.blocks() - before;
            assert!(wrote <= limit, "settle wrote {wrote} blocks, limit {limit}");
        }
        if let Err(e) = self.enough_memory() {
            self.abort();
            return Err(e);
        }
        let t = self.txn.take().ok_or(NxfsError::Invalid)?;
        let old = &self.committed;
        if t.dirty.is_empty()
            && self.growth.is_none()
            && t.used == old.total_used_blocks
            && t.counts == old.counts
            && t.next_subvol == old.next_subvol_id
        {
            // Nothing changed (reads only): no new generation. (A repair can
            // change only the numbers in the slot, and a volume that grows by a few
            // blocks only its size.) But a member can have left.
            self.restore_held();
            return self.settle_members();
        }
        // From here the transaction is gone: whatever fails, its buffered
        // RAID-Z rows are dropped as `abort` drops them, so a later flush
        // never writes them.
        let (tgen, made) = (t.tgen, t.new_chunks.clone());
        let r = self.commit_taken(t, time);
        if r.is_err() {
            self.dev.txn_discard();
            // Already dropped if the slot was written.
            self.restore_held();
        }
        // Chunks it made are committed once its slot is (even if a later
        // step failed); otherwise they are unmapped.
        if self.committed.generation >= tgen {
            self.pool_chunks.extend(made);
        } else {
            self.drop_new_chunks(&made, &[]);
        }
        r
    }

    /// The generation of the next slot.
    pub(super) fn generation_after(&self, generation: u64) -> Result<u64> {
        let next = generation.checked_add(1).ok_or(NxfsError::Corrupted)?;
        if next > MAX_GENERATION {
            return Err(NxfsError::GenerationLimit);
        }
        Ok(next)
    }

    /// Write every changed node, from the leaves up: the pointer to a node has
    /// its CRC and its tag, so the node must be complete first (FORMAT 4, 8).
    ///
    /// The tag trees come first, because their pointers are in the trees of the
    /// subvolumes; then those, because the extent tree has their CRCs; and the
    /// root tree last, because its items point to other roots. Not down from the
    /// roots: a snapshot taken in the same transaction gives a new node two
    /// parents.
    #[inline(never)]
    fn write_nodes(&mut self, t: &mut Txn) -> Result<()> {
        // The complete pointer to every root node of a changed tree.
        let mut tops = BTreeMap::new();
        let mut closed = Vec::new();
        if self.has_crypt_keys() {
            self.close_nodes(t, Part::TagTrees, &mut tops, &mut closed)?;
            complete_items(t, &tops, |n, k| {
                let tags = n.sort == TreeSort::Encrypted && *k == Key::new(0, T_CRYPT_META, 0);
                tags.then_some(CRYPT_META_TAGS)
            })?;
        }
        self.close_nodes(t, Part::Subvolumes, &mut tops, &mut closed)?;
        put_node_crcs(t, closed)?;
        self.close_nodes(t, Part::Others, &mut tops, &mut Vec::new())?;
        complete_items(t, &tops, |n, k| {
            let root = is_subvol_key(k) || k.ty == T_ROOT_ITEM || *k == new_tree_key(k.objectid);
            (n.owner == ROOT_TREE && root).then_some(0)
        })?;
        self.close_nodes(t, Part::RootTree, &mut tops, &mut Vec::new())?;
        let tgen = t.tgen;
        for tree in SLOT_TREES {
            if let Some(mut p) = t.roots.get(&tree).copied() {
                complete(&mut p, tgen, &tops)?;
                t.roots.insert(&mut t.undo, tree, p);
            }
        }
        Ok(())
    }

    /// `write_nodes` for the nodes of `part`: their blocks and CRCs go to `all`.
    fn close_nodes(
        &mut self,
        t: &mut Txn,
        part: Part,
        tops: &mut BTreeMap<u64, TreePtr>,
        all: &mut Vec<(u64, u32)>,
    ) -> Result<()> {
        let uuid = self.label.volume_uuid;
        let tgen = t.tgen;
        // How many there are on each level.
        let mut nodes = [0usize; MAX_TREE_DEPTH as usize];
        let mut number = 0;
        for (_, dn) in &t.dirty {
            if Part::of(&dn.node) == part {
                let level = nodes.get_mut(usize::from(dn.node.level));
                *level.ok_or(NxfsError::Invalid)? += 1;
                number += 1;
            }
        }
        all.try_reserve(number).map_err(|_| no_mem())?;
        // The complete pointers to the nodes one level below, by block.
        let mut below: Vec<TreePtr> = Vec::new();
        for (level, n) in (0u8..).zip(nodes) {
            let mut closed = try_vec_with_capacity(n)?;
            if n == 0 {
                below = closed;
                continue;
            }
            for (b, dn) in t.dirty.closing() {
                if dn.node.level != level || Part::of(&dn.node) != part {
                    continue;
                }
                // Phase-1 invariant, enforced in release builds too: a node is
                // only ever written to a block allocated in this transaction.
                if !t.allocated.contains_any(b, b.saturating_add(1)) {
                    return Err(NxfsError::Corrupted);
                }
                if let Body::Internal(children) = &mut dn.node.body {
                    for (_, p) in children.iter_mut().filter(|(_, p)| p.generation == tgen) {
                        let i = below
                            .binary_search_by_key(&p.block, |c| c.block)
                            .map_err(|_| NxfsError::Corrupted)?;
                        *p = below[i];
                    }
                }
                let sort = dn.node.sort;
                let keys = self.crypt_keys.as_ref();
                let key = match (sort, keys.and_then(|m| m.get(&dn.node.owner))) {
                    (TreeSort::Plain, None) => None,
                    (TreeSort::Encrypted | TreeSort::Tags, Some(keys)) => Some(&keys.node),
                    (TreeSort::Encrypted | TreeSort::Tags, None) => return Err(NxfsError::Locked),
                    // Never a node of an encrypted tree as a plain one.
                    (TreeSort::Plain, Some(_)) => return Err(NxfsError::Invalid),
                };
                let block = self.nc.get_mut().scratch();
                dn.node.lay_out(block, &uuid, b, tgen)?;
                (dn.crc, dn.tag) = match key {
                    None => (crate::format::node::seal_node(block), [0; TAG_LEN]),
                    Some(key) => closed_node::close(key, block)?,
                };
                // A refused node write only discards this transaction: nothing
                // durable references the block, and the session stays usable
                // (a quota-limited overlay may refuse writes the
                // allocator cannot foresee).
                self.dev.write_block(b, &*block).map_err(device_error)?;
                let ptr = TreePtr {
                    crc: dn.crc,
                    tag: dn.tag,
                    fill: dn.node.fill(),
                    ..TreePtr::open(b, tgen, level, sort.kind())
                };
                closed.push(ptr);
                all.push((b, dn.crc));
                if dn.node.low == Key::MIN && dn.node.high.is_none() {
                    tops.insert(b, ptr);
                }
            }
            below = closed;
        }
        Ok(())
    }

    /// The commit after `settle`: the reserve check, node writes, flush,
    /// slot, then the discards and cache of a durable commit.
    #[inline(never)]
    pub(super) fn commit_taken(&mut self, mut t: Box<Txn>, time: (u64, u32)) -> Result<()> {
        self.commit_taken_inner(&mut t, time)?;
        let tgen = t.tgen;
        let root = *t.roots.get(&ROOT_TREE).unwrap_or(&self.committed.root_tree);
        // The commit is durable (slot written and flushed). The blocks it
        // freed may still be referenced by the older slots in the ring, so
        // they are held back from reuse and discard until `COMPLETE_COMMITS - 1`
        // newer commits are durable; then the device is told,
        // one call per coalesced range, so a RAM overlay can drop them.
        for (&a, &e) in &t.pinned.0 {
            self.deferred_all.insert(a, e - a);
            // Freed nodes leave the cache, so a small cap holds live nodes
            // only (a reallocated block is re-cached from
            // its new contents at the commit that writes it).
            self.nc.get_mut().remove_range(a, e);
        }
        self.max_level = t
            .roots
            .values()
            .map(|p| p.level)
            .fold(self.max_level.max(root.level), u8::max);
        self.meta_cursor = t.meta_cursor;
        self.data_cursor = t.data_cursor;
        // Nodes just written are clean now.
        self.nc.get_mut().free_room();
        self.record_commit_for_pin(&t.allocated, &t.pinned);
        let Txn { dirty, pinned, .. } = *t;
        for (b, dn) in dirty {
            let n = &dn.node;
            let origin = Origin {
                ptr: TreePtr {
                    crc: dn.crc,
                    tag: dn.tag,
                    ..TreePtr::open(b, tgen, n.level, n.sort.kind())
                },
                as_root: n.low == Key::MIN && n.high.is_none(),
            };
            match NodeArc::try_new_optional(dn.node) {
                Some(arc) => self.nc.get_mut().put(origin, arc),
                // No memory to cache the new copy: drop any stale one so
                // a later load reads the block as just written.
                None => self.nc.get_mut().remove(b),
            }
        }
        if !pinned.is_empty() {
            self.deferred.push_back((tgen, pinned.into_inner()));
        }
        self.release_deferred_upto(self.committed.generation);
        Ok(())
    }

    fn commit_taken_inner(&mut self, t: &mut Txn, time: (u64, u32)) -> Result<()> {
        self.locality_full = [false; 2];
        let tgen = t.tgen;
        self.write_bitmaps(&t.folded)?;
        self.write_nodes(t)?;
        // A failed flush leaves the device cache in an unknown state, and
        // Linux reports a writeback error only once: refuse further writes
        // until remount, as `write_slot` does.
        // (`Io` also if only memory was short: `NoMem` says that the same can be
        // tried again.)
        if self.dev.flush().noted().is_err() {
            self.needs_remount = true;
            return Err(NxfsError::Io);
        }
        let root = *t.roots.get(&ROOT_TREE).unwrap_or(&self.committed.root_tree);
        let slot_root = |tree, old: TreePtr| t.roots.get(&tree).copied().unwrap_or(old);
        // (Never too small. What a deleted tree had may stay.)
        let mut counts = t.counts;
        for (&tree, p) in t.roots.iter().filter(|(tree, _)| !is_volume_tree(**tree)) {
            let h = &mut counts.heights[usize::from(is_tag_tree_id(tree))];
            *h = (*h).max(p.level + 1);
        }
        let mut slot = self.next_slot()?;
        slot.generation = tgen;
        slot.root_tree = root;
        slot.extent_tree = slot_root(EXTENT_TREE, slot.extent_tree);
        slot.group_tree = slot_root(GROUP_TREE, slot.group_tree);
        slot.device_tree = slot_root(DEVICE_TREE, slot.device_tree);
        slot.total_used_blocks = t.used;
        slot.next_subvol_id = t.next_subvol;
        (slot.commit_time_sec, slot.commit_time_nsec) = time;
        // (A new volume is clean: FORMAT 3.1.)
        if tgen == 1 {
            slot.flags |= SLOT_CLEAN;
        }
        if t.work {
            slot.flags |= SLOT_WORK;
        }
        // The bit of a feature comes with the first thing that needs it.
        for (f, n) in [
            (LZ4_FEATURE, counts.lz4),
            (ENCRYPTION_FEATURE, counts.encrypted),
        ] {
            if n > 0 {
                slot.incompat.insert(f.bit);
            }
        }
        slot.counts = counts;
        let records = self.growth.take();
        self.write_slot(slot, records.as_ref(), Trees::New)
            .map_err(|e| self.unknown_is_io(e))?;
        self.kind_used = t.kind_used;
        self.groups_committed(core::mem::take(&mut t.folded));
        self.held_before_rebuild = None;
        Ok(())
    }

    /// Discard up to `*budget` ranges from the front of `undiscarded`,
    /// removing each range from `undiscarded` and `deferred_all` only after
    /// the device discard call returns. Advisory discard: an error never
    /// fails anything.
    fn discard_some(&mut self, budget: &mut usize) {
        self.let_go(budget, self.discards == Discards::InCommit);
    }

    /// The same; `tell`: whether the device is told.
    fn let_go(&mut self, budget: &mut usize, tell: bool) {
        while *budget > 0 {
            let Some((&a, &e)) = self.undiscarded.0.first_key_value() else {
                break;
            };
            if tell {
                self.discard_unused(a, e);
            }
            self.usable_again(a, e);
            *budget -= 1;
        }
    }

    /// `[a, e)` of `undiscarded` waits no longer.
    fn usable_again(&mut self, a: u64, e: u64) {
        self.undiscarded.remove(a, e - a);
        self.deferred_all.remove(a, e - a);
        self.not_full(a, e - a);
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

    /// Discard the parts of `[a, e)` that no extent covers. A mount queues
    /// blocks that the bitmaps show as free, and in a damaged volume these can
    /// be in use: a hint to the device must never be what destroys them. Where
    /// the extent tree or a bitmap cannot be read, nothing is discarded.
    pub(crate) fn discard_unused(&mut self, a: u64, e: u64) {
        let mut free = RangeSet::default();
        if self.free_parts(a, e, &mut free).is_ok() {
            for (s, l) in free.iter() {
                let _ = self.discard_uncovered(s, s + l);
            }
        }
    }

    /// Discard the parts of `[a, e)` that no extent covers, up to the first error.
    /// Returns the number of blocks.
    #[inline(never)]
    pub(super) fn discard_uncovered(&mut self, a: u64, e: u64) -> Result<u64> {
        let root = self.own_root(EXTENT_TREE)?;
        let mut blocks = 0;
        let mut tell = |dev: &mut D, s: u64, n: u64| {
            blocks += n;
            dev.discard(s, n).map_err(|_| NxfsError::Io)
        };
        let mut s = a;
        // An extent that starts before `a` may reach into the range.
        let mut k = Key::new(a, T_EXTENT, 0);
        loop {
            match prev_key(k).map(|p| self.seek_le_in(EXTENT_TREE, root, &p)) {
                Some(Ok(Some((fk, _)))) if fk.ty == T_EXTENT => {
                    s = s.max(fk.objectid.saturating_add(fk.offset));
                    break;
                }
                Some(Ok(Some((fk, _)))) => k = fk,
                Some(Err(e)) => return Err(e),
                Some(Ok(None)) | None => break,
            }
        }
        let mut k = Key::new(a, T_EXTENT, 0);
        while s < e {
            let Some((next, _)) = self.first_in_root(EXTENT_TREE, root, &k, &Key::new(e, 0, 0))?
            else {
                break;
            };
            if next.ty == T_EXTENT {
                if s < next.objectid {
                    tell(&mut self.dev, s, next.objectid - s)?;
                }
                s = s.max(next.objectid.saturating_add(next.offset));
            }
            match next_key(next) {
                Some(n) => k = n,
                None => break,
            }
        }
        if s < e {
            tell(&mut self.dev, s, e - s)?;
        }
        Ok(blocks)
    }

    /// Repair: these blocks are in use, so they are not waiting to be reused
    /// or discarded, whatever the bitmaps said at mount.
    /// Kept until the transaction ends: it may still abort, and then the
    /// bitmaps are as wrong as before.
    pub(super) fn unhold(&mut self, used: &RangeSet) {
        self.held_before_rebuild = Some((
            self.deferred.clone(),
            self.undiscarded.clone(),
            self.deferred_all.clone(),
            self.groups.clone(),
        ));
        for (&a, &e) in &used.0 {
            for (_, set) in &mut self.deferred {
                set.remove(a, e - a);
            }
            self.undiscarded.remove(a, e - a);
            self.deferred_all.remove(a, e - a);
        }
        self.forget_full();
    }

    /// Undo `unhold`: the rebuild was not committed.
    pub(super) fn restore_held(&mut self) {
        if let Some(held) = self.held_before_rebuild.take() {
            (
                self.deferred,
                self.undiscarded,
                self.deferred_all,
                self.groups,
            ) = held;
            self.forget_full();
            self.count_kinds();
        }
    }

    /// Space is short, in the middle of a change: what waits for a discard can be used
    /// again, and with `oldest`, what the oldest of the held-back commits has freed.
    /// The device is not told: it soon gets new data there, and the walk that looks for
    /// what is really free would need 2 KiB more of a stack that is nearly used up.
    pub(crate) fn use_held_back(&mut self, oldest: bool) {
        for pop in [false, true] {
            if pop && oldest {
                self.pop_oldest_deferred();
            }
            while let Some((&a, &e)) = self.undiscarded.0.first_key_value() {
                self.usable_again(a, e);
            }
        }
    }

    /// There is no free run of `min` blocks for `mode`: use some that only wait for a
    /// discard, again without telling the device. Returns whether there were any.
    #[inline(never)]
    pub(super) fn use_waiting_runs(&mut self, mode: usize, min: u64) -> bool {
        // Not all, and enough that this is not done for each extent.
        const RUNS: usize = 64;
        let mut runs = Vec::new();
        if runs.try_reserve_exact(RUNS).is_err() {
            return false;
        }
        // A range can go on in a chunk of another kind: the first part that is of use.
        let other = &self.zones.excl[mode];
        let part = |(&a, &e): (&u64, &u64)| {
            let mut s = a;
            while e.saturating_sub(s) >= min {
                match other.first_overlap(s, e) {
                    None => return Some((s, e)),
                    Some((x, _)) if x.saturating_sub(s) >= min => return Some((s, x)),
                    Some((_, y)) => s = y,
                }
            }
            None
        };
        runs.extend(self.undiscarded.0.iter().filter_map(part).take(RUNS));
        let mut blocks = 0;
        for &(a, e) in &runs {
            // (Not in a pool: see `discard_pending`.)
            let e = match self.is_pool() {
                true => e,
                false => e.min(a.saturating_add(DISCARD_STEP.max(min))),
            };
            self.usable_again(a, e);
            blocks += e - a;
            if blocks >= DISCARD_STEP {
                break;
            }
        }
        blocks > 0
    }

    /// Release what commit `newest - 3` or one before it freed, now that `newest`
    /// is done (FORMAT 8, "Reuse"): the newest 4 commits stay complete.
    /// Also drains any remaining `undiscarded` backlog up to the shared
    /// per-commit `DISCARD_RANGES_PER_COMMIT` cap.
    ///
    /// With `Discards::OnRequest` they wait, however many blocks they are: who finds no
    /// other space takes them (`use_held_back`). Only their list has a limit.
    pub(super) fn release_deferred_upto(&mut self, newest: u64) {
        // More when commits free more than that all the time: the backlog
        // would grow until it holds all free space.
        let mut budget = match self.discards {
            Discards::InCommit => DISCARD_RANGES_PER_COMMIT.max(self.undiscarded.0.len() / 4),
            Discards::OnRequest => 0,
            Discards::Never => usize::MAX,
        };
        let keep_after = newest.saturating_sub(COMPLETE_COMMITS - 1);
        while self.deferred.front().is_some_and(|(g, _)| *g <= keep_after) {
            self.release_oldest_deferred(&mut budget);
        }
        self.discard_some(&mut budget);
        if self.discards == Discards::OnRequest {
            let mut over = self.undiscarded.len().saturating_sub(MAX_WAITING_DISCARDS);
            self.let_go(&mut over, false);
        }
    }

    /// Tell the device about up to `ranges` free ranges that wait for it, or parts of long
    /// ones. Returns how many still do.
    pub(crate) fn discard_pending(&mut self, ranges: usize) -> usize {
        if self.is_read_only() || self.needs_remount() {
            return 0;
        }
        let mut blocks = 0;
        for _ in 0..ranges {
            let Some((&a, &e)) = self.undiscarded.0.first_key_value() else {
                break;
            };
            // (Not in a pool: a cut in a row of a raidz chunk would leave that row out.)
            let e = match self.is_pool() {
                true => e,
                false => e.min(a.saturating_add(DISCARD_STEP - blocks)),
            };
            if self.discards != Discards::Never {
                self.discard_unused(a, e);
            }
            self.usable_again(a, e);
            blocks += e - a;
            if blocks >= DISCARD_STEP {
                break;
            }
        }
        self.undiscarded.len()
    }

    /// Move the oldest deferred frees out of the ring hold and discard up to
    /// `*budget` ranges. Excess ranges stay in `undiscarded` and
    /// `deferred_all` (unallocatable until discarded).
    fn release_oldest_deferred(&mut self, budget: &mut usize) {
        self.discard_some(budget);
        self.pop_oldest_deferred();
        self.discard_some(budget);
    }

    fn pop_oldest_deferred(&mut self) {
        let Some((_, set)) = self.deferred.pop_front() else {
            return;
        };
        for (&a, &e) in &set.0 {
            self.release_deferred_range(a, e);
        }
    }

    /// Drop the deferred record without discarding: the end of a session,
    /// after which the in-memory record is gone anyway. The blocks were
    /// already free in the bitmaps.
    pub(super) fn forget_deferred(&mut self) {
        self.revoke_check_pin(check_pin::CheckAbort::StateChanged);
        self.deferred.clear();
        self.undiscarded = RangeSet::default();
        self.deferred_all = RangeSet::default();
        self.forget_full();
    }

    /// Blocks freed by recent commits and held back from reuse so that the
    /// older slots in the ring stay mountable (or awaiting discard).
    pub fn deferred_blocks(&self) -> u64 {
        self.deferred_all.blocks()
    }

    #[cfg(test)]
    pub(crate) fn test_held_ranges(&self) -> &RangeSet {
        &self.deferred_all
    }

    #[cfg(test)]
    pub(crate) fn undiscarded_blocks(&self) -> u64 {
        self.undiscarded.blocks()
    }

    /// Rebuild, at a read-write mount, the held-back frees that the older
    /// commits that must stay complete still depend on. The record of a session's frees
    /// lives in memory, so without this the next session could reuse them
    /// and a crash that left only an older slot would find its trees and
    /// data overwritten. Each older slot keeps the blocks it uses that are
    /// free now, until 3 newer commits are done. No on-disk
    /// change: the sets come from the older slots' own extent trees.
    /// Best effort: an older slot that cannot be read protects nothing.
    /// Out of memory is not best effort: it fails the mount, since a
    /// skipped slot would leave its blocks open to reuse.
    #[inline(never)]
    pub(super) fn protect_older_slots(&mut self) -> Result<()> {
        let newest = self.committed.generation;
        let uuid = self.label.volume_uuid;
        let mut older: Vec<CommitSlot> = Vec::new();
        let mut buf = try_boxed_zero_block()?;
        self.load_groups()?;
        for i in 0..RING_SLOTS {
            for ring in 0..self.rings() {
                let read = self.read_ring(ring, i, &mut buf);
                if but_no_mem(read)?.is_some()
                    && SlotRef::parse(&buf, &uuid, i).is_ok()
                    && let Ok(sl) = CommitSlot::decode(&buf, &uuid)
                    && sl.generation < newest
                    && newest - sl.generation < COMPLETE_COMMITS
                    && !older.iter().any(|o| o.generation == sl.generation)
                {
                    older.push(sl);
                }
            }
        }
        // Newest first: a block a newer slot uses stays held as long as
        // that slot is in the ring.
        sort::sort_by_key(&mut older, |sl| core::cmp::Reverse(sl.generation));
        let mut all = RangeSet::default();
        let mut sets = VecDeque::new();
        // The walk's lookups need only a few nodes at a time: it adds at
        // most `WALK_CACHE` nodes to the cache, so the heap of a mount with
        // a small cap stays small.
        const WALK_CACHE: usize = 4;
        let cap = self.nc.get_mut().limit;
        let walk = cap.min(self.nc.get_mut().len() + WALK_CACHE);
        self.nc.get_mut().limit = walk;
        for sl in &older {
            let set = match self.older_slot_blocks(sl) {
                Ok(set) => set,
                Err(NxfsError::NoMem) => {
                    self.nc.get_mut().limit = cap;
                    return Err(NxfsError::NoMem);
                }
                Err(_) => continue,
            };
            let mut own = RangeSet::default();
            for (&a, &e) in &set.0 {
                own.insert(a, e - a);
            }
            for (&a, &e) in &all.0 {
                own.remove(a, e - a);
            }
            for (&a, &e) in &own.0 {
                all.insert(a, e - a);
            }
            if !own.is_empty() {
                // Freed at some generation after the slot's: held until
                // the slot leaves the ring, as `release_deferred_upto`
                // counts it.
                sets.push_front((sl.generation + 1, own));
            }
        }
        self.nc.get_mut().limit = cap;
        self.deferred = sets;
        self.undiscarded = RangeSet::default();
        self.deferred_all = all;
        self.forget_full();
        Ok(())
    }

    /// The blocks an older commit uses that are free now: nodes of the volume's
    /// own trees, and what its extent tree has. A subtree that the present tree
    /// has as well is unchanged (copy-on-write) and skipped, so the walk costs
    /// about what the newer commits changed. (Its bitmaps are not held: of each
    /// there are two copies, so that the last two commits have theirs.)
    ///
    /// A tree that cannot be read protects nothing, but the others do.
    #[inline(never)]
    fn older_slot_blocks(&mut self, slot: &CommitSlot) -> Result<RangeSet> {
        // Free parts are kept as they are found, so only the result is
        // held (mount runs under the node-cache caps).
        let mut out = RangeSet::default();
        for &tree in self.volume_trees() {
            let root = match tree {
                ROOT_TREE => Ok(slot.root_tree),
                EXTENT_TREE => Ok(slot.extent_tree),
                GROUP_TREE => Ok(slot.group_tree),
                DEVICE_TREE => Ok(slot.device_tree),
                _ => self
                    .get_older(ROOT_TREE, slot.root_tree, &Key::new(tree, T_ROOT_ITEM, 0))
                    .and_then(|v| v.map_or(Ok(TreePtr::default()), |v| TreePtr::decode_tagged(&v))),
            };
            if let Some(root) = but_no_mem(root)?
                && !root.is_none()
            {
                but_no_mem(self.older_tree_blocks(tree, root, &mut out))?;
            }
        }
        Ok(out)
    }

    /// `older_slot_blocks` for one of the trees.
    #[inline(never)]
    fn older_tree_blocks(&mut self, tree: u64, root: TreePtr, out: &mut RangeSet) -> Result<()> {
        let mut stack = alloc::vec![Self::root_expect(tree, root)];
        // Bounded walk, even over damaged older nodes.
        let mut budget = self.data_end();
        while let Some(e) = stack.pop() {
            let now = self.pointer_to_node(tree, e.level, &e.low, e.block);
            let now = but_no_mem(now)?.flatten();
            if now.is_some_and(|p| p.generation == e.generation) {
                continue;
            }
            budget = budget.checked_sub(1).ok_or(NxfsError::Corrupted)?;
            self.free_parts(e.block, e.block.saturating_add(1), out)?;
            if e.level == 0 && tree != EXTENT_TREE {
                continue;
            }
            // A node that no longer reads back cannot be protected: that
            // part of the older slot is lost already.
            let Some(n) = but_no_mem(self.load_older(&e))? else {
                continue;
            };
            match &n.body {
                Body::Internal(v) => {
                    for i in 0..v.len() {
                        stack.push(Self::child_expect(&n, i)?);
                    }
                }
                Body::Leaf(v) => {
                    // One pass over the free runs under the leaf's span.
                    let mut ext = RangeSet::default();
                    for (k, _) in v {
                        if k.ty == T_EXTENT && self.run_end(k.objectid, k.offset).is_ok() {
                            ext.insert(k.objectid, k.offset);
                        }
                    }
                    let (Some((&lo, _)), Some((_, &hi))) =
                        (ext.0.first_key_value(), ext.0.last_key_value())
                    else {
                        continue;
                    };
                    let mut free = RangeSet::default();
                    self.free_parts(lo, hi, &mut free)?;
                    for (&a, &e) in &free.0 {
                        let mut p = a;
                        while let Some((xa, xe)) = ext.first_overlap(p, e) {
                            let (s, t) = (xa.max(p), xe.min(e));
                            out.insert(s, t - s);
                            p = t;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// A node of an older commit, read from the device past the cache (the
    /// cache holds current nodes, and the block may hold another node now).
    #[inline(never)]
    fn load_older(&mut self, exp: &Expect) -> Result<Node> {
        if exp.block < FIRST_DATA_BLOCK || exp.block >= self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        self.dev
            .read_block(exp.block, self.nc.get_mut().scratch())
            .map_err(device_error)?;
        match Node::decode(self.nc.get_mut().scratch(), &self.label.volume_uuid, exp) {
            Ok(n) => Ok(n),
            Err(NxfsError::NoMem) => Err(NxfsError::NoMem),
            Err(e) => {
                for i in 1..self.dev.copies(exp.block) {
                    let read = self
                        .dev
                        .read_copy(exp.block, i, self.nc.get_mut().scratch());
                    if but_no_mem_dev(read)?.is_none() {
                        continue;
                    }
                    let n = Node::decode(self.nc.get_mut().scratch(), &self.label.volume_uuid, exp);
                    if let Some(n) = but_no_mem(n)? {
                        return Ok(n);
                    }
                }
                Err(e)
            }
        }
    }

    /// The value of `key` in an older commit's tree `owner` rooted at `root`.
    #[inline(never)]
    fn get_older(&mut self, owner: u64, root: TreePtr, key: &Key) -> Result<Option<Vec<u8>>> {
        let mut n = self.load_older(&Self::root_expect(owner, root))?;
        let mut depth = 0u8;
        while !n.is_leaf() {
            depth += 1;
            if depth > MAX_TREE_DEPTH {
                return Err(NxfsError::Corrupted);
            }
            let i = Self::child_index(&n, key);
            n = self.load_older(&Self::child_expect(&n, i)?)?;
        }
        let Body::Leaf(v) = &n.body else {
            return Err(NxfsError::Corrupted);
        };
        Ok(v.binary_search_by(|(k, _)| k.cmp(key))
            .ok()
            .map(|i| v[i].1.clone()))
    }

    /// The generation of the newest valid-CRC commit slot that mount
    /// skipped because its trees did not validate: the volume was mounted
    /// read-only from an older slot. None for a normal mount.
    pub fn fallback_from(&self) -> Option<u64> {
        self.fallback_from
    }

    /// What is on the devices is unknown: no more writes until the next mount.
    #[cfg(test)]
    pub(crate) fn stop_writes(&mut self) {
        self.needs_remount = true;
    }
}

/// Gives a pointer to a root node of the running transaction the CRC of that
/// node. (An encrypted one has its tag beside it.)
fn complete(p: &mut TreePtr, tgen: u64, tops: &BTreeMap<u64, TreePtr>) -> Result<()> {
    if p.generation == tgen {
        let top = tops.get(&p.block).ok_or(NxfsError::Corrupted)?;
        if !top.same_node(p) {
            return Err(NxfsError::Corrupted);
        }
        // (`fill` of a pointer to a root is 0.)
        (p.crc, p.tag) = (top.crc, top.tag);
    }
    Ok(())
}

/// Where the pointer to the tag tree stands in `CRYPT_META`.
const CRYPT_META_TAGS: usize = 16;

/// The trees whose roots the slot has.
pub(super) const SLOT_TREES: [u64; 4] = [ROOT_TREE, EXTENT_TREE, GROUP_TREE, DEVICE_TREE];

/// The nodes that are written one after the other in a commit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    TagTrees,
    Subvolumes,
    Others,
    RootTree,
}

impl Part {
    fn of(n: &Node) -> Self {
        match n.sort {
            TreeSort::Tags => Part::TagTrees,
            TreeSort::Plain if n.owner == ROOT_TREE => Part::RootTree,
            TreeSort::Plain if is_volume_tree(n.owner) => Part::Others,
            TreeSort::Plain | TreeSort::Encrypted => Part::Subvolumes,
        }
    }
}

/// The nodes of subvolume and tag trees that this commit wrote, with their CRCs:
/// put these into their extent items, which are all new.
fn put_node_crcs(t: &mut Txn, mut nodes: Vec<(u64, u32)>) -> Result<()> {
    sort::sort(&mut nodes);
    let tgen = t.tgen;
    let mut done = 0;
    for (_, dn) in t
        .dirty
        .closing()
        .filter(|(_, d)| d.node.owner == EXTENT_TREE)
    {
        let Body::Leaf(items) = &mut dn.node.body else {
            continue;
        };
        for (k, v) in items.iter_mut().filter(|(k, _)| k.ty == T_EXTENT) {
            if let Ok(i) = nodes.binary_search_by_key(&k.objectid, |n| n.0)
                && set_node_crc(k, v, tgen, nodes[i].1)?
            {
                done += 1;
            }
        }
    }
    // Each of them has one, or a copy could never be told from an old one.
    if done == nodes.len() {
        Ok(())
    } else {
        Err(NxfsError::Corrupted)
    }
}

/// Complete the pointers in the changed leaves: `place` says where an item has
/// one.
fn complete_items(
    t: &mut Txn,
    tops: &BTreeMap<u64, TreePtr>,
    place: impl Fn(&Node, &Key) -> Option<usize>,
) -> Result<()> {
    let (tgen, allocated) = (t.tgen, &t.allocated);
    for (_, dn) in t.dirty.closing() {
        let Body::Leaf(items) = &dn.node.body else {
            continue;
        };
        for i in 0..items.len() {
            let Body::Leaf(items) = &dn.node.body else {
                break;
            };
            let Some(at) = place(&dn.node, &items[i].0) else {
                continue;
            };
            let Body::Leaf(items) = &mut dn.node.body else {
                break;
            };
            // An item that this transaction did not change may be damaged, or
            // have a pointer of a later version: that is no reason to fail. (A
            // damaged one can have any generation, but no block of now.)
            let of_now = |v: &[u8]| {
                let place = field(v, 0, 16).map(|p| (get_u64(p, 0), get_u64(p, 8)));
                place
                    .is_ok_and(|(b, g)| g == tgen && allocated.contains_any(b, b.saturating_add(1)))
            };
            let Some(v) = items[i].1.get_mut(at..).filter(|v| of_now(v)) else {
                continue;
            };
            let mut p = TreePtr::decode_tagged(v)?;
            complete(&mut p, tgen, tops)?;
            p.encode_tagged(v);
        }
    }
    Ok(())
}
