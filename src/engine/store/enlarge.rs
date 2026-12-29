// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Making a volume on a single device larger (FORMAT 3.3, "Growing a volume").

use super::*;
use crate::format::label::{LabelRef, copy_label};
use crate::format::records::{Records, Walk};
use crate::format::records_volume::{MAX_OLD_SIZES, OldSizes};
use crate::format::registry::{GROUP_MIXED, RECORD_GROWN};
use crate::format::slot::SlotRef;

/// Commits that must name the new size, each in both rings, before the old end goes.
const SLOTS_WITH_SIZE: usize = 2;

/// The old ends that `slot` names (record 3). `None`: the record is damaged.
pub(super) fn old_ends(slot: &SlotRef<'_>) -> Result<Option<Vec<u64>>> {
    let mut out = Vec::new();
    // (One of a later version: this one does not write, and does not know what it says.)
    let record = Walk::find(slot, RECORD_GROWN)?.filter(|r| r.version == 1);
    let Some(r) = record else {
        return Ok(Some(out));
    };
    let Ok(sizes) = OldSizes::parse(r.data) else {
        return Ok(None);
    };
    for n in sizes.ends(slot.total_blocks()) {
        try_push(&mut out, n)?;
    }
    Ok(Some(out))
}

impl<D: BlockDevice> Store<D> {
    /// The blocks before the old ends that lie in `[from, to)`: (start, end), ascending.
    /// Nobody uses them again.
    pub(crate) fn old_runs(&self, from: u64, to: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let mut at = from;
        self.old_ends.iter().filter_map(move |&n| {
            let (s, e) = ((n - TAIL_BLOCKS).max(at), n.min(to));
            at = at.max(e);
            (s < e).then_some((s, e))
        })
    }

    /// The first place from `from` on where the bitmaps of a new group can lie: not in an
    /// old end.
    pub(super) fn place_of_bitmaps(&self, from: u64) -> u64 {
        let n = 2 * bitmap_blocks(self.group_size());
        let mut at = from;
        while let Some((_, e)) = self.old_runs(at, at + n).last() {
            at = e;
        }
        at
    }

    /// Make the volume `total` blocks large; the device too, if it is smaller and can be.
    /// No transaction may be running.
    ///
    /// `Invalid`: the volume cannot have that size, or it has grown 32 times. If the call
    /// fails, the volume is as before, or nobody knows (`needs_remount`): the next mount
    /// finds one of the two sizes, and does what is missing.
    pub(crate) fn enlarge(&mut self, total: u64, time: (u64, u32)) -> Result<()> {
        self.may_write_slot(time)?;
        if self.is_pool() {
            return Err(NxfsError::NotSupported);
        }
        let old = self.committed.total_blocks;
        if total == old {
            return self.finish_growth();
        }
        if total < old.saturating_add(TAIL_BLOCKS) || total > MAX_TOTAL_BLOCKS {
            return Err(NxfsError::Invalid);
        }
        let records = self.records_with(old)?;
        if !self.groups_are_right()? {
            return Err(NxfsError::Corrupted);
        }
        if total > self.dev.total_blocks() {
            // (Most devices cannot, and that is no fault of theirs.)
            let made = self.dev.resize(total).map_err(device_error);
            made.map_err(|e| match e {
                NxfsError::NoMem | NxfsError::NoSpace => e,
                _ => NxfsError::Invalid,
            })?;
            if total > self.dev.total_blocks() {
                return Err(NxfsError::Invalid);
            }
        }
        self.write_new_end(total)?;
        self.revoke_check_pin(check_pin::CheckAbort::StateChanged);
        self.begin()?;
        let tgen = self.txn_gen();
        let before = (self.committed, self.old_ends.clone());
        // (Keeps the groups as they are, for the case that this fails.)
        self.unhold(&RangeSet::default());
        self.enter(Class::Giving, &Cost::NONE);
        self.growth = Some(records);
        let taken = self.take_new_space(total).and_then(|()| {
            match self.has_room(Class::Giving, &Cost::NONE) {
                true => Ok(()),
                false => Err(NxfsError::NoSpace),
            }
        });
        let done = match taken {
            Ok(()) => self.commit(time),
            Err(e) => {
                self.abort();
                Err(e)
            }
        };
        self.growth = None;
        if self.committed.generation < tgen {
            (self.committed, self.old_ends) = before;
            let groups = self.groups.iter().flatten();
            self.bitmap_places = groups.map(|(&s, g)| (g.first_bitmap(), s)).collect();
            self.count_kinds();
            self.forget_full();
        }
        done?;
        self.finish_growth()
    }

