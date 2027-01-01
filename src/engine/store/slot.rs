// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Writing the commit slot and mending what is beside it (FORMAT 2, 3 and 8).

use super::*;
use crate::format::label::{LabelRef, move_label};
use crate::format::records::{Records, Walk};
use crate::format::slot::{SessionInput, SlotRef, seal_slot, session_id};

/// Most slots that are written after the one of a commit, until one is in both
/// rings (FORMAT 8, step 9).
const MORE_SLOTS: usize = 8;

/// What a new slot says about the trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trees {
    /// Trees, bitmaps, data, a feature or a record have changed.
    New,
    /// Only the slot itself.
    Same,
}

/// Write one block and flush. Whether it is there: if everything else was flushed
/// before, a flush that fails speaks of this block alone. (Most systems keep a write in
/// a cache, so that a bad place shows only at the flush.) `Err`: a lack of memory, which
/// says nothing about the place.
pub(in crate::engine) fn write_alone<D: BlockDevice>(
    dev: &mut D,
    block: u64,
    data: &[u8; BLOCK],
) -> core::result::Result<bool, i32> {
    let r = dev.write_block(block, data).and_then(|()| dev.flush());
    match r.noted() {
        Err(crate::storage::ENOMEM) => Err(crate::storage::ENOMEM),
        r => Ok(r.is_ok()),
    }
}

/// The flush after the two copies of a slot, `at`, has failed, and all before them was
/// flushed. Which one is bad (0 or 1), if it is one of them alone: the other one is on
/// the device then. `None`: nobody knows what was lost.
pub(in crate::engine) fn bad_copy<D: BlockDevice>(
    dev: &mut D,
    at: [u64; 2],
    slot: &[u8; BLOCK],
) -> Option<usize> {
    let first = write_alone(dev, at[0], slot).ok()?;
    let second = write_alone(dev, at[1], slot).ok()?;
    (first != second).then_some(usize::from(first))
}

/// Place `i` of a ring cannot be read, and takes no write either. The generation of the
/// slot that can stand there, if that is one after `newest`, the commit that counts: of a
/// commit that was cut off, and of which nobody was told. Otherwise 0.
///
/// The place may be read again some day. By then the blocks of that commit have been
/// used again. So the trees that count get slots up to a newer one before anything else
/// is written.
pub(in crate::engine) fn may_come_back(newest: u64, i: u64) -> u64 {
    let ahead = (i + RING_SLOTS - newest % RING_SLOTS) % RING_SLOTS;
    match (1..=MORE_SLOTS as u64 + 1).contains(&ahead) {
        true => newest.saturating_add(ahead),
        false => 0,
    }
}

impl<D: BlockDevice> Store<D> {
    /// What identifies the trees of the last commit (FORMAT 3.1).
    fn effective_trees_id(&self) -> u64 {
        match self.committed.trees_id {
            0 => self.commit_id,
            t => t,
        }
    }

    /// The commit slot of the last commit as it stands on the device.
    #[cfg(test)]
    pub(crate) fn slot_bytes(&self) -> &[u8; BLOCK] {
        &self.slot_bytes
    }

    pub(crate) fn commit_id(&self) -> u64 {
        self.commit_id
    }

    pub(crate) fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Places of a ring that could not be written in this session.
    pub fn bad_slot_places(&self) -> &[u64] {
        &self.bad_slot_places
    }

    /// A session that can write begins: its commits must differ from those of
    /// every other session that starts from the same commit (FORMAT 3.1).
    pub(crate) fn start_session(&mut self, time: (u64, u32), extra: &[u8]) {
        let own = self.label.device_uuid;
        let uuids = self
            .dev
            .pool()
            .map_or_else(|| alloc::vec![own], |p| p.device_uuids());
        self.session_id = session_id(&SessionInput {
            commit_id: self.commit_id,
            public_uuid: self.committed.public_uuid,
            device_uuids: &uuids,
            seconds: time.0 as i64,
            nanos: time.1,
            extra,
        });
    }

