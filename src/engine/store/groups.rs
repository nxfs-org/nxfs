// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Block groups and their bitmaps (SPACE 2, FORMAT 7.3).
//!
//! What is in memory is always the state of the last commit. The blocks that
//! the running transaction took and gave back are in the transaction, and
//! change the bitmaps when it is committed.

use super::*;
use crate::format::items::extent::{GroupMut, GroupRef};
use crate::format::registry::{GROUP_DATA, GROUP_METADATA, GROUP_MIXED, GROUP_SYSTEM};

/// Blocks that one bitmap block stands for.
pub(super) const BITS: u64 = 8 * BLOCK as u64;

type Bits = Box<[u8; BLOCK]>;

#[derive(Clone, Debug)]
pub(crate) struct Group {
    pub(crate) start: u64,
    pub(crate) len: u64,
    pub(crate) used: u64,
    kind: u8,
    bitmap: u64,
    valid: u8,
    written: u8,
    crcs: [u32; 8],
    /// Empty: not read yet. `None`: that bitmap block is lost.
    bits: Vec<Option<Bits>>,
    /// It gives no block.
    closed: bool,
    /// Bitmap blocks that must be written although no block changed (repair).
    stale: u8,
    /// When it was read or changed last (`Store::group_clock`).
    last: u64,
}

/// What a commit makes of a group.
#[derive(Clone, Debug)]
pub(super) struct NewGroup {
    start: u64,
    used: u64,
    valid: u8,
    written: u8,
    crcs: [u32; 8],
    closed: bool,
    /// The bitmap blocks that it writes: which one, where to, and the bits.
    bits: Vec<(usize, u64, Bits)>,
}

/// Give the bits `[from, to)` the value `set`: how many had the other one.
pub(super) fn change(b: &mut [u8; BLOCK], from: u64, to: u64, set: bool) -> u64 {
    let mut changed = 0;
    let mut at = from;
    while at < to {
        let word = (at / 64 * 8) as usize;
        let len = (64 - at % 64).min(to - at);
        let mask = (u64::MAX >> (64 - len)) << (at % 64);
        let old = get_u64(b, word);
        let new = if set { old | mask } else { old & !mask };
        changed += u64::from((old ^ new).count_ones());
        put_u64(b, word, new);
        at += len;
    }
    changed
}

/// The parts of `set` in `[from, to)`, as (start, end).
fn parts(set: &RangeSet, from: u64, to: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
    let mut at = from;
    core::iter::from_fn(move || {
        let (a, b) = set.first_overlap(at, to)?;
        let part = (a.max(at), b.min(to));
        at = part.1;
        Some(part)
    })
}

impl Group {
    pub(super) fn kind(&self) -> u8 {
        self.kind
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed
    }

    /// The first block in `[from, to)`, which lies in the group, whose bit is
    /// `set`. All bits of a lost bitmap block count as set.
    fn find(&self, from: u64, to: u64, set: bool) -> Option<u64> {
        debug_assert!(!self.bits.is_empty() && from >= self.start);
        let mut at = from - self.start;
        let end = to.checked_sub(self.start)?;
        while at < end {
            let word = match self.bits.get((at / BITS) as usize)? {
                Some(b) => get_u64(&b[..], (at % BITS / 64 * 8) as usize),
                None => u64::MAX,
            };
            let found = if set { word } else { !word } >> (at % 64);
            if found != 0 {
                let at = at + u64::from(found.trailing_zeros());
                return (at < end).then_some(self.start + at);
            }
            at += 64 - at % 64;
        }
        None
    }

    /// The first run of blocks in `[from, to)` whose bits are 0, as (start,
    /// end). A longer one ends after `most` blocks.
    pub(crate) fn free_run(&self, from: u64, to: u64, most: u64) -> Option<(u64, u64)> {
        let s = self.find(from, to, false)?;
        let to = to.min(s.saturating_add(most));
        Some((s, self.find(s, to, true).unwrap_or(to)))
    }

    /// Bits set in `[from, to)`.
    fn count(&self, from: u64, to: u64) -> u64 {
        let mut free = 0;
        let mut at = from;
        while let Some((s, e)) = self.free_run(at, to, u64::MAX) {
            free += e - s;
            at = e;
        }
        (to - from) - free
    }

    fn end(&self) -> u64 {
        self.start + self.len
    }

    /// The same without its bits: they are big.
    fn without_bits(&self) -> Self {
        Self {
            start: self.start,
            len: self.len,
            used: self.used,
            kind: self.kind,
            bitmap: self.bitmap,
            valid: self.valid,
            written: self.written,
            crcs: self.crcs,
            bits: Vec::new(),
            closed: self.closed,
            stale: self.stale,
            last: self.last,
        }
    }

    /// The blocks that bitmap block `i` stands for.
    fn blocks_of(&self, i: usize) -> (u64, u64) {
        let from = self.start + i as u64 * BITS;
        (from, (from + BITS).min(self.end()))
    }

    /// Both copies of all bitmap blocks of `size` blocks: (start, length).
    pub(crate) fn bitmaps(&self, size: u64) -> (u64, u64) {
        (self.bitmap, 2 * bitmap_blocks(size))
    }

