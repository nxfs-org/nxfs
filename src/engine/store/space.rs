// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::node::{ENCRYPTED_NODE_MAGIC, HeadRef};

/// The range that begins first; what is before `s` does not count.
fn first_of<const N: usize>(s: u64, ranges: [Option<(u64, u64)>; N]) -> Option<(u64, u64)> {
    ranges.into_iter().flatten().min_by_key(|r| r.0.max(s))
}

impl<D: BlockDevice> Store<D> {
    /// Allocate a run of up to `want` blocks (at least `min`), preferring
    /// `hint`. Returns (start, len).
    #[inline(never)]
    pub(super) fn alloc_run(&mut self, want: u64, min: u64, hint: u64) -> Result<(u64, u64)> {
        #[cfg(test)]
        if TEST_NO_SPACE_IN.with(|n| n.replace(n.get().saturating_sub(1))) == 1 {
            return Err(NxfsError::NoSpace);
        }
        let mode = self.txn()?.zone_mode;
        let mut partitioned = mode <= MODE_DATA
            && !self.locality_full[mode]
            && self.locality_exclusion(mode).is_some();
        // Nothing to forget: the first search sees everything.
        let mut searched_all = self.full.iter().all(RangeSet::is_empty);
        loop {
            match self.alloc_run_once(want, min, hint, partitioned) {
                // Never report a full volume on the word of `full`: search
                // once more without it.
                Err(NxfsError::NoSpace) if !searched_all => {
                    searched_all = true;
                    self.forget_full();
                }
                Err(NxfsError::NoSpace) if partitioned => {
                    partitioned = false;
                    if mode <= MODE_DATA {
                        self.locality_full[mode] = true;
                        #[cfg(test)]
                        {
                            self.locality_fallbacks[mode] += 1;
                        }
                    }
                }
                // Space is tight: first use what only waits for a discard,
                // its ring hold has already ended, then give up the oldest
                // deferred frees (and with them the deepest older-slot
                // fallback) before failing.
                // (For compressed data, which must be in one piece, only what
                // is long enough: its caller has another way.)
                Err(NxfsError::NoSpace)
                    if (min == 1 || mode != MODE_DATA) && !self.undiscarded.is_empty() =>
                {
                    self.use_held_back(false);
                }
                Err(NxfsError::NoSpace) if min > 1 && self.use_waiting_runs(mode, min) => {}
                // Give up an online-check pin before dipping into the 4-commit
                // crash recovery ring (`deferred`), so full-volume writes and
                // deletions never fail due to an online check.
                Err(NxfsError::NoSpace)
                    if (min == 1 || mode != MODE_DATA || !self.zones.raidz.is_empty())
                        && self.has_check_pin_held() =>
                {
                    self.revoke_check_pin(check_pin::CheckAbort::NoSpace);
                }
                Err(NxfsError::NoSpace) if min == 1 && !self.deferred.is_empty() => {
                    self.use_held_back(true);
                }
                r => return r,
            }
        }
    }