    /// The numbers of the last slot.
    pub(crate) fn last_commit(&self) -> CommitIds {
        CommitIds {
            generation: self.committed.generation,
            id: self.commit_id,
            parent: self.committed.parent_id,
            trees: self.effective_trees_id(),
            parent_trees: self.committed.parent_trees_id,
        }
    }

    /// The slot after the last one, with the same trees.
    pub(super) fn next_slot(&self) -> Result<CommitSlot> {
        let mut slot = self.committed;
        slot.generation = self.generation_after(slot.generation)?;
        slot.flags &= !SLOT_CLEAN;
        slot.mount_count = self.session_mount_count.max(slot.mount_count);
        Ok(slot)
    }

    /// Put the bytes of `slot` into the scratch block: those of the last slot, so
    /// that everything this version does not know stays (COMPATIBILITY 4.3), with
    /// its fields. `records`: others than there. `Invalid` if they have no room.
    fn build_slot(&mut self, slot: &CommitSlot, records: Option<&Records>) -> Result<()> {
        if records.is_none() && !self.is_pool() {
            // (An ordinary commit: without any memory.)
            let b = self.nc.get_mut().scratch();
            b.copy_from_slice(&self.slot_bytes[..]);
            slot.put(b);
            if slot.put_uses(b) {
                seal_slot(b);
                return Ok(());
            }
        }
        let mut now = match records {
            Some(r) => r.clone(),
            None => Records::read(&SlotRef::over(&self.slot_bytes[..])?)?,
        };
        let mut changed = slot.count_uses(&mut now)? || records.is_some();
        let last = self.last_commit();
        if let Some(p) = self.dev.pool_mut() {
            p.next_records(&last, &mut now)?;
            changed = true;
        }
        let b = self.nc.get_mut().scratch();
        b.copy_from_slice(&self.slot_bytes[..]);
        slot.put(b);
        if changed {
            now.write(b).map_err(|_| NxfsError::Invalid)?;
        }
        seal_slot(b);
        Ok(())
    }

    /// Write `slot`, the next one, to both rings and flush (FORMAT 8, step 9).
    ///
    /// It is done only if one slot is in both rings: if one of the two places
    /// cannot be written, the next slot is tried, with the same trees. After an
    /// error nothing was written, but if `needs_remount` is set: then nobody knows whether
    /// the commit is on the device, and writes are refused until the next mount. `NoMem`
    /// then says that only memory was missing, so a mount can be done again
    /// (`start_writing`).
    pub(super) fn write_slot(
        &mut self,
        mut slot: CommitSlot,
        records: Option<&Records>,
        trees: Trees,
    ) -> Result<()> {
        slot.session_id = self.session_id;
        slot.parent_id = self.commit_id;
        slot.parent_trees_id = self.effective_trees_id();
        slot.trees_id = match trees {
            Trees::New => 0,
            Trees::Same => slot.parent_trees_id,
        };
        self.build_slot(&slot, records)?;
        if self.is_pool() {
            return self.write_pool_slot(slot);
        }
        let mut error = NxfsError::Io;
        for round in 0..=MORE_SLOTS {
            let at = slot_blocks(slot.total_blocks, slot.generation);
            let mut written = [false; 2];
            let mut refused = false;
            for (b, written) in at.into_iter().zip(&mut written) {
                let r = self.dev.write_block(b, self.nc.get_mut().scratch());
                match but_no_mem_dev(r) {
                    Ok(Some(())) => *written = true,
                    Ok(None) => {
                        refused = true;
                        self.note_bad_place(b);
                    }
                    Err(e) => error = e,
                }
            }
            if written == [false; 2] {
                // (What a device refuses can be there in part.)
                if round == 0 && !refused {
                    return Err(error);
                }
                break;
            }
            if let Err(e) = self.dev.flush().noted().map_err(device_error) {
                error = e;
                let ask = written == [true; 2] && e != NxfsError::NoMem;
                let slot = self.nc.get_mut().scratch();
                let Some(bad) = ask.then(|| bad_copy(&mut self.dev, at, slot)).flatten() else {
                    break;
                };
                written[bad] = false;
                self.note_bad_place(at[bad]);
            }
            // (Also with one copy only: this commit may be the one that is found.)
            self.slot_is_written(slot)?;
            if written == [true; 2] {
                return Ok(());
            }
            if let Err(e) = self.build_same(&mut slot) {
                error = e;
                break;
            }
        }
        self.needs_remount = true;
        Err(match error {
            NxfsError::NoMem => error,
            _ => NxfsError::Io,
        })
    }