    /// The records of the next slot, with one more old size.
    fn records_with(&self, old: u64) -> Result<Records> {
        let slot = SlotRef::over(&self.slot_bytes[..])?;
        let mut records = Records::read(&slot)?;
        let mut sizes: Vec<u64> = match records.get(RECORD_GROWN) {
            Some(r) => OldSizes::parse(&r.data)?.iter().collect(),
            None => Vec::new(),
        };
        // (It is there already if a later version has made the volume smaller.)
        if let Err(i) = sizes.binary_search(&old) {
            sizes.insert(i, old);
        }
        if sizes.len() > MAX_OLD_SIZES {
            return Err(NxfsError::Invalid);
        }
        records.set(
            RECORD_GROWN,
            sizes.iter().flat_map(|n| n.to_le_bytes()).collect(),
        );
        let mut b = self.slot_bytes.clone();
        records.write(&mut b).map_err(|_| NxfsError::Invalid)?;
        Ok(records)
    }

    /// Steps 1 and 2: no old slot at the new end, then the label there. The volume does
    /// not have these blocks yet.
    fn write_new_end(&mut self, total: u64) -> Result<()> {
        let zero = try_boxed_zero_block()?;
        for b in total - TAIL_BLOCKS..total {
            self.write_raw(b, &zero)?;
        }
        self.dev.flush().map_err(device_error)?;
        let mut buf = try_boxed_zero_block()?;
        for from in label_blocks(self.committed.total_blocks) {
            if but_no_mem_dev(self.dev.read_block(from, &mut buf))?.is_none() {
                continue;
            }
            if let Ok(l) = LabelRef::parse(&buf, from)
                && Label::of(&l) == *self.label
            {
                let place = label_blocks(total)[2];
                let copy = copy_label(&l, place);
                self.write_raw(place, &copy)?;
                return self.dev.flush().map_err(device_error);
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// Step 3 in the running transaction: from here on the volume has the new size. First
    /// everything in memory, so that the nodes that change can lie in the new space: the
    /// volume may be full.
    fn take_new_space(&mut self, total: u64) -> Result<()> {
        let old = self.committed.total_blocks;
        let old_data = self.data_end();
        let mut longer = Vec::new();
        for (start, len) in self.block_groups()? {
            if start + len > old_data {
                // (Its bits as they are, before the size changes.)
                if self.open_group(start)?.is_closed() {
                    return Err(NxfsError::Corrupted);
                }
                try_push(&mut longer, (start, len))?;
            }
        }
        self.committed.total_blocks = total;
        let space = total - TAIL_BLOCKS - FIRST_DATA_BLOCK;
        let reserve = &mut self.committed.reserve_blocks;
        *reserve = reserve_for(space).max(*reserve);
        let i = self.old_ends.partition_point(|&n| n < old);
        self.old_ends.insert(i, old);
        let size = self.group_size();
        let mut used = 0;
        for &(start, _) in &longer {
            used += self.lengthen_group(start, size.min(total - start), old)?;
        }
        let mut new = Vec::new();
        for (start, len) in self.expected_groups() {
            if !self.has_group(start) {
                let (key, v, g) = self.blank_group(start, len, GROUP_MIXED, None)?;
                used += g.used;
                self.bitmap_places.insert(g.first_bitmap(), start);
                self.groups.get_or_insert_default().insert(start, g);
                try_push(&mut new, (key, v))?;
            }
        }
        self.txn()?.used += used;
        self.count_kinds();
        self.forget_full();
        for (start, len) in longer {
            let now = size.min(total - start);
            let key = |len| Key::new(start, T_GROUP, len);
            if len != now {
                let v = self
                    .get(GROUP_TREE, &key(len))?
                    .ok_or(NxfsError::Corrupted)?;
                self.delete(GROUP_TREE, &key(len))?;
                self.insert(GROUP_TREE, key(now), &v)?;
            }
        }
        for (key, v) in new {
            self.insert(GROUP_TREE, key, &v)?;
        }
        Ok(())
    }

    /// What remains after the commit that has made the volume larger, also after a crash:
    /// ring A needs two slots with the present size before anything is taken away at the
    /// old end. A commit is found at the new end only through a slot in ring A that names
    /// it, and one place can go bad. Then the old end becomes zeros, so that no old slot
    /// there is ever taken for a new one.
    pub(super) fn finish_growth(&mut self) -> Result<()> {
        if self.old_ends.is_empty() {
            return Ok(());
        }
        // (What a ring shows can be in a cache only. The newest slot is on the device: this
        // session has written it to both rings. So while an old end has something, that one
        // counts and no other.)
        let have = match self.old_ends_in_use()?.is_empty() {
            true => self.slots_with_size()?,
            false => 1,
        };
        for _ in have..SLOTS_WITH_SIZE {
            let mut slot = self.next_slot()?;
            slot.flags = self.committed.flags;
            self.write_slot(slot, None, Trees::Same)
                .map_err(|e| self.unknown_is_io(e))?;
        }
        let zero = try_boxed_zero_block()?;
        let mut buf = try_boxed_zero_block()?;
        let mut wrote = false;
        for i in 0..self.old_ends.len() {
            let n = self.old_ends[i];
            for b in n - TAIL_BLOCKS..n {
                let read = but_no_mem_dev(self.dev.read_block(b, &mut buf))?;
                if read.is_none() || buf != zero {
                    // (A place that takes no write is no reason to stop: a slot there
                    // counts only while ring A names this size.)
                    but_no_mem_dev(self.dev.write_block(b, &zero))?;
                    wrote = true;
                }
            }
        }
        if wrote {
            but_no_mem_dev(self.dev.flush())?;
        }
        Ok(())
    }

    /// How many slots with the present size are in both rings.
    fn slots_with_size(&self) -> Result<usize> {
        let mut buf = try_boxed_zero_block()?;
        let mut n = 0;
        for place in 0..RING_SLOTS {
            let mut ids = [None; 2];
            for (ring, id) in ids.iter_mut().enumerate() {
                if but_no_mem(self.read_ring(ring, place, &mut buf))?.is_some()
                    && let Ok(s) = SlotRef::parse(&buf, &self.label.volume_uuid, place)
                    && s.total_blocks() == self.committed.total_blocks
                {
                    *id = Some(s.commit_id());
                }
            }
            let at = slot_blocks(self.committed.total_blocks, place);
            let bad = at.iter().any(|b| self.bad_slot_places.contains(b));
            n += usize::from(ids[0].is_some() && ids[0] == ids[1] && !bad);
        }
        Ok(n)
    }

    /// Nobody knows the old ends: the record is damaged. (Also if there is another reason
    /// why this session does not write.)
    pub(crate) fn old_sizes_damaged(&self) -> bool {
        let slot = SlotRef::over(&self.slot_bytes[..]).ok();
        slot.is_some_and(|s| matches!(old_ends(&s), Ok(None)))
    }

    /// Old ends that hold something: a growth was cut off before its last step.
    pub(crate) fn old_ends_in_use(&self) -> Result<Vec<u64>> {
        let zero = try_boxed_zero_block()?;
        let mut buf = try_boxed_zero_block()?;
        let mut out = Vec::new();
        for &n in &self.old_ends {
            for b in n - TAIL_BLOCKS..n {
                let read = but_no_mem_dev(self.dev.read_block(b, &mut buf))?;
                if read.is_none() || buf != zero {
                    try_push(&mut out, n)?;
                    break;
                }
            }
        }
        Ok(out)
    }
}