    /// The copies that count, with their CRCs. (None of one never written.)
    fn valid_bitmaps(&self, size: u64) -> impl Iterator<Item = (u64, u32)> + '_ {
        let n = bitmap_blocks(size);
        (0..n)
            .filter(|i| self.written >> i & 1 != 0)
            .map(move |i| (self.place(i, n), self.crcs[i as usize]))
    }

    pub(super) fn first_bitmap(&self) -> u64 {
        self.bitmap
    }

    fn place(&self, i: u64, n: u64) -> u64 {
        self.bitmap + u64::from(self.valid >> i & 1) * n + i
    }

    /// A bitmap block that was read is lost.
    pub(crate) fn has_lost_bits(&self) -> bool {
        self.bits.iter().any(Option::is_none)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_parts(
        start: u64,
        len: u64,
        used: u64,
        kind: u8,
        bitmap: u64,
        valid: u8,
        written: u8,
        crcs: [u32; 8],
    ) -> Self {
        Self {
            start,
            len,
            used,
            kind,
            bitmap,
            valid,
            written,
            crcs,
            bits: Vec::new(),
            closed: false,
            stale: 0,
            last: 0,
        }
    }

    pub(super) fn written_bit(&self, i: u64) -> u8 {
        (self.written >> i) & 1
    }

    pub(super) fn crc_at(&self, i: usize) -> u32 {
        self.crcs[i]
    }

    pub(super) fn place_at(&self, i: u64, n: u64) -> u64 {
        self.place(i, n)
    }

    pub(super) fn set_bits(&mut self, bits: Vec<Option<Bits>>) {
        self.bits = bits;
    }

    pub(super) fn set_closed(&mut self, closed: bool) {
        self.closed = closed;
    }

    pub(super) fn count_range(&self, from: u64, to: u64) -> u64 {
        self.count(from, to)
    }

    pub(super) fn find_bit(&self, from: u64, to: u64, set: bool) -> Option<u64> {
        self.find(from, to, set)
    }
}

/// Bitmap blocks of a group of `size` blocks (each has two copies).
pub(super) fn bitmap_blocks(size: u64) -> u64 {
    (size / BITS).max(1)
}

/// The groups of a single device with `total` blocks: (start, length).
fn device_groups(total: u64, size: u64) -> impl Iterator<Item = (u64, u64)> {
    let least = (size / 4).min(1024);
    let end = total.saturating_sub(TAIL_BLOCKS);
    (0..total.div_ceil(size))
        .map(move |i| (i * size, size.min(total - i * size)))
        .filter(move |&(s, l)| (s + l).min(end).saturating_sub(s.max(FIRST_DATA_BLOCK)) >= least)
}

impl<D: BlockDevice> Store<D> {
    pub(crate) fn group_size(&self) -> u64 {
        u64::from(self.label.block_group_blocks).max(1)
    }

    /// The part of `[start, start + len)` that is in the data region, as
    /// (start, end).
    pub(crate) fn space_of(&self, start: u64, len: u64) -> (u64, u64) {
        let from = start.max(FIRST_DATA_BLOCK);
        (
            from,
            start.saturating_add(len).min(self.data_end()).max(from),
        )
    }

    /// The groups that the volume must have: (start, length).
    pub(crate) fn expected_groups(&self) -> Vec<(u64, u64)> {
        if self.is_pool() {
            let chunks = self.all_chunks();
            chunks.iter().map(|c| (c.logical, c.len)).collect()
        } else {
            device_groups(self.committed.total_blocks, self.group_size()).collect()
        }
    }

    /// End of the space that belongs to groups.
    pub(super) fn space_end(&self) -> u64 {
        let last = device_groups(self.committed.total_blocks, self.group_size()).last();
        last.map_or(FIRST_DATA_BLOCK, |(s, l)| self.space_of(s, l).1)
    }

    /// A group as its item says, without its bits.
    pub(crate) fn decode_group(&self, key: &Key, v: &[u8]) -> Result<Group> {
        let g = GroupRef::parse_in(
            self.group_size(),
            self.committed.total_blocks,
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
        Ok(Group {
            start: key.objectid,
            len: key.offset,
            used: g.used(),
            kind: g.kind(),
            bitmap: g.bitmap_start(),
            valid: g.valid(),
            written: g.written(),
            crcs: g.crcs(),
            bits: Vec::new(),
            closed: false,
            stale: 0,
            last: 0,
        })
    }

    /// The same with its bits, as they are on the disk.
    pub(crate) fn group_on_disk(&self, key: &Key, v: &[u8]) -> Result<Group> {
        let mut g = self.decode_group(key, v)?;
        g.bits = self.read_bits(&g)?;
        g.closed = self.must_be_closed(&g);
        Ok(g)
    }

    /// What is wrong with a group read from the disk, besides its numbers.
    pub(crate) fn group_fault(&self, g: &Group) -> Option<&'static str> {
        let (from, to) = self.space_of(g.start, g.len);
        let kind = |b| match self.zones.kind_of(b) {
            KIND_META => GROUP_METADATA,
            KIND_DATA => GROUP_DATA,
            KIND_SYS => GROUP_SYSTEM,
            _ => GROUP_MIXED,
        };
        let (bitmap, n) = g.bitmaps(self.group_size());
        let place = if g.kind == GROUP_DATA {
            kind(bitmap) == GROUP_METADATA
        } else {
            from <= bitmap && bitmap + n <= to
        };
        let last = g.start + n / 2 * BITS;
        if g.has_lost_bits() {
            Some("a block of the bitmap cannot be read")
        } else if g.kind != kind(from) {
            Some("wrong kind")
        } else if !place {
            Some("the bitmaps lie in the wrong place")
        } else if g.find(g.start, from, false).is_some() || g.find(to, last, false).is_some() {
            Some("the bitmap shows blocks as free that do not exist")
        } else {
            None
        }
    }

    /// Blocks in use of a group whose bits were read, as these say.
    pub(crate) fn counted(&self, g: &Group) -> u64 {
        let (from, to) = self.space_of(g.start, g.len);
        g.count(from, to)
    }