    /// The scratch block is the last commit now.
    fn slot_is_written(&mut self, slot: CommitSlot) -> Result<()> {
        self.slot_bytes
            .copy_from_slice(&self.nc.get_mut().scratch()[..]);
        self.committed = slot;
        self.commit_id = SlotRef::over(&self.slot_bytes[..])?.commit_id();
        Ok(())
    }

    /// Make `slot` the one after the last, with the same trees, and build it.
    fn build_same(&mut self, slot: &mut CommitSlot) -> Result<()> {
        slot.generation = self.generation_after(slot.generation)?;
        slot.parent_id = self.commit_id;
        slot.parent_trees_id = self.effective_trees_id();
        slot.trees_id = slot.parent_trees_id;
        self.build_slot(slot, None)
    }

    /// The same for a pool (POOLS 4): another slot follows until one is on every
    /// member that it calls current. (The pool gives up a member that takes none, so
    /// this ends.)
    fn write_pool_slot(&mut self, mut slot: CommitSlot) -> Result<()> {
        loop {
            let (nc, dev) = (&mut self.nc, &mut self.dev);
            let put = dev
                .pool_mut()
                .map(|p| p.put_slot(nc.get_mut().scratch()))
                .ok_or(NxfsError::Invalid)?;
            if matches!(put, SlotPut::Done | SlotPut::Again) {
                self.slot_is_written(slot)?;
            }
            let error = match put {
                SlotPut::Done => return Ok(()),
                SlotPut::Again => match self.build_same(&mut slot) {
                    Ok(()) => continue,
                    Err(e) => e,
                },
                SlotPut::NoMemory => NxfsError::NoMem,
                SlotPut::Lost => NxfsError::Io,
            };
            self.needs_remount = true;
            return Err(match error {
                NxfsError::NoMem => error,
                _ => NxfsError::Io,
            });
        }
    }

    /// A slot that says nothing new about the volume, but something about members
    /// (POOLS 2).
    pub(crate) fn commit_members(&mut self) -> Result<()> {
        let mut slot = self.next_slot()?;
        // (It was closed cleanly, but this session goes on.)
        slot.flags = self.committed.flags & !SLOT_CLEAN;
        let r = self.write_slot(slot, None, Trees::Same);
        self.refresh_blocked();
        r.map_err(|e| self.unknown_is_io(e))
    }

    /// Write a slot if a member has left since the last one.
    pub(crate) fn settle_members(&mut self) -> Result<()> {
        if self.dev.pool().is_some_and(|p| p.wants_slot()) {
            self.commit_members()?;
        }
        Ok(())
    }

    /// `NoMem` of a commit says that the same can be tried again: not if nobody knows
    /// whether it was done.
    pub(super) fn unknown_is_io(&self, e: NxfsError) -> NxfsError {
        match self.needs_remount && !self.starting {
            true => NxfsError::Io,
            false => e,
        }
    }

    fn note_bad_place(&mut self, block: u64) {
        if !self.bad_slot_places.contains(&block) {
            // (Two rings have 32 places. Without memory it is not reported.)
            let _ = try_push(&mut self.bad_slot_places, block);
        }
    }

    /// What the slot has in record `tag`.
    pub(crate) fn record(&self, tag: u16) -> Option<Vec<u8>> {
        let slot = SlotRef::over(&self.slot_bytes[..]).ok()?;
        try_vec_from_slice(Walk::find(&slot, tag).ok()??.data).ok()
    }