    pub(super) fn alloc_run_once(
        &mut self,
        want: u64,
        min: u64,
        hint: u64,
        partitioned: bool,
    ) -> Result<(u64, u64)> {
        let mode = self.txn()?.zone_mode;
        // Free space of this mode's zones: pool system, metadata and
        // raidz data space are separate; a single device is all mixed.
        // (Whether so much may be used, `Store::has_room` has said before.)
        let cap = self.room(mode);
        if cap < min {
            return Err(NxfsError::NoSpace);
        }
        let preferred = if partitioned {
            self.locality_exclusion(mode).map(|(a, b)| {
                if a == FIRST_DATA_BLOCK {
                    (b, self.data_end())
                } else {
                    (FIRST_DATA_BLOCK, a)
                }
            })
        } else {
            None
        };
        // Every search of a mode may skip what an earlier one found full. It
        // may learn only if one block (in a raidz chunk: one row) would have
        // done. A partitioned search stays inside its region, so what it
        // learns holds for all.
        let skip = mode <= MODE_DATA;
        #[cfg(test)]
        let skip = skip && !TEST_NO_FULL.with(core::cell::Cell::get);
        // (Neither pass would find a row that the hint is in the middle of.)
        let hint = match self.zones.raidz_at(hint) {
            Some((cs, _, d)) if mode == MODE_DATA => cs + (hint - cs) / d * d,
            _ => hint,
        };
        let row = self.zones.raidz.values().map(|r| r.1).max().unwrap_or(1);
        let learn = skip && min == 1 && (mode != MODE_DATA || cap >= row);
        let mut steps = 0u32;
        // No need to know how long a free run is beyond what fits into it.
        let most = want.max(min).saturating_add(2 * row);
        // Scan free runs from the hint, then wrap once.
        for pass in 0..2 {
            let (scan_start, scan_end) = match preferred {
                Some((region_start, region_end)) if pass == 0 => {
                    (hint.max(region_start), region_end)
                }
                Some((region_start, region_end)) => (region_start, hint.min(region_end)),
                None if pass == 0 => (hint, self.data_end()),
                None => (FIRST_DATA_BLOCK, hint),
            };
            if scan_start >= scan_end {
                continue;
            }
            let mut at = scan_start;
            while let Some((from, end)) = self.next_group(at, scan_end, &mut steps)? {
                at = at.max(from);
                let end = end.min(scan_end);
                while let Some((s, run_end)) = self.open_group(from)?.free_run(at, end, most) {
                    steps += 1;
                    if skip && let Some((_, b)) = self.full[mode].first_overlap(s, s + 1) {
                        at = b;
                        continue;
                    }
                    let blocked = self.first_blocked(mode, partitioned, s, run_end);
                    // [s, gap_end) is allocatable; the next candidate
                    // starts after the blocking range (always > s).
                    let (gap_end, skip_to) = match blocked {
                        Some((bs, be)) if bs <= s => (s, be),
                        Some((bs, be)) => (bs, be),
                        None => (run_end, run_end),
                    };
                    if let Some((at, len)) = self.fit(s, gap_end, want, min, cap, mode) {
                        self.take_run(at, len)?;
                        if learn {
                            self.note_full(mode, steps, scan_start, at + len);
                        }
                        return Ok((at, len));
                    }
                    at = skip_to;
                }
                at = at.max(end);
            }
            // (If the second pass finds nothing either, `alloc_run` drops it.)
            if learn {
                self.note_full(mode, steps, scan_start, scan_end);
            }
        }
        Err(NxfsError::NoSpace)
    }

    /// The first range of [s, e), free in the bitmaps, that cannot be handed out now.
    /// (In a function of its own: the stack of the search is that of each commit.)
    #[inline(never)]
    fn first_blocked(&self, mode: usize, partitioned: bool, s: u64, e: u64) -> Option<(u64, u64)> {
        let region = match self.locality_exclusion(mode) {
            Some((a, b)) if partitioned && a < e && b > s => Some((a.max(s), b.min(e))),
            _ => None,
        };
        let zone = self.zones.excl[mode].first_overlap(s, e);
        first_of(s, [self.first_held(s, e), region, zone])
    }

    /// The first range of [s, e), free in the bitmaps, that something else needs: the
    /// running transaction, an older commit, or a check.
    fn first_held(&self, s: u64, e: u64) -> Option<(u64, u64)> {
        let t = self.txn.as_ref();
        let pin = self.check_pin.as_ref();
        let ranges = [
            t.and_then(|t| t.allocated.first_overlap(s, e)),
            t.and_then(|t| t.pinned.first_overlap(s, e)),
            self.deferred_all.first_overlap(s, e),
            pin.and_then(|p| p.held.first_overlap(s, e)),
        ];
        first_of(s, ranges)
    }

    /// Tell the device about the free blocks of `[from, to)`, in runs of at least `min`:
    /// those that an allocation could get now. One call does a limited part of it.
    /// Returns where the next one has to go on (`to` or more: nothing is left), and the
    /// number of blocks.
    pub(crate) fn trim(&mut self, from: u64, to: u64, min: u64) -> Result<(u64, u64)> {
        // One call ends after so many discards, blocks in them, runs, or groups.
        const TELL: u32 = 16;
        const LOOK: u32 = 4096;
        const GROUPS: u32 = 16;
        if self.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        if self.needs_remount() {
            return Err(NxfsError::Io);
        }
        self.load_groups()?;
        let end = to.min(self.data_end());
        let mut at = from.max(FIRST_DATA_BLOCK);
        let (mut told, mut looked, mut groups, mut blocks) = (0, 0, 0, 0);
        while let Some((start, group_end)) = self.next_group(at, end, &mut 0)? {
            at = at.max(start);
            if groups == GROUPS {
                return Ok((at, blocks));
            }
            groups += 1;
            let group_end = group_end.min(end);
            // (The whole run, to compare it with `min`.)
            while let Some((s, e)) = self.open_group(start)?.free_run(at, group_end, u64::MAX) {
                if told == TELL || blocks >= DISCARD_STEP || looked == LOOK {
                    return Ok((s, blocks));
                }
                looked += 1;
                let (gap_end, next) = match self.first_held(s, e) {
                    Some((a, b)) => (a.max(s), b),
                    None => (e, e),
                };
                at = next;
                if gap_end - s >= min.max(1) {
                    // A long run in pieces, if what is left is still long enough. (Not in
                    // a pool: a cut in a row of a raidz chunk would leave that row out.)
                    let cut = s.saturating_add(DISCARD_STEP.max(min));
                    let mut piece_end = gap_end;
                    if !self.is_pool() && cut < gap_end && gap_end - cut >= min {
                        (piece_end, at) = (cut, cut);
                    }
                    told += 1;
                    blocks += self.discard_uncovered(s, piece_end)?;
                }
            }
            at = at.max(group_end);
        }
        Ok((to, blocks))
    }