    fn must_be_closed(&self, g: &Group) -> bool {
        g.has_lost_bits() || self.counted(g) != g.used || self.gives_old_end(g)
    }

    /// The bits show blocks of an old end as free (FORMAT 3.3).
    fn gives_old_end(&self, g: &Group) -> bool {
        let (from, to) = self.space_of(g.start, g.len);
        let mut runs = self.old_runs(from, to);
        runs.any(|(s, e)| g.find(s, e, false).is_some())
    }

    fn read_bits(&self, g: &Group) -> Result<Vec<Option<Bits>>> {
        let n = bitmap_blocks(self.group_size());
        let mut all = try_vec_with_capacity(n as usize)?;
        for i in 0..n {
            all.push(if g.written >> i & 1 == 0 {
                Some(self.unwritten_bits(g, i as usize)?)
            } else {
                self.read_bitmap(g.place(i, n), g.crcs[i as usize])?
            });
        }
        Ok(all)
    }

    /// The copy of a bitmap block that counts; `None` if it is good nowhere.
    fn read_bitmap(&self, block: u64, crc: u32) -> Result<Option<Bits>> {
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

    /// What a bitmap block that was never written stands for: only what can hold
    /// nothing, the bitmaps of the group, and the old ends of a volume that has grown.
    fn unwritten_bits(&self, g: &Group, i: usize) -> Result<Bits> {
        let mut b = try_boxed_zero_block()?;
        let from = g.start + i as u64 * BITS;
        let to = from + BITS;
        let (first, end) = self.space_of(g.start, g.len);
        let (own, n) = g.bitmaps(self.group_size());
        let fixed = [(from, first), (end, to), (own, own + n)];
        for (s, e) in fixed.into_iter().chain(self.old_runs(from, to)) {
            let (s, e) = (s.max(from), e.min(to));
            if s < e {
                change(&mut b, s - from, e - from, true);
            }
        }
        Ok(b)
    }

    /// Read the items of all groups, if that has not been done. One that cannot
    /// be used has no blocks to give.
    pub(super) fn load_groups(&mut self) -> Result<()> {
        if self.groups.is_some() {
            return Ok(());
        }
        let mut groups = BTreeMap::new();
        for (k, v) in self.range(GROUP_TREE, Key::MIN, Key::MAX, usize::MAX)? {
            if let Some(g) = but_no_mem(self.decode_group(&k, &v))? {
                groups.insert(g.start, g);
            }
        }
        // (One by one: `collect` sorts, with 4 KiB of the stack.)
        self.bitmap_places.clear();
        for g in groups.values() {
            self.bitmap_places.insert(g.bitmap, g.start);
        }
        self.groups = Some(groups);
        self.count_kinds();
        Ok(())
    }

    /// The item of a group.
    fn group_item(&self, key: &Key) -> Result<Vec<u8>> {
        let item = self.get_in(GROUP_TREE, self.own_root(GROUP_TREE)?, key)?;
        item.ok_or(NxfsError::Corrupted)
    }

    /// `kind_used` from the groups: the blocks of each kind that nobody can get.
    /// These are also the free ones in a closed group and all of one whose item
    /// cannot be used.
    pub(super) fn count_kinds(&mut self) {
        let Some(used) = self.kinds_in_use() else {
            return;
        };
        // (Also in a transaction: it can end without a commit, or change nothing.)
        self.kind_used = used;
        let Some(t) = self.txn.as_mut() else { return };
        // The groups know nothing of the running transaction but its new chunks.
        (t.kind_used, t.kind_pinned) = (used, [0; 5]);
        for g in self.groups.iter().flat_map(|g| g.values()) {
            let kind = self.zones.counts_as(g.start.max(FIRST_DATA_BLOCK));
            t.kind_used[kind] += overlap_len(&t.allocated, g.start, g.len);
            if !g.closed {
                let freed = overlap_len(&t.pinned, g.start, g.len);
                t.kind_used[kind] = t.kind_used[kind].saturating_sub(freed);
                t.kind_pinned[kind] += freed;
            }
        }
    }

    /// Between two transactions, the counters are those of the groups, and nobody but
    /// a deletion counts on members that are being removed.
    #[cfg(test)]
    pub(super) fn test_kinds_agree(&self) {
        if self.txn.is_some() || self.needs_remount {
            return;
        }
        if let Some(used) = self.kinds_in_use() {
            assert_eq!(self.kind_used, used, "blocks in use of each kind");
        }
        if let Some(p) = self.dev.pool() {
            assert!(p.test_is_settled(), "blocked chunks are not up to date");
        }
    }

    pub(super) fn kinds_in_use(&self) -> Option<PerKind> {
        let groups = self.groups.as_ref()?;
        let mut used: PerKind = [0; 5];
        let missing = self.expected_groups();
        let missing = missing.iter().filter(|(s, _)| !groups.contains_key(s));
        let known = groups
            .values()
            .map(|g| (g.start, g.len, (!g.closed).then_some(g.used)));
        for (start, len, n) in known.chain(missing.map(|&(s, l)| (s, l, None))) {
            let (from, to) = self.space_of(start, len);
            used[self.zones.counts_as(from)] += n.unwrap_or(u64::MAX).min(to - from);
        }
        Some(used)
    }

    /// The group that holds `block`.
    fn group_at(&self, block: u64) -> Option<&Group> {
        let (_, g) = self.groups.as_ref()?.range(..=block).next_back()?;
        (block < g.end()).then_some(g)
    }

    /// End of the extent `[start, start + len)`. `None`: there cannot be one, as it does
    /// not lie in one group (FORMAT 7.2).
    pub(crate) fn extent_end(&mut self, start: u64, len: u64) -> Result<Option<u64>> {
        self.load_groups()?;
        let end = self.run_end(start, len).ok();
        let group = self.group_at(start).map(Group::end);
        Ok(end.filter(|end| group.is_some_and(|g| *end <= g)))
    }

    /// The groups are read when a transaction begins and before the older slots are
    /// protected. What is called deep inside of these must not start another walk of a
    /// tree: the stack of a kernel thread has no room for that.
    fn need_groups(&self) -> Result<()> {
        debug_assert!(self.groups.is_some());
        self.groups.as_ref().map(|_| ()).ok_or(NxfsError::Invalid)
    }

    /// The group that holds `block`, with its bits (`need_groups`).
    pub(super) fn open_group(&mut self, block: u64) -> Result<&Group> {
        self.need_groups()?;
        let g = self.group_at(block).ok_or(NxfsError::Corrupted)?;
        let start = g.start;
        if g.bits.is_empty() {
            let len = g.len;
            let bits = self.read_group(start)?;
            let (from, to) = self.space_of(start, len);
            let kind = self.zones.counts_as(from);
            let mut g = Group {
                bits,
                ..self
                    .group_at(start)
                    .ok_or(NxfsError::Corrupted)?
                    .without_bits()
            };
            self.group_clock += 1;
            g.last = self.group_clock;
            g.closed = self.must_be_closed(&g);
            let groups = self.groups.as_mut().ok_or(NxfsError::Invalid)?;
            let place = groups.get_mut(&start).ok_or(NxfsError::Corrupted)?;
            *place = g;
            let g = place;
            if g.closed {
                // The running transaction has not touched the group: it would
                // have read the bits then.
                let lost = (to - from).saturating_sub(g.used);
                self.kind_used[kind] += lost;
                if let Some(t) = self.txn.as_mut() {
                    t.kind_used[kind] += lost;
                    if let Some(undo) = t.undo.as_mut() {
                        undo.lose_blocks(kind, lost);
                    }
                }
            }
        }
        self.group_at(start).ok_or(NxfsError::Corrupted)
    }

    /// The bits of a group, after others have made room for them.
    fn read_group(&mut self, start: u64) -> Result<Vec<Option<Bits>>> {
        self.drop_bitmaps(self.bitmap_bytes);
        let g = self.group_at(start).ok_or(NxfsError::Corrupted)?;
        match self.read_bits(g) {
            Err(NxfsError::NoMem) if self.drop_bitmaps(0) => {
                let g = self.group_at(start).ok_or(NxfsError::Corrupted)?;
                self.read_bits(g)
            }
            r => r,
        }
    }

    /// Heap bytes of the bitmaps in memory.
    pub(crate) fn bitmap_bytes(&self) -> usize {
        let groups = self.groups.iter().flatten();
        let blocks: usize = groups.map(|(_, g)| g.bits.iter().flatten().count()).sum();
        blocks * BLOCK
    }

    /// Drop bitmaps until those of one more group fit into `limit` bytes, first the ones
    /// that were not changed for the longest time. They are read again when they are
    /// needed. Whether any was dropped.
    ///
    /// Not those of a group that the running transaction or a repair has changed, or
    /// that is closed: they are not on the disk, or the disk has nothing better.
    fn drop_bitmaps(&mut self, limit: usize) -> bool {
        let one = bitmap_blocks(self.group_size()) as usize * BLOCK;
        let mut held = match limit {
            usize::MAX => return false,
            _ => self.bitmap_bytes(),
        };
        if self.held_before_rebuild.is_some() {
            return false;
        }
        let mut dropped = false;
        while held > 0 && held + one > limit {
            let in_txn = |g: &Group| {
                let changed = |s: &RangeSet| s.contains_any(g.start, g.end());
                let t = self.txn.as_ref();
                t.is_some_and(|t| changed(&t.allocated) || changed(&t.pinned))
            };
            let rests = |g: &&Group| !g.bits.is_empty() && !g.closed && g.stale == 0 && !in_txn(g);
            let groups = self.groups.iter().flatten().map(|(_, g)| g);
            let Some(start) = groups.filter(rests).min_by_key(|g| g.last).map(|g| g.start) else {
                break;
            };
            if let Some(g) = self.groups.as_mut().and_then(|m| m.get_mut(&start)) {
                held -= g.bits.len() * BLOCK;
                g.bits = Vec::new();
                dropped = true;
            }
        }
        dropped
    }

    /// A member that was away for a call that failed is back: bitmaps that could not be
    /// read without it are read again when they are needed. No transaction may be running.
    pub(crate) fn read_lost_again(&mut self) {
        for (_, g) in self.groups.iter_mut().flatten() {
            if g.has_lost_bits() {
                g.bits = Vec::new();
                g.closed = false;
            }
        }
        self.count_kinds();
        self.forget_full();
    }

    /// The space of the first group with something to give that has blocks in
    /// `[at, end)`, as (start, end).
    pub(super) fn next_group(
        &mut self,
        at: u64,
        end: u64,
        steps: &mut u32,
    ) -> Result<Option<(u64, u64)>> {
        self.need_groups()?;
        let mut at = at;
        while at < end {
            let next = |g: &Self| {
                let (_, g) = g.groups.as_ref()?.range(at..end).next()?;
                Some(g.start)
            };
            let Some(start) = self.group_at(at).map(|g| g.start).or_else(|| next(self)) else {
                break;
            };
            let g = self.group_at(start).ok_or(NxfsError::Corrupted)?;
            let (from, to) = self.space_of(g.start, g.len);
            let after = g.end();
            if !g.closed && g.used < to - from && !self.open_group(start)?.closed {
                return Ok(Some((from, to)));
            }
            *steps += 1;
            at = after;
        }
        Ok(None)
    }

    /// Whether the group of `block` is closed.
    pub(super) fn in_closed_group(&mut self, block: u64) -> Result<bool> {
        Ok(self.open_group(block)?.closed)
    }

    /// The groups: (start, length).
    pub fn block_groups(&mut self) -> Result<Vec<(u64, u64)>> {
        self.load_groups()?;
        let groups = self.groups.iter().flatten();
        Ok(groups.map(|(&s, g)| (s, g.len)).collect())
    }

    /// What is in use and has no extent item, but for the nodes of the volume's own trees:
    /// both copies of the bitmaps of all groups, and old ends (start, length).
    pub(crate) fn fixed_runs(&mut self) -> Result<Vec<(u64, u64)>> {
        self.load_groups()?;
        let size = self.group_size();
        let mut out = Vec::new();
        for (_, g) in self.groups.iter().flatten() {
            try_push(&mut out, g.bitmaps(size))?;
            let (from, to) = self.space_of(g.start, g.len);
            for (s, e) in self.old_runs(from, to) {
                try_push(&mut out, (s, e - s))?;
            }
        }
        Ok(out)
    }

    /// The bitmap blocks in `[from, to)` that count, with their CRCs.
    pub(crate) fn valid_bitmaps(&mut self, from: u64, to: u64) -> Result<Vec<(u64, u32)>> {
        self.load_groups()?;
        let size = self.group_size();
        let first = from.saturating_sub(2 * bitmap_blocks(size));
        let mut out = Vec::new();
        for (_, start) in self.bitmap_places.range(first..to.max(first)) {
            if let Some(g) = self.groups.as_ref().and_then(|m| m.get(start)) {
                out.extend(g.valid_bitmaps(size).filter(|x| (from..to).contains(&x.0)));
            }
        }
        sort::sort(&mut out);
        Ok(out)
    }

    /// The runs of blocks that the bitmaps of the last commit show as free:
    /// (start, length). None in a bitmap block that is lost.
    pub(crate) fn free_runs(&mut self) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        for (start, len) in self.block_groups()? {
            let (mut at, end) = self.space_of(start, len);
            let g = self.open_group(start)?;
            while let Some((s, e)) = g.free_run(at, end, u64::MAX) {
                try_push(&mut out, (s, e - s))?;
                at = e;
            }
        }
        Ok(out)
    }