    /// A commit that changes only fields and records of the slot.
    pub(crate) fn commit_records(
        &mut self,
        time: (u64, u32),
        change: impl FnOnce(&mut CommitSlot, &mut Records) -> Result<()>,
    ) -> Result<()> {
        self.may_write_slot(time)?;
        let mut slot = self.next_slot()?;
        let mut records = Records::read(&SlotRef::over(&self.slot_bytes[..])?)?;
        change(&mut slot, &mut records)?;
        (slot.commit_time_sec, slot.commit_time_nsec) = time;
        self.write_slot(slot, Some(&records), Trees::New)
            .map_err(|e| self.unknown_is_io(e))?;
        self.release_deferred_upto(self.committed.generation);
        Ok(())
    }

    pub(super) fn may_write_slot(&self, time: (u64, u32)) -> Result<()> {
        if self.read_only {
            return Err(NxfsError::ReadOnly);
        }
        if self.needs_remount {
            return Err(NxfsError::Io);
        }
        if self.txn.is_some() || time.1 >= 1_000_000_000 {
            return Err(NxfsError::Invalid);
        }
        Ok(())
    }

    /// Record a clean unmount: a new commit slot with the same trees and the clean
    /// flag. No transaction may be running.
    pub fn mark_clean(&mut self, time: (u64, u32)) -> Result<()> {
        match self.may_write_slot(time) {
            Err(NxfsError::ReadOnly) => return Ok(()),
            r => r?,
        }
        let mut slot = self.next_slot()?;
        slot.flags |= SLOT_CLEAN;
        if slot.flags & SLOT_WORK != 0 && !self.has_unfinished_work()? {
            slot.flags &= !SLOT_WORK;
        }
        (slot.commit_time_sec, slot.commit_time_nsec) = time;
        self.write_slot(slot, None, Trees::Same)
            .map_err(|e| self.unknown_is_io(e))?;
        // End of the session: the deferred record does not survive it.
        // The held blocks are free on disk already; they are not discarded
        // now, so the older slots stay readable after a clean unmount
        // (the next free of a reused block discards it).
        self.forget_deferred();
        Ok(())
    }

    /// Whether a subvolume may have unfinished work (FORMAT 7.5). What cannot be
    /// read may have some.
    fn has_unfinished_work(&mut self) -> Result<bool> {
        let mut from = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
        loop {
            let Some(next) = but_no_mem(self.seek_ge_shared(ROOT_TREE, &from))? else {
                return Ok(true);
            };
            let Some((k, v)) = next else {
                return Ok(false);
            };
            if feature_use(ROOT_TREE, &k, &v).work {
                return Ok(true);
            }
            let Some(after) = next_key(k) else {
                return Ok(false);
            };
            from = after;
        }
    }

    /// Before the first commit of a session: write the newest slot again, mend the
    /// copies of slots and labels, and hold the blocks that the older slots need.
    /// Without enough memory nothing is decided: `NoMem`, and the same can be done
    /// again (each of these writes puts there what is there). Without the groups no change
    /// is possible and the blocks of the older slots cannot be held: that is an error
    /// before anything is written.
    #[inline(never)]
    pub(super) fn start_writing(&mut self) -> Result<()> {
        self.load_groups()?;
        let r = if self.is_pool() {
            let r = self.start_pool();
            self.refresh_blocked();
            r
        } else {
            self.renew_slot()
                .and_then(|()| self.heal_slot_copies())
                .and_then(|()| self.heal_labels())
                .and_then(|()| self.finish_growth())
        };
        match r {
            Ok(()) => self.protect_older_slots(),
            Err(NxfsError::NoMem) => Err(NxfsError::NoMem),
            Err(_) => {
                // Nothing is written any more, so no block has to be held.
                self.not_renewed();
                Ok(())
            }
        }
    }

    /// The same for a pool (POOLS 4, "First of all" and "The fence").
    fn start_pool(&mut self) -> Result<()> {
        self.starting = true;
        let r = self.start_members();
        self.starting = false;
        r
    }