    /// Remember that [from, to) has nothing left to allocate. Only what took
    /// some searching is worth it.
    fn note_full(&mut self, mode: usize, steps: u32, from: u64, to: u64) {
        const MIN_STEPS: u32 = 8;
        const MAX_RANGES: usize = 256;
        if steps < MIN_STEPS || from >= to {
            return;
        }
        self.full[mode].insert(from, to - from);
        if self.full[mode].0.len() > MAX_RANGES {
            self.full[mode] = RangeSet::default();
        }
    }

    /// Blocks [start, start+len) may be available from now on.
    pub(super) fn not_full(&mut self, start: u64, len: u64) {
        const MAX_RANGES: usize = 256;
        // One block can make its raidz row available again.
        let mut end = start.saturating_add(len);
        if let Some((cs, cl, d)) = self.zones.raidz_at(end.saturating_sub(1)) {
            end = (cs + (end - cs).div_ceil(d) * d).min(cs + cl);
        }
        let start = match self.zones.raidz_at(start) {
            Some((cs, _, d)) => cs + (start - cs) / d * d,
            None => start,
        };
        let len = end.saturating_sub(start);
        for f in &mut self.full {
            if !f.is_empty() {
                f.remove(start, len);
                // The long ones save the most.
                let mut shortest = 2;
                while f.0.len() > MAX_RANGES {
                    f.0.retain(|a, e| *e - *a >= shortest);
                    shortest *= 2;
                }
            }
        }
    }

    /// `full` must hold no block that a search could hand out now.
    #[cfg(test)]
    pub(super) fn test_check_full(&mut self, place: &str) {
        if !TEST_CHECK_FULL.with(core::cell::Cell::get)
            || self.txn.is_none()
            || self.full.iter().all(RangeSet::is_empty)
        {
            return;
        }
        let runs = self.free_runs().unwrap();
        for mode in 0..2 {
            for &(start, len) in &runs {
                let (mut s, e) = (start, start + len);
                while let Some((a, b)) = self.full[mode].first_overlap(s, e) {
                    let (mut p, q) = (a.max(s), b.min(e));
                    s = q;
                    while p < q {
                        let t = self.txn.as_ref().unwrap();
                        let taken = [
                            t.allocated.first_overlap(p, q),
                            t.pinned.first_overlap(p, q),
                            self.deferred_all.first_overlap(p, q),
                            self.check_pin
                                .as_ref()
                                .and_then(|pin| pin.held.first_overlap(p, q)),
                            self.zones.excl[mode].first_overlap(p, q),
                        ];
                        let taken = taken.into_iter().flatten().min_by_key(|r| r.0.max(p));
                        let (gap_end, next) = match taken {
                            Some((x, y)) if x <= p => (p, y),
                            Some((x, y)) => (x, y),
                            None => (q, q),
                        };
                        assert!(
                            self.fit(p, gap_end, 1, 1, u64::MAX, mode).is_none(),
                            "{place}: mode {mode}: blocks {p}..{gap_end} are hidden"
                        );
                        p = next;
                    }
                }
            }
        }
    }

    pub(super) fn forget_full(&mut self) {
        self.full = Default::default();
    }

