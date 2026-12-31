// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    /// Where the space is, for a message.
    #[cfg(test)]
    pub(crate) fn test_space(&self) -> alloc::string::String {
        let blocks = |r: &RangeSet| r.0.iter().map(|(a, b)| b - a).sum::<u64>();
        let t = self.txn.as_ref();
        format!(
            "capacity {}, used {}, reserve {}, held {}; transaction: used {:?}, dirty {:?}, pinned {:?}, allocated {:?}",
            self.capacity(),
            self.committed.total_used_blocks,
            self.committed.reserve_blocks,
            blocks(&self.deferred_all),
            t.map(|t| t.used),
            t.map(|t| t.dirty.len()),
            t.map(|t| blocks(&t.pinned)),
            t.map(|t| blocks(&t.allocated)),
        )
    }

    /// As if all free blocks waited for a discard. Returns how many of their ranges begin
    /// where no data can be, and go on where it can.
    #[cfg(test)]
    pub(crate) fn test_all_wait(&mut self) -> usize {
        for (s, len) in self.free_runs().unwrap() {
            self.undiscarded.insert(s, len);
            self.deferred_all.insert(s, len);
        }
        let other = &self.zones.excl[MODE_DATA];
        let both = |&(s, len): &(u64, u64)| {
            other
                .first_overlap(s, s + 1)
                .is_some_and(|r| r.1 < s + len && other.first_overlap(r.1, r.1 + 1).is_none())
        };
        self.undiscarded.iter().filter(both).count()
    }

    /// As if the volume had a feature that this version does not know.
    /// Take the checksum tree, which must be empty, away: its root item too, or
    /// only what the item points to.
    #[cfg(test)]
    pub(crate) fn test_remove_csum_tree(&mut self, item_too: bool) -> Result<()> {
        assert!(self.range(CSUM_TREE, Key::MIN, Key::MAX, 1)?.is_empty());
        self.begin()?;
        let root = self.root_of(CSUM_TREE)?;
        self.free_node(CSUM_TREE, root.block)?;
        let key = Key::new(CSUM_TREE, T_ROOT_ITEM, 0);
        match item_too {
            true => assert!(self.delete(ROOT_TREE, &key)?),
            false => self.insert(ROOT_TREE, key, &[0; super::super::fs::ROOT_ITEM_LEN])?,
        }
        let t = self.txn()?;
        t.roots.remove(&mut t.undo, &CSUM_TREE);
        t.known.forget(CSUM_TREE);
        t.loaded_roots.remove(&mut t.undo, &CSUM_TREE);
        self.commit((5, 0))
    }

    #[cfg(test)]
    pub(crate) fn test_set_later(&mut self, later: bool) {
        self.later = later;
    }

    /// Dirty nodes held by the running transaction (batched-mode threshold).
    pub fn dirty_len(&self) -> usize {
        self.txn.as_ref().map_or(0, |t| t.dirty.len())
    }

    /// Whether the running transaction has changed anything. (Blocks can have been given
    /// back, or references, before any node is changed: the commit does that.)
    pub(crate) fn has_changes(&self) -> bool {
        let changed =
            |t: &Txn| !(t.dirty.is_empty() && t.pending_free.is_empty() && t.ref_delta.is_empty());
        self.txn.as_deref().is_some_and(changed)
    }

    #[cfg(any(test, feature = "test-internals"))]
    #[allow(dead_code)]
    pub(crate) fn test_reset_tree_ops() {
        TEST_TREE_OPS.with(|ops| ops.borrow_mut().fill(0));
    }

    #[cfg(any(test, feature = "test-internals"))]
    #[allow(dead_code)]
    pub(crate) fn test_tree_ops() -> TestTreeOps {
        let ops = TEST_TREE_OPS.with(|ops| *ops.borrow());
        TestTreeOps {
            get: ops[0],
            seek: ops[1],
            insert: ops[2],
            delete: ops[3],
            cow_path: ops[4],
        }
    }

    #[cfg(test)]
    pub(crate) fn test_reset_tag_removals() {
        TEST_TAG_REMOVALS.with(|n| n.set(0));
    }

    #[cfg(test)]
    pub(crate) fn test_tag_removals() -> usize {
        TEST_TAG_REMOVALS.with(core::cell::Cell::get)
    }

    #[cfg(any(test, feature = "test-internals"))]
    #[allow(dead_code)]
    pub(crate) fn test_reset_salvage_walk_loads() {
        TEST_SALVAGE_WALK_LOADS.with(|count| count.set(0));
    }

    #[cfg(any(test, feature = "test-internals"))]
    #[allow(dead_code)]
    pub(crate) fn test_salvage_walk_loads() -> usize {
        TEST_SALVAGE_WALK_LOADS.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    pub(crate) fn test_dirty_images(&self) -> Vec<(u64, [u8; BLOCK])> {
        let uuid = self.label.volume_uuid;
        let generation = self.txn.as_ref().map_or(0, |txn| txn.tgen);
        self.txn
            .as_ref()
            .expect("running transaction")
            .dirty
            .iter()
            .map(|(&block, dn)| {
                let mut b = [0; BLOCK];
                dn.node.lay_out(&mut b, &uuid, block, generation).unwrap();
                (block, b)
            })
            .collect()
    }

    /// Test-only state used to explain a reclaim heap peak. This reports
    /// resident container sizes; it does not allocate.
    #[cfg(test)]
    pub(crate) fn reclaim_heap_state(&self) -> ReclaimHeapState {
        let (
            dirty_nodes,
            pending_alloc,
            pending_free,
            txn_allocated_ranges,
            txn_pinned_ranges,
            txn_ref_delta,
        ) = self.txn.as_ref().map_or((0, 0, 0, 0, 0, 0), |t| {
            (
                t.dirty.len(),
                t.pending_alloc.len(),
                t.pending_free.len(),
                t.allocated.len(),
                t.pinned.len(),
                t.ref_delta.len(),
            )
        });
        ReclaimHeapState {
            cache_nodes: self.nc.with(|c| c.len()),
            cache_bytes: self.nc.with(|c| c.bytes),
            dirty_nodes,
            deferred_ranges: self.deferred.iter().map(|(_, r)| r.len()).sum(),
            deferred_blocks: self.deferred.iter().map(|(_, r)| r.blocks()).sum(),
            deferred_all_ranges: self.deferred_all.len(),
            deferred_all_blocks: self.deferred_all.blocks(),
            undiscarded_ranges: self.undiscarded.len(),
            undiscarded_blocks: self.undiscarded.blocks(),
            // `older_freed` is the ring-held portion of the deferred-free
            // state; it is kept separately in the report because it is the
            // conceptual name used by the memory model.
            older_freed_ranges: self.deferred.iter().map(|(_, r)| r.len()).sum(),
            older_freed_blocks: self.deferred.iter().map(|(_, r)| r.blocks()).sum(),
            pending_alloc,
            pending_free,
            txn_allocated_ranges,
            txn_pinned_ranges,
            txn_ref_delta,
        }
    }

    /// Switch the placement policy (`MountOptions::locality`): data in the
    /// lower and metadata in the upper half of a single device. A search
    /// policy only; the free tree and all ring exclusions stay authoritative.
    pub(crate) fn set_locality(&mut self, enabled: bool) {
        self.locality = enabled;
        self.metadata_locality = enabled;
        self.locality_full = [false; 2];
        self.data_cursor = FIRST_DATA_BLOCK;
        self.meta_cursor = if enabled && !self.is_pool() {
            FIRST_DATA_BLOCK + (self.data_end() - FIRST_DATA_BLOCK) / 2
        } else {
            FIRST_DATA_BLOCK
        };
    }
}