    fn start_members(&mut self) -> Result<()> {
        let p = self.dev.pool_mut().ok_or(NxfsError::Invalid)?;
        let again = p.begin()?;
        // (Before the next slot: that one can go to a place whose other copy is bad.)
        let hidden = p.mend()?;
        if again {
            self.commit_members()?;
        }
        while self.committed.generation <= hidden {
            self.commit_members()?;
        }
        self.settle_members()?;
        self.start_rebuilds()?;
        if !self.dev.pool().is_some_and(|p| p.metadata_writable(false)) {
            self.force_read_only(WhyReadOnly::MembersMissing);
        }
        Ok(())
    }

    /// The members that are here and behind get every new block from now on (POOLS 8,
    /// steps 1 to 3).
    pub(crate) fn start_rebuilds(&mut self) -> Result<()> {
        const TRIES: usize = 8;
        while let Some(m) = self.dev.pool().and_then(|p| p.behind()) {
            let mut works = false;
            for _ in 0..TRIES {
                let p = self.dev.pool_mut().ok_or(NxfsError::Invalid)?;
                p.begin_rebuild(m);
                self.commit_members()?;
                let first = self.slot_bytes.clone();
                let id = self.commit_id;
                let p = self.dev.pool_mut().ok_or(NxfsError::Invalid)?;
                p.name_slot(m, id);
                self.commit_members()?;
                let p = self.dev.pool_mut().ok_or(NxfsError::Invalid)?;
                works = p.first_slot(m, &first)?;
                if works {
                    break;
                }
            }
            if !works {
                let p = self.dev.pool_mut().ok_or(NxfsError::Invalid)?;
                p.cannot_rebuild(m);
            }
        }
        Ok(())
    }