    /// Fit an allocation into the free gap [s, gap_end): (start, length),
    /// or None. In a raidz chunk a data allocation starts on a row
    /// boundary and spans whole rows (the tail of its last row is padding,
    /// POOLS 3), unless it reaches the chunk's end.
    pub(super) fn fit(
        &self,
        s: u64,
        gap_end: u64,
        want: u64,
        min: u64,
        cap: u64,
        mode: usize,
    ) -> Option<(u64, u64)> {
        let rz = if mode == MODE_DATA {
            self.zones.raidz_at(s)
        } else {
            None
        };
        let Some((cs, cl, d)) = rz else {
            let avail = gap_end.saturating_sub(s);
            let len = avail.min(want).min(MAX_EXTENT_BLOCKS).min(cap);
            return (avail >= min && len >= min && len > 0).then_some((s, len));
        };
        let ce = cs + cl;
        let at = cs + (s - cs).div_ceil(d) * d;
        if at >= gap_end.min(ce) {
            return None;
        }
        let end = gap_end.min(ce);
        let avail = end - at;
        let mut len = avail
            .min(want.div_ceil(d).saturating_mul(d))
            .min(MAX_EXTENT_BLOCKS / d * d)
            .min(cap);
        if at + len != ce {
            len -= len % d;
        }
        let need = min.div_ceil(d).saturating_mul(d).min(ce - at);
        (len > 0 && len >= need && len >= min).then_some((at, len))
    }

    /// Record an allocation of [at, at+len) in the running transaction.
    fn take_run(&mut self, at: u64, len: u64) -> Result<()> {
        let kind = self.zones.counts_as(at);
        let t = self.txn()?;
        t.allocated.insert(&mut t.undo, at, len);
        t.used += len;
        t.kind_used[kind] += len;
        Ok(())
    }