    /// Add the parts of `[s, e)` to `out` that the bitmaps of the last commit
    /// show as free.
    pub(super) fn free_parts(&mut self, s: u64, e: u64, out: &mut RangeSet) -> Result<()> {
        let mut at = s;
        while let Some((from, to)) = self.next_group(at, e, &mut 0)? {
            at = at.max(from);
            let g = self.open_group(from)?;
            while let Some((a, b)) = g.free_run(at, to.min(e), u64::MAX) {
                out.insert(a, b - a);
                at = b;
            }
            at = to.max(g.end());
        }
        Ok(())
    }

    /// Whether the numbers of used blocks (groups, slot) are what the bitmaps
    /// say, and no bitmap block is lost.
    pub(crate) fn counters_agree(&mut self) -> Result<bool> {
        let mut used = 0u64;
        for (start, _) in self.block_groups()? {
            let g = self.open_group(start)?;
            if g.closed {
                return Ok(false);
            }
            used = used.saturating_add(g.used);
        }
        Ok(self.committed.total_used_blocks == used)
    }

    /// The groups that are closed: (start, length).
    pub(crate) fn closed_groups(&mut self) -> Result<Vec<(u64, u64)>> {
        let mut groups = self.block_groups()?;
        let mut open = BTreeSet::new();
        for &(start, _) in &groups {
            if !self.open_group(start)?.closed {
                open.insert(start);
            }
        }
        groups.retain(|(start, _)| !open.contains(start));
        Ok(groups)
    }

