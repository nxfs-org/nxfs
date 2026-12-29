// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::registry::{
    GROUP_DATA, GROUP_METADATA, GROUP_MIXED, GROUP_SYSTEM, POOL_FEATURE,
};

impl<D: BlockDevice> Store<D> {
    /// The volume has several devices.
    pub fn is_pool(&self) -> bool {
        self.committed.incompat.has(POOL_FEATURE.bit)
    }

    /// Whether chunks are made on demand: in every pool.
    pub fn is_dynamic(&self) -> bool {
        self.is_pool()
    }

    /// Take back a chunk that was not committed.
    pub(super) fn unmap_chunk(&mut self, logical: u64) {
        if let Some(p) = self.dev.pool_mut() {
            p.drop_chunk(logical);
        }
    }

    /// The pool's chunks: committed ones and this transaction's new ones.
    pub(super) fn all_chunks(&self) -> Vec<ChunkItem> {
        let mut all = self.pool_chunks.clone();
        if let Some(t) = self.txn.as_ref() {
            all.extend(t.new_chunks.iter().cloned());
        }
        all
    }

    /// The chunks that the running transaction has made.
    pub(crate) fn chunks_not_committed(&self) -> &[ChunkItem] {
        self.txn.as_ref().map_or(&[], |t| &t.new_chunks)
    }

    /// Rebuild the allocation zones from the pool's chunks (dynamic pools,
    /// after a chunk is made or dropped).
    pub(super) fn rebuild_zones(&mut self) {
        if self.is_pool() && self.is_dynamic() {
            let all = self.all_chunks();
            self.zones = Zones::new(&all, &self.pool_blocked, self.data_end());
            self.forget_full();
        }
    }

    /// End of the space chunks occupy: on a dynamic pool the end of its
    /// highest chunk, otherwise the data region's end.
    pub fn alloc_end(&self) -> u64 {
        if self.is_dynamic() {
            self.all_chunks()
                .iter()
                .map(|c| c.logical + c.len)
                .max()
                .unwrap_or(FIRST_DATA_BLOCK)
        } else {
            self.data_end()
        }
    }

    /// Blocks of the data region usable now: on a dynamic pool the length
    /// of its chunks, otherwise what belongs to groups.
    pub fn capacity(&self) -> u64 {
        if self.is_pool() {
            self.all_chunks().iter().map(|c| c.len).sum()
        } else {
            self.space_end() - FIRST_DATA_BLOCK
        }
    }

    /// Dynamic pool: make one chunk for allocation mode `mode`
    /// (`MODE_META` or `MODE_DATA`) in the running transaction
    /// (POOLS 7): the pool plans and maps it, then its chunk
    /// item, block-group item and free run are inserted, so it becomes
    /// durable with the transaction and is unmapped if the transaction is
    /// rolled back or aborted. Must run between calls (no tree change in
    /// progress). `Ok(false)` when no member set has room.
    pub fn grow(&mut self, mode: usize) -> Result<bool> {
        if !self.is_dynamic() || self.read_only {
            return Ok(false);
        }
        self.txn()?;
        self.load_groups()?;
        // (It brings the room that its own nodes need.)
        self.use_leaving(false);
        // (A chunk for the device tree brings its own room.)
        if mode != MODE_DEVICE && self.device_tree_room(self.cost_of_chunk()) < 0 {
            return Ok(false);
        }
        let Some((l, len, v)) = self.dev.pool_mut().and_then(|p| p.grow_chunk(mode)) else {
            return Ok(false);
        };
        let c = match ChunkItem::decode(
            &Key::new(l, T_CHUNK, len),
            &v,
            self.label.block_group_blocks,
        ) {
            Ok(c) => c,
            Err(e) => {
                self.unmap_chunk(l);
                return Err(e);
            }
        };
        let (key, kind) = (c.key(), c.group_kind());
        self.txn()?.new_chunks.push(c);
        self.rebuild_zones();
        let bitmap = match kind {
            GROUP_DATA => self.alloc_bitmaps().map(Some),
            _ => Ok(None),
        };
        if matches!(bitmap, Err(NxfsError::NoSpace)) {
            // First more space for metadata, if that can be had.
            let last = self.txn()?.new_chunks.pop();
            self.drop_new_chunks(last.as_slice(), &[]);
            return Ok(self.grow(MODE_META)? && self.grow(mode)?);
        }
        let r = bitmap.and_then(|at| {
            self.insert(DEVICE_TREE, key, &v)?;
            self.make_group(l, len, kind, at)
        });
        self.poison_on(r)?;
        Ok(true)
    }

    /// Free blocks of groups that may be written, for nodes and for the device tree.
    /// `on`: which chunks count.
    fn free_blocks_on(&self, on: &dyn Fn(u64) -> bool) -> [u64; 2] {
        let mut free = [0; 2];
        for g in self.groups.iter().flat_map(|g| g.values()) {
            let i = match g.kind() {
                GROUP_MIXED | GROUP_METADATA => 0,
                GROUP_SYSTEM => 1,
                _ => continue,
            };
            let blocked = overlap_len(&self.pool_blocked, g.start, g.len) > 0;
            if !blocked && !g.is_closed() && on(g.start) {
                free[i] += g.len.saturating_sub(g.used);
            }
        }
        free
    }