    /// Repair: work the bitmaps and all numbers of used blocks out again
    /// from the extent tree, which is authoritative (REPAIR 3). To be called
    /// before the transaction changes anything. Returns the free runs before and
    /// after.
    ///
    /// `protect` are blocks in use without an extent item: they are marked as used,
    /// so that no allocation can take them. `incomplete`: more may be in use
    /// (`set_used_blocks`). The caller refuses the rebuild if the extent tree's
    /// items overlap each other.
    pub fn rebuild_free_space(
        &mut self,
        protect: &[(u64, u64)],
        incomplete: bool,
    ) -> Result<(u64, u64)> {
        let t = self.txn()?;
        if !(t.dirty.is_empty() && t.allocated.is_empty() && t.pinned.is_empty()) {
            return Err(NxfsError::Invalid);
        }
        if !self.groups_are_right()? {
            return Err(NxfsError::Corrupted);
        }
        let mut used = RangeSet::default();
        let mut counts = self.committed.counts;
        counts.nodes = [0; 6];
        let own = self.volume_nodes()?;
        if !own.complete {
            return Err(NxfsError::Corrupted);
        }
        for n in &own.nodes {
            used.insert(n.block, 1);
            *counts.of(n.tree).ok_or(NxfsError::Corrupted)? += 1;
        }
        let heights = self.known_heights()?;
        for (h, known) in counts.heights.iter_mut().zip(heights) {
            *h = known.max(*h);
        }
        (counts.extents, counts.lz4, counts.encrypted) = (0, 0, 0);
        let mut work = false;
        for (k, v) in self.range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)? {
            let u = feature_use(ROOT_TREE, &k, &v);
            counts.encrypted += u64::from(u.encrypted);
            work |= u.work;
        }
        for (k, v) in self.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)? {
            counts.extents += 1;
            counts.lz4 += u64::from(feature_use(EXTENT_TREE, &k, &v).lz4);
            // (A key that cannot be right says nothing of any block.)
            if k.ty == T_EXTENT && self.extent_end(k.objectid, k.offset)?.is_some() {
                used.insert(k.objectid, k.offset);
            }
        }
        for &(s, l) in protect {
            self.run_end(s, l)?;
            used.insert(s, l);
        }
        for (s, l) in self.fixed_runs()? {
            used.insert(s, l);
        }
        let before = self.free_runs()?.len() as u64;
        self.unhold(&used);
        self.set_used_blocks(&used, incomplete)?;
        // Before the first allocation or free: they go by these counters, and
        // wrong ones would stop the rebuild that is to correct them.
        let kinds = self.kinds_in_use().ok_or(NxfsError::Invalid)?;
        let total = self
            .groups
            .iter()
            .flat_map(|m| m.values().map(|g| g.used))
            .sum();
        let t = self.txn()?;
        (t.used, t.kind_used, t.counts) = (total, kinds, counts);
        t.work |= work;
        let after = self.free_runs()?.len() as u64;
        Ok((before, after))
    }

    /// The end of the extent that `block` is in, and how many files and snapshots
    /// refer to it, as of the last commit. `u64::MAX` and 1 if it is newer.
    pub(crate) fn references(&self, block: u64) -> Result<(u64, u64)> {
        let key = Key::new(block, T_EXTENT, u64::MAX);
        self.seek_le_with_shared(EXTENT_TREE, &key, |hit| {
            if let Some((k, v)) = hit
                && k.ty == T_EXTENT
                && let Some(end) = k.objectid.checked_add(k.offset)
                && block < end
            {
                return Ok((end, ExtentItem::decode(k, v)?.refcount));
            }
            Ok((u64::MAX, 1))
        })
    }

    /// Repair: an extent item for blocks in use that have none (start, length, item). The
    /// bitmaps show them as used already, and they overlap no other extent.
    pub(crate) fn add_extent_item(&mut self, item: &(u64, u64, ExtentItem)) -> Result<()> {
        let &(start, len, mut item) = item;
        if item.generation == 0 {
            item.generation = self.txn()?.tgen; // not known
        }
        self.insert(EXTENT_TREE, Key::new(start, T_EXTENT, len), &item.encode())
    }

    /// Whether the group tree has the items that it must have, and nothing else: also
    /// what the engine passes over counts.
    pub(crate) fn groups_are_right(&mut self) -> Result<bool> {
        let mut groups = Vec::new();
        for (k, v) in self.range(GROUP_TREE, Key::MIN, Key::MAX, usize::MAX)? {
            let Some(g) = but_no_mem(self.decode_group(&k, &v))? else {
                return Ok(false);
            };
            try_push(&mut groups, (g.start, g.len))?;
        }
        Ok(groups == self.expected_groups() && groups == self.block_groups()?)
    }

    /// Repair: set the stored refcount of the extent starting at `start`.
    pub fn set_extent_refcount(&mut self, start: u64, rc: u64) -> Result<()> {
        let (k, mut v) = self.extent_containing(start)?;
        if k.objectid != start || rc == 0 {
            return Err(NxfsError::Invalid);
        }
        set_references(&mut v, rc)?;
        self.insert(EXTENT_TREE, k, &v)
    }

    /// Repair: give the extent at `k` the fields of `item`.
    pub(crate) fn set_extent_item(&mut self, k: &Key, item: &ExtentItem) -> Result<()> {
        let mut v = item.encode();
        if let Some(old) = self.get_in(EXTENT_TREE, self.own_root(EXTENT_TREE)?, k)?
            && old.len() == v.len()
        {
            v = old;
            item.put(&mut v)?;
        }
        self.insert(EXTENT_TREE, *k, &v)
    }

    /// What stands where `item`, the extent item of a node at `block`, says that
    /// one of subvolume `id` is, which is being deleted without its key
    /// (ENCRYPTION 10). The item may be wrong, and this a node in use.
    #[inline(never)]
    pub(crate) fn node_to_drop(&self, block: u64, item: &ExtentItem, id: u64) -> Result<ToDrop> {
        let BackRef::Meta { level, .. } = item.backref else {
            return Ok(ToDrop::Other);
        };
        if block < FIRST_DATA_BLOCK || block >= self.data_end() {
            return Ok(ToDrop::Other);
        }
        let uuid = &self.label.volume_uuid;
        let at = (block, level, item.generation);
        let mut found = ToDrop::Other;
        let mut b = try_boxed_zero_block()?;
        for i in 0..self.dev.copies(block).max(1) {
            if but_no_mem_dev(self.dev.read_copy(block, i, &mut b))?.is_none() {
                continue;
            }
            // (The CRC in the item tells an older node with the same place and
            // generation from the one that the item means.)
            if HeadRef::over(&b[..])?.crc() != item.crc {
                continue;
            }
            if closed_node::stands_here(&b, uuid, id, at, None).is_ok() {
                return Ok(ToDrop::Its);
            }
            if closed_node::plain_stands_here(&b, uuid, id, at) {
                found = ToDrop::Plain;
            }
        }
        Ok(found)
    }

    /// Whether an encrypted node, of whatever subvolume, stands at `block`, or a
    /// copy that cannot be read may be one.
    pub(crate) fn may_be_encrypted_node(&self, block: u64) -> Result<bool> {
        let mut unread = self.dev.copies_missing(block);
        let mut b = try_boxed_zero_block()?;
        for i in 0..self.dev.copies(block).max(1) {
            match but_no_mem_dev(self.dev.read_copy(block, i, &mut b))? {
                Some(()) if b[..4] == ENCRYPTED_NODE_MAGIC => return Ok(true),
                Some(()) => {}
                None => unread = true,
            }
        }
        Ok(unread)
    }

    /// Repair: free a leaked extent (and its checksums and tags for data).
    pub fn free_leaked_extent(&mut self, start: u64) -> Result<u64> {
        let (k, v) = self.extent_containing(start)?;
        if k.objectid != start {
            return Err(NxfsError::Invalid);
        }
        // One that cannot be decoded can be data, too.
        let item = but_no_mem(ExtentItem::decode(&k, &v))?;
        if item.is_none_or(|i| !i.is_node()) {
            self.csum_clear(start, k.offset)?;
        }
        // (No mapping has these blocks, so a tag for them is one too many,
        // whoever the owner really is.)
        if let Some(subvol) = item.and_then(|i| i.backref.data_subvol())
            && self.is_root_unlocked(subvol)
        {
            self.tag_remove_range(subvol, start, k.offset)?;
        }
        self.free_blocks(start, k.offset)?;
        Ok(k.offset)
    }

    /// Allocate one metadata block.
    pub(super) fn alloc_meta(&mut self, owner: u64, level: u8) -> Result<u64> {
        let device = owner == DEVICE_TREE && self.is_pool();
        let hint = if device {
            FIRST_DATA_BLOCK
        } else {
            self.txn()?.meta_cursor
        };
        self.txn()?.zone_mode = if device { MODE_DEVICE } else { MODE_META };
        let r = self.alloc_run(1, 1, hint);
        self.txn()?.zone_mode = MODE_META;
        let (b, _) = r?;
        let t = self.txn()?;
        if !device {
            t.meta_cursor = b + 1;
        }
        if is_volume_tree(owner) {
            *t.counts.of(owner).ok_or(NxfsError::Invalid)? += 1;
            return Ok(b);
        }
        t.push_pending_alloc(AllocEvent {
            start: b,
            len: 1,
            flags: EXT_META,
            backref: BackRef::Meta { owner, level },
        });
        Ok(b)
    }

    /// Allocate up to `want` contiguous data blocks near `hint`.
    pub fn alloc_data(
        &mut self,
        want: u64,
        hint: Option<u64>,
        backref: BackRef,
    ) -> Result<(u64, u64)> {
        self.check_new_backref(&backref)?;
        let subvol = backref.data_subvol();
        let h = match hint {
            Some(h) => h,
            None => self.txn()?.data_cursor,
        };
        #[cfg(test)]
        self.test_check_full("alloc_data");
        #[cfg(test)]
        if let (most, tries @ 1..) = TEST_DATA_PIECES.with(core::cell::Cell::get)
            && want > most
        {
            assert!(tries > 1, "it tries again and again");
            TEST_DATA_PIECES.with(|c| c.set((most, tries - 1)));
            return Err(NxfsError::NoSpace);
        }
        self.txn()?.zone_mode = MODE_DATA;
        let r = self.alloc_run(want, 1, h);
        self.txn()?.zone_mode = MODE_META;
        let (s, len) = r?;
        let t = self.txn()?;
        t.data_cursor = s + len;
        // The extent covers any raidz row padding; the caller maps at most
        // what it asked for.
        t.push_pending_alloc(AllocEvent {
            start: s,
            len,
            flags: EXT_DATA,
            backref,
        });
        self.clear_padding(subvol, s, len, want)?;
        Ok((s, len.min(want)))
    }

    /// Allocate up to `want` contiguous blocks behind the data written last, for several
    /// extents: `note_data` for each of them has to follow, until all are given away.
    /// Not for a pool with RAID-Z.
    pub(crate) fn alloc_for_pieces(&mut self, want: u64) -> Result<(u64, u64)> {
        if !self.zones.raidz.is_empty() {
            return Err(NxfsError::Invalid);
        }
        #[cfg(test)]
        self.test_check_full("alloc_for_pieces");
        let t = self.txn()?;
        t.zone_mode = MODE_DATA;
        let hint = t.data_cursor;
        let r = self.alloc_run(want, 1, hint);
        let t = self.txn()?;
        t.zone_mode = MODE_META;
        let (start, len) = r?;
        t.data_cursor = start + len;
        Ok((start, len))
    }

    /// `[start, start + len)`, from `alloc_for_pieces`, is an extent of its own.
    pub(crate) fn note_data(&mut self, start: u64, len: u64, backref: BackRef) -> Result<()> {
        self.check_new_backref(&backref)?;
        self.txn()?.push_pending_alloc(AllocEvent {
            start,
            len,
            flags: EXT_DATA,
            backref,
        });
        Ok(())
    }

    /// Whether `alloc_for_pieces` can be used.
    pub(crate) fn has_raidz(&self) -> bool {
        !self.zones.raidz.is_empty()
    }

    /// Fail closed: data of an encrypted root never gets an owner that shows
    /// its inode and offset, nor that of a plain root the other kind.
    fn check_new_backref(&mut self, b: &BackRef) -> Result<()> {
        let encrypted = matches!(b, BackRef::Encrypted { .. });
        match b.data_subvol() {
            Some(sv) if encrypted && self.is_root_unlocked(sv) => Ok(()),
            // `Locked` for a locked encrypted root. The transaction has
            // looked its subvolume up already, so this is a map lookup.
            Some(sv) if !encrypted && !self.is_root_unlocked(sv) => self.root_of(sv).map(|_| ()),
            _ => Err(NxfsError::Invalid),
        }
    }

    /// Allocate exactly `len` contiguous data blocks, for compressed data.
    pub fn alloc_data_contig(
        &mut self,
        len: u64,
        hint: Option<u64>,
        backref: BackRef,
    ) -> Result<u64> {
        self.check_new_backref(&backref)?;
        let subvol = backref.data_subvol();
        let h = match hint {
            Some(h) => h,
            None => self.txn()?.data_cursor,
        };
        self.txn()?.zone_mode = MODE_DATA;
        let r = self.alloc_run(len, len, h);
        self.txn()?.zone_mode = MODE_META;
        let (s, got) = r?;
        if got < len {
            return Err(NxfsError::Corrupted);
        }
        let t = self.txn()?;
        t.data_cursor = s + got;
        t.push_pending_alloc(AllocEvent {
            start: s,
            len: got,
            flags: EXT_DATA | EXT_LZ4,
            backref,
        });
        self.clear_padding(subvol, s, got, len)?;
        Ok(s)
    }

    /// Blocks an extent got beyond what was asked for (the rest of a RAID-Z
    /// row) never get checksums or tags: leftovers there would fail scrub.
    fn clear_padding(
        &mut self,
        subvol: Option<u64>,
        start: u64,
        got: u64,
        want: u64,
    ) -> Result<()> {
        match subvol {
            Some(subvol) if got > want => self.clear_proofs(subvol, start + want, got - want),
            _ => Ok(()),
        }
    }

    /// Remove the checksums and the tags of data blocks of `subvol`: they
    /// become free, or nothing is written in them yet.
    pub(crate) fn clear_proofs(&mut self, subvol: u64, start: u64, len: u64) -> Result<()> {
        self.csum_clear(start, len)?;
        if self.is_encrypted_tree(subvol) {
            self.tag_remove_range(subvol, start, len)?;
        }
        Ok(())
    }

    fn locality_exclusion(&self, mode: usize) -> Option<(u64, u64)> {
        if !self.locality
            || self.is_pool()
            || mode == MODE_DEVICE
            || (mode == MODE_META && !self.metadata_locality)
        {
            return None;
        }
        let midpoint = FIRST_DATA_BLOCK + (self.data_end() - FIRST_DATA_BLOCK) / 2;
        Some(if mode == MODE_DATA {
            (midpoint, self.data_end())
        } else {
            (FIRST_DATA_BLOCK, midpoint)
        })
    }

    /// Release a whole extent, or all that this transaction has left of it.
    pub fn free_blocks(&mut self, start: u64, len: u64) -> Result<()> {
        self.free_part(start, len, (start, start.saturating_add(len)))
    }

    /// Release `[start, start + len)` in this transaction; `of` (from, to) is what
    /// is left of its extent.
    pub fn free_part(&mut self, start: u64, len: u64, of: (u64, u64)) -> Result<()> {
        let r = self.free_part_inner(start, len, of);
        self.poison_on(r)
    }

    fn free_part_inner(&mut self, start: u64, len: u64, of: (u64, u64)) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = self.run_end(start, len)?;
        // Raidz data space is freed in whole rows only (POOLS.md
        // 9.2): a partly freed row stays allocated, inside its extent, until
        // the rest of it is freed.
        let (start, len) = match self.zones.raidz_at(start) {
            Some((cs, cl, d)) => {
                let ce = cs + cl;
                let a = cs + (start - cs).div_ceil(d) * d;
                let z = if end >= ce {
                    ce
                } else {
                    cs + (end - cs) / d * d
                };
                if z <= a {
                    return Ok(());
                }
                // Rows already freed in this transaction are not freed
                // twice (raidz releases whole unreferenced ranges).
                let pinned = self.txn()?.pinned.clone();
                let mut cur = a;
                while cur < z {
                    match pinned.first_overlap(cur, z) {
                        Some((pa, pe)) if pa <= cur => cur = pe.min(z),
                        Some((pa, _)) => {
                            self.free_run(cur, pa - cur, of)?;
                            cur = pa;
                        }
                        None => {
                            self.free_run(cur, z - cur, of)?;
                            cur = z;
                        }
                    }
                }
                return Ok(());
            }
            None => (start, len),
        };
        self.free_run(start, len, of)
    }

    /// The part `[a, z)` of extent `[from, to)` that has to stay for the mapping
    /// `[start, end)`, and where the last piece begins that is freed at once (SPACE
    /// 5): 256 blocks or whole rows of RAID-Z.
    pub(crate) fn pieces_of(
        &self,
        (from, to): (u64, u64),
        (start, end): (u64, u64),
    ) -> (u64, u64, impl Fn(u64) -> u64 + use<D>) {
        const PIECE: u64 = 256;
        let (base, row) = match self.zones.raidz_at(start) {
            Some((chunk, _, d)) => (chunk, d.max(1)),
            None => (0, 1),
        };
        let piece = (PIECE / row).max(1) * row;
        let a = base + (start - base) / row * row;
        let z = base + (end - base).div_ceil(row) * row;
        let before = move |at: u64| base + (at - base).saturating_sub(1) / piece * piece;
        (a.max(from), z.min(to), before)
    }

    /// Release a node of `tree` that no parent has any more. One of the volume's
    /// own trees has no extent item: only its bit changes.
    pub(super) fn free_node(&mut self, tree: u64, block: u64) -> Result<()> {
        if !is_volume_tree(tree) {
            return self.free_blocks(block, 1);
        }
        let r = self.run_end(block, 1).and_then(|_| {
            let n = self.txn()?.counts.of(tree).ok_or(NxfsError::Invalid)?;
            *n = n.saturating_sub(1);
            self.give_back(block, 1)
        });
        self.poison_on(r)
    }

    /// Record the release of [start, start+len) in the running transaction.
    fn free_run(&mut self, start: u64, len: u64, of: (u64, u64)) -> Result<()> {
        self.rekey_delta_on_free(start, len)?;
        self.give_back(start, len)?;
        let t = self.txn()?;
        t.pending_free.push((start, len));
        t.cuts += u64::from(start > of.0) + u64::from(start + len < of.1);
        Ok(())
    }

    /// Count [start, start+len) as free.
    pub(super) fn give_back(&mut self, start: u64, len: u64) -> Result<()> {
        let kind = self.zones.counts_as(start);
        // (What a closed group gets back, nobody can have.)
        let closed = self.in_closed_group(start)?;
        let t = self.txn()?;
        // (Nobody gets a block that was freed in this transaction. So it cannot be freed
        // again: two extent items have it.)
        if t.pinned.first_overlap(start, start + len).is_some() {
            return Err(NxfsError::Corrupted);
        }
        t.pinned.insert(&mut t.undo, start, len);
        t.used = t.used.checked_sub(len).ok_or(NxfsError::Corrupted)?;
        if !closed {
            t.kind_used[kind] = t.kind_used[kind]
                .checked_sub(len)
                .ok_or(NxfsError::Corrupted)?;
            t.kind_pinned[kind] += len;
        }
        Ok(())
    }

    /// Allocation zones (chunk kinds, raidz geometry).
    pub fn zones(&self) -> &Zones {
        &self.zones
    }

    /// Whether `[s, s+len)` was allocated in this transaction.
    pub fn allocated_in_txn(&self, s: u64, len: u64) -> bool {
        let Some(e) = s.checked_add(len) else {
            return false;
        };
        self.txn.as_ref().is_some_and(|t| {
            t.allocated
                .first_overlap(s, e)
                .is_some_and(|(a, b)| a <= s && b >= e)
        })
    }
}