    /// A commit that changes only the device tree. If there is no room for it where
    /// all members are, it goes where it can be read (POOLS 7).
    pub(crate) fn change_device_tree(
        &mut self,
        time: (u64, u32),
        change: &dyn Fn(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let mut done = Err(NxfsError::NoSpace);
        for anywhere in [false, true] {
            if let Some(p) = self.dev.pool_mut().filter(|_| anywhere) {
                p.device_tree_only(true);
            }
            done = self.begin().and_then(|()| {
                change(self)?;
                self.commit(time)
            });
            if done.is_err() && self.txn.is_some() {
                self.abort();
            }
            if let Some(p) = self.dev.pool_mut().filter(|_| anywhere) {
                p.device_tree_only(false);
            }
            self.refresh_blocked();
            if done != Err(NxfsError::NoSpace) {
                break;
            }
        }
        done
    }

    /// What the mount has read may be in a cache only: the session before was
    /// killed before its last flush, or that flush failed (the system then takes
    /// the pages for written, and a flush alone does nothing). `fsync` without a
    /// new commit would report it as durable. So the slot is written again, one
    /// copy after the other: first a damaged one, for a power cut can make the
    /// sector unreadable that is being written. What else is in the cache comes before
    /// them: if that fails, nothing can be relied on.
    fn renew_slot(&mut self) -> Result<()> {
        self.dev.flush().map_err(device_error)?;
        let at = slot_blocks(self.committed.total_blocks, self.committed.generation);
        let read = self.dev.read_block(at[0], self.nc.get_mut().scratch());
        let first = but_no_mem_dev(read)?
            .is_some_and(|()| self.nc.get_mut().scratch()[..] == self.slot_bytes[..]);
        let mut written = 0;
        for copy in if first { [1, 0] } else { [0, 1] } {
            if write_alone(&mut self.dev, at[copy], &self.slot_bytes).map_err(device_error)? {
                written += 1;
            } else {
                self.note_bad_place(at[copy]);
            }
        }
        match written {
            2 => Ok(()),
            0 => Err(NxfsError::Io),
            // It must be in both rings before anything is reported as durable.
            _ => {
                let mut slot = self.next_slot()?;
                slot.flags = self.committed.flags;
                self.write_slot(slot, None, Trees::Same)
            }
        }
    }

    /// Write each slot copy that cannot be read again, with what the other one has.
    ///
    /// A power cut can have made it unreadable while a commit wrote it. That commit was
    /// never reported as done, or the other copy would have it. If a cut in the next
    /// commit does the same to the other copy, nobody can tell that from a newer slot
    /// that was lost, and every mount is read-only (`open`).
    #[inline(never)]
    fn heal_slot_copies(&mut self) -> Result<()> {
        let mut buf = try_boxed_zero_block()?;
        let newest = self.committed.generation;
        let mut hidden = 0;
        for i in 0..RING_SLOTS {
            let at = slot_blocks(self.committed.total_blocks, i);
            let mut good = [false; 2];
            for (b, good) in at.into_iter().zip(&mut good) {
                *good = but_no_mem_dev(self.dev.read_block(b, &mut buf))?.is_some();
            }
            let bad = match good {
                [false, true] => at[0],
                [true, false] => {
                    self.dev.read_block(at[0], &mut buf).map_err(device_error)?;
                    at[1]
                }
                _ => continue,
            };
            if !write_alone(&mut self.dev, bad, &buf).map_err(device_error)? {
                hidden = hidden.max(may_come_back(newest, i));
            }
        }
        while self.committed.generation <= hidden {
            let mut slot = self.next_slot()?;
            slot.flags = self.committed.flags;
            self.write_slot(slot, None, Trees::Same)?;
        }
        Ok(())
    }

    /// Make bad copies of the label again from a good one (FORMAT 2). Copies that
    /// are good but say something else stay as they are: `check` reports them.
    #[inline(never)]
    fn heal_labels(&mut self) -> Result<()> {
        let mut buf = try_boxed_zero_block()?;
        let places = label_blocks(self.committed.total_blocks);
        let mut good = None;
        let mut bad = [false; 3];
        for (&b, bad) in places.iter().zip(&mut bad) {
            let read = but_no_mem_dev(self.dev.read_block(b, &mut buf))?.is_some();
            match LabelRef::parse(&buf, b) {
                Ok(l) if read => {
                    if good.is_none() && Label::of(&l) == *self.label {
                        good = Some(b);
                    }
                }
                // (One of a later version is not bad.)
                Err(crate::format::FormatError::Unsupported { .. }) if read => {}
                _ => *bad = true,
            }
        }
        let Some(from) = good.filter(|_| bad.contains(&true)) else {
            return Ok(());
        };
        for (&b, _) in places.iter().zip(&bad).filter(|(_, bad)| **bad) {
            self.dev.read_block(from, &mut buf).map_err(device_error)?;
            LabelRef::parse(&buf, from)?;
            // (In `buf` itself: two more blocks are too much for the stack of a kernel.)
            move_label(&mut buf, b);
            self.mend(b, &buf)?;
        }
        Ok(())
    }

    /// Write one copy again and flush. That the place cannot be written is no
    /// reason to stop: there is another copy, and a commit looks after itself.
    fn mend(&mut self, block: u64, bytes: &[u8; BLOCK]) -> Result<()> {
        let r = write_alone(&mut self.dev, block, bytes);
        r.map(|_| ()).map_err(device_error)
    }

    /// Rings of slots that belong to this volume: two on each device.
    pub(super) fn rings(&self) -> usize {
        self.dev.pool().map_or(2, |p| p.rings())
    }

    /// Place `place` of one of them.
    pub(super) fn read_ring(&self, ring: usize, place: u64, buf: &mut [u8; BLOCK]) -> Result<()> {
        let r = match self.dev.pool() {
            Some(p) => p.read_ring(ring, place, buf),
            None => {
                let at = slot_blocks(self.committed.total_blocks, place);
                self.dev.read_block(at[ring % 2], buf)
            }
        };
        r.map_err(device_error)
    }

    /// Slots older than the mounted generation (for the report of `check`).
    #[inline(never)]
    pub fn older_slot_generations(&self) -> Vec<u64> {
        let mut gens = Vec::new();
        let Ok(mut buf) = try_boxed_zero_block() else {
            return gens;
        };
        for i in 0..RING_SLOTS {
            for ring in 0..self.rings() {
                if self.read_ring(ring, i, &mut buf).is_ok()
                    && let Ok(s) = SlotRef::parse(&buf, &self.label.volume_uuid, i)
                    && s.generation() < self.committed.generation
                {
                    gens.push(s.generation());
                }
            }
        }
        sort::sort(&mut gens);
        gens.dedup();
        gens
    }

    /// Whether a device holds two good copies of slot `generation` that differ. A
    /// commit writes the same slot twice, so a crash cannot leave this. (One copy
    /// that is torn, or still an older slot, is normal.)
    #[inline(never)]
    pub(crate) fn slot_copies_differ(&self, generation: u64) -> bool {
        // (The check says itself that memory was short.)
        let Ok(mut buf) = try_boxed_zero_block() else {
            return false;
        };
        let place = generation % RING_SLOTS;
        for device in 0..self.rings() / 2 {
            let mut first = None;
            for ring in [2 * device, 2 * device + 1] {
                if self.read_ring(ring, place, &mut buf).is_err() {
                    continue;
                }
                if let Ok(s) = SlotRef::parse(&buf, &self.label.volume_uuid, place)
                    && s.generation() == generation
                    && *first.get_or_insert(s.commit_id()) != s.commit_id()
                {
                    return true;
                }
            }
        }
        false
    }

    /// Whether the newest commit is that of a clean unmount and is in only one of the
    /// two rings, although the other place can be read. This is damage: such a commit
    /// is reported only when both are on the disk (FORMAT 8, step 9). Always `false` for
    /// a pool: there a commit counts when enough members have it (POOLS 4).
    #[inline(never)]
    pub(crate) fn slot_copy_lost(&self) -> bool {
        if self.dev.pool().is_some() || self.committed.flags & SLOT_CLEAN == 0 {
            return false;
        }
        let generation = self.committed.generation;
        let Ok(mut buf) = try_boxed_zero_block() else {
            return false;
        };
        let place = generation % RING_SLOTS;
        let mut there = [None; 2];
        for (ring, there) in there.iter_mut().enumerate() {
            *there = self.read_ring(ring, place, &mut buf).ok().map(|()| {
                SlotRef::parse(&buf, &self.label.volume_uuid, place)
                    .is_ok_and(|s| s.generation() == generation)
            });
        }
        matches!(there, [Some(a), Some(b)] if a != b)
    }

    /// A copy of `block` is on a pool member that is missing or being rebuilt.
    pub(crate) fn copies_missing(&self, block: u64) -> bool {
        self.dev.copies_missing(block)
    }

    /// The last node that could not be read since this was asked last, and
    /// why, if that is not damage (`NodeCache::unread`).
    pub(crate) fn take_unread(&self) -> Option<(u64, NxfsError)> {
        self.nc.with(|c| c.unread.take())
    }

    /// Whether the newest commit at mount time recorded a clean unmount.
    pub fn was_clean(&self) -> bool {
        self.was_clean
    }
}

/// What an item adds to the numbers in the slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FeatureUse {
    pub(super) lz4: bool,
    pub(super) encrypted: bool,
    /// A subvolume with unfinished work: `SLOT_WORK`.
    pub(super) work: bool,
}

pub(super) fn feature_use(tree: u64, k: &Key, v: &[u8]) -> FeatureUse {
    use super::super::fs::{SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SUBVOL_RECEIVING, SUBVOL_WORK};
    use crate::format::items::extent::ExtentRef;
    let mut u = FeatureUse::default();
    match (tree, k.ty) {
        (EXTENT_TREE, T_EXTENT) => {
            u.lz4 = ExtentRef::over(v).is_ok_and(|e| e.flags() & EXT_LZ4 != 0);
        }
        (ROOT_TREE, T_SUBVOL) => {
            if let Ok(s) = SubvolRef::over(v) {
                u.encrypted = s.flags() & SUBVOL_F_ENCRYPTED != 0;
                u.work = s.flags() & (SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_WORK) != 0;
            }
        }
        _ => {}
    }
    u
}