    /// What lost bitmap blocks stand for: (start, length).
    pub(crate) fn lost_runs(&mut self) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        for (start, _) in self.block_groups()? {
            let g = self.open_group(start)?;
            for i in (0..g.bits.len()).filter(|&i| g.bits[i].is_none()) {
                let (from, to) = g.blocks_of(i);
                try_push(&mut out, (from, to - from))?;
            }
        }
        Ok(out)
    }

    /// Make the item of a new group in the running transaction. Its bitmaps are
    /// at its start, or at `bitmap`, where the caller has allocated them.
    pub(super) fn make_group(
        &mut self,
        start: u64,
        len: u64,
        kind: u8,
        bitmap: Option<u64>,
    ) -> Result<()> {
        let (key, v, g) = self.blank_group(start, len, kind, bitmap)?;
        let kind = self.zones.counts_as(self.space_of(start, len).0);
        let used = g.used;
        self.bitmap_places.insert(g.bitmap, start);
        self.groups.get_or_insert_default().insert(start, g);
        let t = self.txn()?;
        t.used += used;
        t.kind_used[kind] += used;
        self.insert(GROUP_TREE, key, &v)
    }

    /// A new group without a written bitmap, and its item.
    pub(super) fn blank_group(
        &self,
        start: u64,
        len: u64,
        kind: u8,
        bitmap: Option<u64>,
    ) -> Result<(Key, Vec<u8>, Group)> {
        let (from, to) = self.space_of(start, len);
        let old: u64 = self.old_runs(from, to).map(|(s, e)| e - s).sum();
        let own = match bitmap {
            None => 2 * bitmap_blocks(self.group_size()),
            Some(_) => 0,
        };
        let place = bitmap.unwrap_or_else(|| self.place_of_bitmaps(from));
        if place + own > to && bitmap.is_none() {
            return Err(NxfsError::Invalid); // (a short group full of old ends)
        }
        let mut v = GroupRef::blank();
        GroupMut::over(&mut v)
            .map_err(|_| NxfsError::Invalid)?
            .set_used(own + old)
            .set_bitmap_start(place)
            .set_kind(kind);
        let key = Key::new(start, T_GROUP, len);
        let g = self.decode_group(&key, &v)?;
        Ok((key, v, g))
    }

    pub(super) fn has_group(&self, start: u64) -> bool {
        self.groups.iter().any(|m| m.contains_key(&start))
    }

    /// The volume had `old` blocks and has more now: the group at `start`, whose bits were
    /// read before, ends after `len` blocks. By how much its number of used blocks goes up.
    pub(super) fn lengthen_group(&mut self, start: u64, len: u64, old: u64) -> Result<u64> {
        let g = self.group_at(start).ok_or(NxfsError::Corrupted)?;
        let mut new = Group {
            len,
            bits: try_vec_with_capacity(g.bits.len())?,
            ..g.without_bits()
        };
        for (i, bits) in g.bits.iter().enumerate() {
            let from = start + i as u64 * BITS;
            // (The 17 blocks at the old end had the value 1 as the end of the volume.)
            let behind = old.clamp(from, from + BITS) - from;
            let mut now = self.unwritten_bits(&new, i)?;
            let bits = bits.as_ref().ok_or(NxfsError::Corrupted)?;
            if g.written >> i & 1 != 0 {
                change(&mut now, 0, behind, false);
                let mut before = try_boxed_zero_block()?;
                before.copy_from_slice(&bits[..]);
                change(&mut before, behind, BITS, false);
                now.iter_mut().zip(&before[..]).for_each(|(b, o)| *b |= o);
                if now != *bits {
                    new.stale |= 1 << i;
                }
            }
            new.bits.push(Some(now));
        }
        new.used = self.counted(&new);
        if new.stale == 0 {
            new.stale = 1; // for the number in the item
        }
        let more = new.used.checked_sub(g.used).ok_or(NxfsError::Corrupted)?;
        self.groups
            .as_mut()
            .ok_or(NxfsError::Invalid)?
            .insert(start, new);
        Ok(more)
    }

    /// Allocate both copies of the bitmaps of a group that cannot hold them
    /// itself.
    pub(super) fn alloc_bitmaps(&mut self) -> Result<u64> {
        let n = 2 * bitmap_blocks(self.group_size());
        let hint = self.txn()?.meta_cursor;
        Ok(self.alloc_run(n, n, hint)?.0)
    }

    /// Copy the nodes on the path to the item of each group in `groups` that is
    /// not in `done` yet: the commit is going to change it.
    #[inline(never)]
    pub(super) fn touch_groups(
        &mut self,
        groups: &BTreeSet<u64>,
        done: &mut BTreeSet<u64>,
    ) -> Result<bool> {
        let mut any = false;
        for &start in groups {
            if done.insert(start) {
                any = true;
                let len = self.group_at(start).ok_or(NxfsError::Corrupted)?.len;
                let key = Key::new(start, T_GROUP, len);
                let v = self.group_item(&key)?;
                self.insert(GROUP_TREE, key, &v)?;
            }
        }
        Ok(any)
    }

    /// The groups of the blocks `[start, start + len)`.
    pub(super) fn groups_of(
        &mut self,
        start: u64,
        len: u64,
        out: &mut BTreeSet<u64>,
    ) -> Result<()> {
        self.need_groups()?;
        let mut at = start;
        while at < start + len {
            let g = self.group_at(at).ok_or(NxfsError::Corrupted)?;
            out.insert(g.start);
            at = g.end();
        }
        Ok(())
    }

    /// The groups that the running transaction has changed so far.
    pub(super) fn changed_groups(&mut self) -> Result<BTreeSet<u64>> {
        let t = self.txn()?;
        let ranges: Vec<(u64, u64)> = t.allocated.iter().chain(t.pinned.iter()).collect();
        let mut out = BTreeSet::new();
        for (s, l) in ranges {
            self.groups_of(s, l, &mut out)?;
        }
        if self.held_before_rebuild.is_some() {
            let groups = self.groups.iter().flatten();
            out.extend(groups.filter(|(_, g)| g.stale != 0).map(|(&s, _)| s));
        }
        Ok(out)
    }

    /// Work out the new bitmaps and put them into the items, which are all in
    /// changed nodes already: this allocates nothing.
    #[inline(never)]
    pub(super) fn fold_groups(&mut self, touched: &BTreeSet<u64>) -> Result<()> {
        let mut folded = try_vec_with_capacity(touched.len())?;
        let mut uncounted = 0;
        for &start in touched {
            let len = self.open_group(start)?.len;
            let (new, n) = self.new_group(start)?;
            uncounted += n;
            let key = Key::new(start, T_GROUP, len);
            let mut v = self.group_item(&key)?;
            GroupMut::over(&mut v)
                .map_err(|_| NxfsError::Corrupted)?
                .set_used(new.used)
                .set_valid(new.valid)
                .set_written(new.written)
                .set_crcs(new.crcs);
            self.insert(GROUP_TREE, key, &v)?;
            folded.push(new);
        }
        let t = self.txn()?;
        if !t.pending_alloc.is_empty() || !t.pending_free.is_empty() {
            return Err(NxfsError::Invalid);
        }
        t.used += uncounted;
        t.folded = folded;
        Ok(())
    }

    /// What the running transaction makes of a group, and how many blocks it
    /// freed that were free already.
    fn new_group(&self, start: u64) -> Result<(NewGroup, u64)> {
        let g = self.group_at(start).ok_or(NxfsError::Corrupted)?;
        let t = self.txn.as_ref().ok_or(NxfsError::Invalid)?;
        let n = bitmap_blocks(self.group_size());
        let mut new = NewGroup {
            start,
            used: g.used,
            valid: g.valid,
            written: g.written,
            crcs: g.crcs,
            closed: g.closed,
            bits: Vec::new(),
        };
        let mut uncounted = 0;
        for (i, old) in g.bits.iter().enumerate() {
            let (from, to) = g.blocks_of(i);
            let Some(old) = old else {
                // Lost: only the number changes, until a repair.
                if t.allocated.contains_any(from, to) {
                    return Err(NxfsError::Corrupted);
                }
                let freed: u64 = parts(&t.pinned, from, to).map(|(s, e)| e - s).sum();
                new.used = new.used.saturating_sub(freed);
                continue;
            };
            let bit = 1u8 << i;
            let changed = t.allocated.contains_any(from, to) || t.pinned.contains_any(from, to);
            if !changed && g.stale & bit == 0 {
                continue;
            }
            let mut bits = try_boxed_zero_block()?;
            bits.copy_from_slice(&old[..]);
            for (s, e) in parts(&t.allocated, from, to) {
                // Never a block that was in use.
                if change(&mut bits, s - from, e - from, true) != e - s {
                    return Err(NxfsError::Corrupted);
                }
                new.used += e - s;
            }
            for (s, e) in parts(&t.pinned, from, to) {
                let freed = change(&mut bits, s - from, e - from, false);
                new.used = new.used.saturating_sub(freed);
                if freed != e - s {
                    // Damage: something had a block that was shown as free.
                    new.closed = true;
                    uncounted += e - s - freed;
                }
            }
            if g.stale & bit == 0 && bits == *old {
                continue;
            }
            if new.written & bit != 0 {
                new.valid ^= bit;
            }
            new.written |= bit;
            new.crcs[i] = crate::storage::crc32c(&bits[..]);
            let copy = u64::from(new.valid >> i & 1);
            try_push(&mut new.bits, (i, g.bitmap + copy * n + i as u64, bits))?;
        }
        Ok((new, uncounted))
    }

    /// Write the new bitmaps, each over the copy that does not count.
    pub(super) fn write_bitmaps(&mut self, folded: &[NewGroup]) -> Result<()> {
        for (_, block, bits) in folded.iter().flat_map(|g| &g.bits) {
            self.dev
                .write_in_place(*block, bits)
                .map_err(device_error)?;
        }
        Ok(())
    }

    /// The commit with these groups is durable.
    pub(super) fn groups_committed(&mut self, folded: Vec<NewGroup>) {
        let mut closed = false;
        let mut revoke_pin = false;
        for new in folded {
            let Some(g) = self.groups.as_mut().and_then(|m| m.get_mut(&new.start)) else {
                continue;
            };
            let prev_written = g.written;
            g.used = new.used;
            g.valid = new.valid;
            g.written = new.written;
            g.crcs = new.crcs;
            closed |= new.closed;
            g.closed = new.closed;
            g.stale = 0;
            self.group_clock += 1;
            g.last = self.group_clock;
            for (i, _, bits) in new.bits {
                if prev_written & (1u8 << i) != 0
                    && let Some(old) = g.bits[i].take()
                    && let Some(pin) = self.check_pin.as_deref_mut()
                    && !pin.save_bitmap(new.start, i, old)
                {
                    revoke_pin = true;
                }
                g.bits[i] = Some(bits);
            }
        }
        if revoke_pin {
            self.revoke_check_pin(check_pin::CheckAbort::NoMem);
        }
        if closed {
            self.count_kinds();
        }
    }

    /// Repair: these are the blocks in use. The groups in memory are made to say
    /// so, and those whose bitmaps say something else are written by the commit.
    /// The caller has kept the old ones (`unhold`).
    ///
    /// While the view is `incomplete`, more can be in use (REPAIR 3, step 2): a bit
    /// that is set stays, a number that does not fit is not corrected, and a lost
    /// bitmap block is made again only if everything else of its group is right.
    /// Otherwise the group stays closed, and the next repair asks again.
    pub(super) fn set_used_blocks(&mut self, used: &RangeSet, incomplete: bool) -> Result<()> {
        for (start, _) in self.block_groups()? {
            self.open_group(start)?;
            let g = self.group_at(start).ok_or(NxfsError::Corrupted)?;
            let mut new = g.clone();
            let mut exact = true;
            for i in 0..new.bits.len() {
                let (from, to) = g.blocks_of(i);
                let mut bits = self.unwritten_bits(g, i)?;
                for (s, e) in parts(used, from, to) {
                    change(&mut bits, s - from, e - from, true);
                }
                if let Some(old) = g.bits[i].as_ref().filter(|_| incomplete) {
                    exact &= *old == bits;
                    bits.iter_mut().zip(&old[..]).for_each(|(b, o)| *b |= o);
                }
                if g.bits[i].as_ref() != Some(&bits) {
                    new.stale |= 1 << i;
                    new.bits[i] = Some(bits);
                }
            }
            let (from, to) = self.space_of(g.start, g.len);
            let lost = g.has_lost_bits();
            if incomplete && lost && !(exact && self.counted(&new) == g.used) {
                for i in (0..g.bits.len()).filter(|&i| g.bits[i].is_none()) {
                    new.bits[i] = None;
                    new.stale &= !(1 << i);
                }
                let more = self.counted(&new) - self.counted(g);
                new.used = (g.used + more).min(to - from);
                new.closed = true;
            } else if incomplete && !lost && self.counted(g) != g.used {
                new.used = g.used.min(to - from);
                new.closed = new.used != self.counted(&new);
            } else {
                new.used = self.counted(&new);
                new.closed = false;
            }
            if new.used != g.used && new.stale == 0 {
                new.stale = 1; // for the number in the item
            }
            let groups = self.groups.as_mut().ok_or(NxfsError::Invalid)?;
            groups.insert(start, new);
        }
        Ok(())
    }

    /// Change groups and commit, as damage would. The groups are then read again.
    /// `f` returns by how much the number of all used blocks changes; the commit
    /// itself takes none of the blocks in `spare`.
    #[cfg(test)]
    fn test_damage(
        &mut self,
        spare: &[(u64, u64)],
        mut f: impl FnMut(&mut Group) -> i64,
    ) -> Result<()> {
        self.begin()?;
        for (start, _) in self.block_groups()? {
            self.open_group(start)?;
        }
        self.unhold(&RangeSet::default());
        let mut spared = Vec::new();
        for &(s, l) in spare {
            if self.deferred_all.first_overlap(s, s + l).is_none() {
                self.deferred_all.insert(s, l);
                spared.push((s, l));
            }
        }
        let groups = self.groups.as_mut().ok_or(NxfsError::Invalid)?;
        let more: i64 = groups.values_mut().map(&mut f).sum();
        let t = self.txn()?;
        t.used = t.used.saturating_add_signed(more);
        // (Not `commit`: that checks what is wrong now.)
        self.commit_running((1, 0))?;
        self.nc.get_mut().free_room();
        for (s, l) in spared {
            self.deferred_all.remove(s, l);
        }
        self.groups = None;
        self.load_groups()?;
        self.count_kinds();
        self.forget_full();
        Ok(())
    }

    /// Set the bits of the blocks in `runs` in the bitmaps on the disk, and keep
    /// the numbers of used blocks right.
    #[cfg(test)]
    pub(crate) fn test_mark(&mut self, runs: &[(u64, u64)], used: bool) -> Result<()> {
        let spare = if used { &[] } else { runs };
        self.test_damage(spare, |g| {
            let old = g.used;
            for &(start, len) in runs {
                for i in 0..g.bits.len() {
                    let (from, to) = g.blocks_of(i);
                    let (s, e) = (start.max(from), (start + len).min(to));
                    if let Some(bits) = g.bits[i].as_mut().filter(|_| s < e) {
                        let n = change(bits, s - from, e - from, used);
                        g.used = if used { g.used + n } else { g.used - n };
                        g.stale |= 1 << i;
                    }
                }
            }
            g.used as i64 - old as i64
        })
    }

    /// Give groups another number of used blocks: (start, number).
    #[cfg(test)]
    pub(crate) fn test_count(&mut self, numbers: &[(u64, u64)]) -> Result<()> {
        self.test_damage(&[], |g| {
            if let Some(&(_, used)) = numbers.iter().find(|x| x.0 == g.start) {
                g.used = used;
                g.stale |= 1;
            }
            0
        })
    }

    /// The numbers of used blocks in the items: (start, length, number).
    #[cfg(test)]
    pub(crate) fn test_counts(&mut self) -> Vec<(u64, u64, u64)> {
        self.load_groups().unwrap();
        let groups = self.groups.iter().flat_map(|m| m.values());
        groups.map(|g| (g.start, g.len, g.used)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_change_and_are_counted() {
        let mut b = Box::new([0u8; BLOCK]);
        assert_eq!(change(&mut b, 3, 200, true), 197);
        assert_eq!(change(&mut b, 0, 64, true), 3);
        assert_eq!(change(&mut b, 10, 11, false), 1);
        assert_eq!((b[0], b[1], b[24], b[25]), (0xFF, 0xFB, 0xFF, 0));
        assert_eq!(change(&mut b, BITS - 1, BITS, true), 1);
        assert_eq!(b[BLOCK - 1], 0x80);
        let g = Group {
            start: 1000,
            len: 2 * BITS,
            used: 0,
            kind: GROUP_MIXED,
            bitmap: 1000,
            valid: 0,
            written: 0,
            crcs: [0; 8],
            bits: alloc::vec![Some(b), None],
            closed: false,
            stale: 0,
            last: 0,
        };
        let end = g.end();
        assert_eq!(g.free_run(1000, end, u64::MAX), Some((1010, 1011)));
        assert_eq!(g.free_run(1011, end, 5), Some((1200, 1205)));
        let last = 1000 + BITS - 1;
        assert_eq!(g.free_run(1011, end, u64::MAX), Some((1200, last)));
        // (The lost one has nothing free.)
        assert_eq!(g.free_run(last, end, u64::MAX), None);
        assert_eq!(g.count(1000, end), 200 - 1 + 1 + BITS);
    }

    #[test]
    fn groups_of_a_device() {
        let all = |total, size| device_groups(total, size).collect::<Vec<_>>();
        assert_eq!(all(4096, 262_144), [(0, 4096)]);
        // 81 blocks of the first and the last piece hold no data.
        let g = 32_768;
        assert_eq!(all(2 * g, g), [(0, g), (g, g)]);
        assert_eq!(
            all(g + 1024 + TAIL_BLOCKS, g),
            [(0, g), (g, 1024 + TAIL_BLOCKS)]
        );
        assert_eq!(all(g + 1023 + TAIL_BLOCKS, g), [(0, g)]);
    }
}