    /// How many blocks more than the floor (SPACE 5, "Device tree") are free in the
    /// chunks of the device tree, if it gets `more` nodes.
    fn device_tree_room(&self, more: u64) -> i64 {
        let free = match self.txn.as_ref() {
            // (What the transaction frees is usable after it.)
            Some(t) => self.room(MODE_DEVICE) + t.kind_pinned[KIND_SYS],
            None => self.free_blocks_on(&|_| true)[1],
        };
        let counts = self
            .txn
            .as_ref()
            .map_or(self.committed.counts, |t| t.counts);
        free as i64 - device_tree_floor(counts.nodes[5] + more) as i64 - more as i64
    }

    /// After a commit: make chunks for the device tree, each in a commit of its own,
    /// before the next ones need them. The commit that was asked for is done, so what
    /// goes wrong here is no error of it.
    pub(super) fn keep_device_tree_room(&mut self, time: (u64, u32)) {
        if !self.is_pool() || self.read_only || self.needs_remount {
            return;
        }
        // (So that all chunks that one transaction makes keep the floor.)
        let more = 16 + self.committed.counts.nodes[5] / 4;
        while self.groups.is_some() && self.device_tree_room(more) < 0 {
            if !matches!(self.grow_system(time), Ok(true)) {
                break;
            }
        }
    }

    /// One more chunk for the device tree. `false`: no place, or there are 8. If the
    /// chunks that it has now lack a member, this commit is written there all the same, as
    /// for a member that is replaced: without it, no other chunk could be made either.
    pub(crate) fn grow_system(&mut self, time: (u64, u32)) -> Result<bool> {
        let mut grown = Err(NxfsError::NoSpace);
        for anywhere in [false, true] {
            if let Some(p) = self.dev.pool_mut().filter(|_| anywhere) {
                p.device_tree_only(true);
            }
            grown = self.begin().and_then(|()| self.grow(MODE_DEVICE));
            // (Its item in the group tree takes nothing that deletions need.)
            if grown == Ok(true) && !self.has_room(Class::Giving, &Cost::NONE) {
                grown = Ok(false);
            }
            if grown == Ok(true) {
                // (Not `commit`: that would come here again.)
                grown = self.commit_running(time).map(|()| true);
            } else if self.txn.is_some() {
                self.abort();
            }
            if let Some(p) = self.dev.pool_mut().filter(|_| anywhere) {
                p.device_tree_only(false);
            }
            if grown != Err(NxfsError::NoSpace) {
                break;
            }
        }
        grown
    }

    /// Whether the chunks that `on` names have room enough for deletions and for the
    /// device tree, or which of the two has not (`MODE_*`).
    pub(crate) fn short_on(&mut self, on: &dyn Fn(u64) -> bool) -> Result<Option<usize>> {
        self.load_groups()?;
        // (A member can have come back since the last transaction.)
        self.refresh_blocked();
        let [nodes, device] = self.free_blocks_on(on);
        if device < device_tree_floor(self.committed.counts.nodes[5]) {
            return Ok(Some(MODE_DEVICE));
        }
        Ok((nodes < self.floor_with_group()).then_some(MODE_META))
    }

    /// Dynamic pool: make chunks in the running transaction until a change of
    /// `class` that costs `cost` has room. `Ok(false)` when it still has not and
    /// no more chunk fits.
    pub fn grow_for(&mut self, class: Class, cost: &Cost) -> Result<bool> {
        self.use_leaving(false);
        for _ in 0..1 << 16 {
            let Some(mode) = self.short_to_grow(class, cost) else {
                return Ok(true);
            };
            if !self.grow(mode)? {
                return Ok(false);
            }
        }
        Ok(false)
    }

    fn short_to_grow(&self, class: Class, cost: &Cost) -> Option<usize> {
        match class {
            Class::Adding => self.short_for_chunk(cost),
            _ => match self.short_mode(class, cost, false)? {
                // A chunk for data costs nodes and brings none.
                MODE_DATA => self.short_mode(class, &self.with_group(cost), false),
                mode => Some(mode),
            },
        }
    }
}

/// Free blocks that the chunks of the device tree must have when it has `nodes` nodes, so
/// that members can always be replaced (SPACE 5, "Device tree").
fn device_tree_floor(nodes: u64) -> u64 {
    #[cfg(test)]
    let nodes = nodes + MORE_NODES.with(|n| n.get());
    3 * nodes + 128
}

#[cfg(test)]
std::thread_local! {
    /// As if the device tree had so many nodes more: tens of thousands of chunks are too
    /// many for a test.
    pub(crate) static MORE_NODES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}
