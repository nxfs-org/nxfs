// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Commit slots in a pool (POOLS 2 and 4).

use super::*;
use crate::engine::store::{bad_copy, may_come_back, write_alone};
use crate::format::label::{LabelRef, copy_label};
use crate::format::records::{Records, set_feature_use};
use crate::format::records_pool::{MEMBER_REMOVING, member_mut, set_system_chunk};
use crate::format::registry::{
    MEMBER_BEHIND, MEMBER_CURRENT, POOL_FEATURE, RAIDZ_FEATURE, RECORD_FEATURES, RECORD_MEMBERS,
    RECORD_SYSTEM_CHUNKS,
};
use crate::format::slot::SlotRef;
use alloc::string::String;

/// So many slots in a row may a member not take completely.
const MOST_REFUSED: u8 = 8;
/// After so many slots without one that everybody has, somebody has to go.
const MOST_SLOTS: u8 = 16;

/// How much of a slot is on a member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    Whole,
    /// In one ring. The error of the other one.
    Half(i32),
    /// In none, or nobody knows. The error of the device.
    None(i32),
}

impl<D> Member<D> {
    /// Its record for the slot after `last`: what the session has done to it.
    fn bring_up_to_date(&mut self, last: &CommitIds) {
        // As long as the device can have that slot as its newest one.
        let cursor_slot = self.known.cursor_slot;
        match (self.current, self.is_online()) {
            (true, false) => {
                self.current = false;
                self.joining = false;
                self.cursor = 0;
                (self.base_gen, self.known) = if self.unknown {
                    let given_up = self.newest;
                    (
                        0,
                        Known {
                            given_up,
                            ..Known::default()
                        },
                    )
                } else {
                    let known = Known {
                        base_id: last.id,
                        base_parent: last.parent,
                        base_trees: last.trees,
                        base_parent_trees: last.parent_trees,
                        ..Known::default()
                    };
                    (last.generation, known)
                };
                self.known.cursor_slot = cursor_slot;
            }
            (false, true) => {
                self.current = true;
                self.joining = true;
                self.unknown = false;
                self.cursor = 0;
                self.base_gen = 0;
                self.known = Known::default();
                self.known.cursor_slot = cursor_slot;
            }
            (true, true) if !self.joining => self.known.cursor_slot = 0,
            _ => {}
        }
    }
}

/// The error that counts if both places were refused: a lack of memory does not say that
/// the member is bad.
fn worse(old: i32, new: i32) -> i32 {
    match old {
        crate::storage::ENOMEM => old,
        _ => new,
    }
}

/// Whether a place failed. A lack of memory says nothing about it.
fn is_bad(r: DevResult<()>) -> DevResult<bool> {
    match r.noted() {
        Err(crate::storage::ENOMEM) => Err(crate::storage::ENOMEM),
        r => Ok(r.is_err()),
    }
}

impl<D: BlockDevice> Pool<D> {
    /// Write `slot` to both rings of the members `to`, then flush them.
    fn put_slot_on(&mut self, to: &[usize], slot: &[u8; BLOCK_SIZE], place: u64) -> Vec<Taken> {
        let mut out = Vec::new();
        for &m in to {
            let at = self.members[m].slot_blocks(place);
            let mut error = -5;
            let mut n = 0;
            for b in at {
                match self.used_mut(m).map(|d| d.write_block(b, slot).noted()) {
                    Some(Ok(())) => n += 1,
                    Some(Err(e)) => error = worse(error, e),
                    None => {}
                }
            }
            out.push(match n {
                2 => Taken::Whole,
                1 => Taken::Half(error),
                _ => Taken::None(error),
            });
        }
        for (&m, taken) in to.iter().zip(&mut out) {
            let at = self.members[m].slot_blocks(place);
            let Some(d) = self.used_mut(m) else {
                continue;
            };
            if let Err(e) = d.flush().noted() {
                let ask = matches!(taken, Taken::Whole) && e != crate::storage::ENOMEM;
                *taken = match ask.then(|| bad_copy(d, at, slot)).flatten() {
                    // (Everything else was flushed before the slots.)
                    Some(_) => Taken::Half(e),
                    None => {
                        self.members[m].doubtful = true;
                        Taken::None(e)
                    }
                };
            }
        }
        out
    }

    /// Count what the members `to` have taken. Whether all have it completely;
    /// `Err`: the pool cannot do without one that failed.
    fn count_slot(&mut self, to: &[usize], taken: &[Taken], id: u64) -> DevResult<bool> {
        let mut all = true;
        for (&m, &t) in to.iter().zip(taken) {
            let mem = &mut self.members[m];
            mem.newest = id;
            match t {
                Taken::Whole => {
                    mem.refused = 0;
                    mem.taken += 1;
                    mem.joining = false;
                    continue;
                }
                // (The place is not bad.)
                Taken::Half(crate::storage::ENOMEM) => all = false,
                Taken::Half(_) => {
                    mem.refused += 1;
                    all = false;
                    if mem.refused >= MOST_REFUSED {
                        self.give_up(m, -5)?;
                    }
                }
                Taken::None(e) => {
                    all = false;
                    self.give_up(m, e)?;
                }
            }
        }
        Ok(all)
    }

    fn give_up(&mut self, m: usize, error: i32) -> DevResult<()> {
        self.fail_member(m, error)?;
        self.count_again();
        Ok(())
    }

    fn count_again(&mut self) {
        self.slots_tried = 0;
        for m in &mut self.members {
            m.taken = 0;
        }
    }

    /// Steps 2 and 3. `Err`: it cannot be completed.
    fn try_slot(&mut self, slot: &[u8; BLOCK_SIZE]) -> DevResult<bool> {
        let s = SlotRef::over(slot).map_err(|_| -5)?;
        let (id, place) = (s.commit_id(), s.generation() % RING_SLOTS);
        let who = |p: &Self, joining: bool| -> Vec<usize> {
            let is = |m: &Member<D>| m.current && m.is_online() && m.joining == joining;
            (0..p.members.len())
                .filter(|&m| is(&p.members[m]))
                .collect()
        };
        let short = |t: &Taken| matches!(t, Taken::Half(crate::storage::ENOMEM));
        let (first, last) = (who(self, false), who(self, true));
        self.slots_tried += 1;
        let taken = self.put_slot_on(&first, slot, place);
        let mut all = self.count_slot(&first, &taken, id)?;
        let mut no_mem = taken.iter().any(short);
        // If somebody has failed, one that becomes current now could be the only one
        // with this slot.
        if first.iter().all(|&m| self.members[m].is_online()) {
            let taken = self.put_slot_on(&last, slot, place);
            all &= self.count_slot(&last, &taken, id)?;
            no_mem |= taken.iter().any(short);
        } else {
            all = false;
        }
        if all {
            self.count_again();
        } else if self.slots_tried >= MOST_SLOTS && no_mem {
            // Nobody has failed.
            return Err(crate::storage::ENOMEM);
        } else if self.slots_tried >= MOST_SLOTS {
            // Places go bad on one member after the other: without the one that took
            // the fewest.
            let missed = |m: &usize| {
                let mem = &self.members[*m];
                mem.is_online() && mem.taken < self.slots_tried && self.can_spare(*m)
            };
            let worst = (0..self.members.len()).filter(missed).min_by_key(|&m| {
                let mem = &self.members[m];
                (mem.taken, core::cmp::Reverse(mem.seat))
            });
            self.give_up(worst.ok_or(-5)?, -5)?;
        }
        Ok(all)
    }

    /// Write the opened slot to both rings of member `m`, one after the other: first
    /// to the worse copy, for a power cut can make unreadable what is being written. What
    /// else is in a cache comes before them.
    fn put_head(&mut self, m: usize) -> DevResult<Taken> {
        let place = SlotRef::over(&self.opened.slot[..]).map_err(|_| -5)?;
        let i = place.generation() % RING_SLOTS;
        let at = self.members[m].slot_blocks(i);
        let mut buf = try_boxed_zero_block().map_err(|_| crate::storage::ENOMEM)?;
        let (slot, uuid) = (&self.opened.slot, &self.label.volume_uuid);
        let Some(d) = self.members[m].dev.as_mut() else {
            return Err(-5);
        };
        d.flush().noted()?;
        // 3: it has the slot. 2: one that is older. 1: none. 0: it cannot be read. (Two of
        // the last kind at one place shut the member out.)
        let mut has = [0; 2];
        for (b, has) in at.into_iter().zip(&mut has) {
            if !is_bad(d.read_block(b, &mut buf))? {
                *has = match SlotRef::parse(&buf, uuid, i) {
                    Ok(_) => 2 + u8::from(*buf == **slot),
                    Err(_) => 1,
                };
            }
        }
        let first = has[0] > has[1];
        let (mut n, mut error) = (0, -5);
        for b in if first { [at[1], at[0]] } else { at } {
            match d.write_block(b, slot).and_then(|()| d.flush()).noted() {
                Ok(()) => n += 1,
                Err(e) => error = worse(error, e),
            }
        }
        Ok(match n {
            2 => Taken::Whole,
            1 => Taken::Half(error),
            // (Not always the fault of the member: `fail_member`.)
            _ => Taken::None(error),
        })
    }

    /// Make bad copies of slots and labels of member `m` again. (A place that takes
    /// nothing is no reason to give the member up.) Gives the greatest `may_come_back` of
    /// such places.
    #[inline(never)]
    pub(super) fn mend_member(&mut self, m: usize) -> DevResult<u64> {
        let newest = SlotRef::over(&self.opened.slot[..]).map_err(|_| -5)?;
        let newest = newest.generation();
        let mut hidden = 0;
        let (size, uuid) = (self.members[m].size, self.members[m].uuid);
        let rings: Vec<_> = (0..RING_SLOTS)
            .map(|i| self.members[m].slot_blocks(i))
            .collect();
        let mut buf = try_boxed_zero_block().map_err(|_| crate::storage::ENOMEM)?;
        let Some(d) = self.used_mut(m) else {
            return Ok(0);
        };
        for (i, [a, b]) in (0..).zip(rings) {
            let bad_a = is_bad(d.read_block(a, &mut buf))?;
            let bad_b = is_bad(d.read_block(b, &mut buf))?;
            let (from, to) = match (bad_a, bad_b) {
                (true, false) => (b, a),
                (false, true) => (a, b),
                _ => continue,
            };
            // (That it cannot be read a second time is no reason to give the member up.)
            if is_bad(d.read_block(from, &mut buf))? || !write_alone(d, to, &buf)? {
                hidden = hidden.max(may_come_back(newest, i));
            }
        }
        let places = label_blocks(size);
        let mut good = None;
        let mut bad = [false; 3];
        for (&b, bad) in places.iter().zip(&mut bad) {
            let read = !is_bad(d.read_block(b, &mut buf))?;
            match LabelRef::parse(&buf, b) {
                // (One that says something else stays: `check` reports it.)
                Ok(l) if read => good = good.or((l.device_uuid() == uuid).then_some(b)),
                Err(crate::format::FormatError::Unsupported { .. }) if read => {}
                _ => *bad = true,
            }
        }
        if let Some(from) = good {
            for (&b, _) in places.iter().zip(bad).filter(|(_, bad)| *bad) {
                if is_bad(d.read_block(from, &mut buf))? {
                    break;
                }
                let Ok(l) = LabelRef::parse(&buf, from) else {
                    break;
                };
                write_alone(d, b, &copy_label(&l, b))?;
            }
        }
        Ok(hidden)
    }
}

impl<D: BlockDevice> PoolHooks for Pool<D> {
    fn label(&self) -> Label {
        self.label
    }

    fn opened_slot(&self) -> &[u8; BLOCK_SIZE] {
        &self.opened.slot
    }

    fn damaged_head(&self) -> Option<u64> {
        self.opened.damaged
    }

    fn older_slot(&mut self) -> Result<bool> {
        self.go_back()
    }

    fn device_uuids(&self) -> Vec<[u8; 16]> {
        let mut used: Vec<_> = self.members.iter().filter(|m| m.is_written()).collect();
        used.sort_unstable_by_key(|m| m.seat);
        used.into_iter().map(|m| m.uuid).collect()
    }

    fn rings(&self) -> usize {
        2 * self.members.iter().filter(|m| m.is_online()).count()
    }

    fn read_ring(&self, ring: usize, place: u64, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()> {
        let mut online = self.members.iter().filter(|m| m.is_online());
        let m = online.nth(ring / 2).ok_or(-5)?;
        let d = m.dev.as_ref().ok_or(-5)?;
        d.read_block(m.slot_blocks(place)[ring % 2], buf)
    }

    fn devices(&self) -> Vec<(u16, u64)> {
        let online = self.members.iter().filter(|m| m.is_online());
        online.map(|m| (m.seat, m.size)).collect()
    }

    fn read_device(&self, i: usize, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()> {
        let mut online = self.members.iter().filter(|m| m.is_online());
        let d = online.nth(i).and_then(|m| m.dev.as_ref()).ok_or(-5)?;
        d.read_block(b, buf)
    }

    fn check(
        &self,
        slot: &[u8; BLOCK_SIZE],
        items: &[(Key, Vec<u8>)],
        made: &[ChunkItem],
    ) -> Vec<String> {
        self.check_items(slot, items, made)
    }

    fn stranger(&self) -> Option<Stranger> {
        self.strangers.first().copied()
    }

    fn stranger_known(&mut self) {
        if !self.strangers.is_empty() {
            self.strangers.remove(0);
        }
    }

    fn begin(&mut self) -> Result<bool> {
        self.history = None;
        let mut again = false;
        for m in 0..self.members.len() {
            if !self.members[m].is_online() {
                continue;
            }
            match self.put_head(m) {
                Ok(Taken::Whole) => self.members[m].joining = false,
                Ok(Taken::Half(_)) => again = true,
                Ok(Taken::None(e)) | Err(e) => {
                    self.fail_member(m, e).map_err(device_error)?;
                }
            }
        }
        Ok(again || self.fence)
    }

    fn mend(&mut self) -> Result<u64> {
        let mut hidden = 0;
        for m in 0..self.members.len() {
            if !self.members[m].is_online() {
                continue;
            }
            match self.mend_member(m) {
                Ok(g) => hidden = hidden.max(g),
                Err(e) => self.fail_member(m, e).map_err(device_error)?,
            }
        }
        Ok(hidden)
    }

    fn metadata_writable(&self, soon: bool) -> bool {
        let takes = |m: usize| {
            let mem = &self.members[m];
            let begins = mem.state == MemberState::Behind && mem.dev.is_some();
            !self.blocks_writes(m) || soon && begins
        };
        self.chunks.values().any(|c| {
            c.flags & CHUNK_METADATA != 0
                && c.stripes.iter().all(|s| {
                    let m = self.at(s.0);
                    takes(m) && !self.members[m].removing
                })
        })
    }

    fn behind(&self) -> Option<usize> {
        self.first_behind()
    }

    fn begin_rebuild(&mut self, m: usize) {
        Pool::begin_rebuild(self, m);
    }

    fn name_slot(&mut self, m: usize, id: u64) {
        self.members[m].known.cursor_slot = id;
    }

    fn first_slot(&mut self, m: usize, slot: &[u8; BLOCK_SIZE]) -> Result<bool> {
        Pool::first_slot(self, m, slot)
    }

    fn cannot_rebuild(&mut self, m: usize) {
        Pool::cannot_rebuild(self, m);
    }

    fn wants_slot(&self) -> bool {
        self.fence
    }

    fn next_records(&mut self, last: &CommitIds, records: &mut Records) -> Result<()> {
        let mut data = self.record.clone();
        for m in &mut self.members {
            m.bring_up_to_date(last);
            let mut r = member_mut(&mut data, m.seat)?.ok_or(NxfsError::Invalid)?;
            let flags = r.as_ref().flags() & !MEMBER_REMOVING;
            r.set_state(if m.current {
                MEMBER_CURRENT
            } else {
                MEMBER_BEHIND
            })
            .set_flags(flags | if m.removing { MEMBER_REMOVING } else { 0 })
            // (These change when another device gets the seat.)
            .set_device_uuid(m.uuid)
            .set_device_blocks(m.size)
            .set_base_gen(m.base_gen)
            .set_base_id(m.known.base_id)
            .set_base_parent(m.known.base_parent)
            .set_base_trees(m.known.base_trees)
            .set_base_parent_trees(m.known.base_parent_trees)
            .set_cursor(m.cursor)
            .set_cursor_slot(m.known.cursor_slot)
            .set_given_up(m.known.given_up);
        }
        // (These two features are of the pool: FORMAT 11.)
        let raidz = self.chunks.values().filter(|c| c.raidz().is_some());
        let raidz = raidz.count() as u64;
        let raidz = (raidz > 0 || profile_parity(self.profiles().0).is_some()).then_some(raidz);
        let old = records.get(RECORD_FEATURES).map(|r| r.data.clone());
        let mut uses = old.unwrap_or_default();
        for (f, n) in [(POOL_FEATURE, Some(u64::MAX)), (RAIDZ_FEATURE, raidz)] {
            if n.is_some() {
                uses = set_feature_use(&uses, f.class as u8, f.bit, n)?;
            }
        }
        records.set(RECORD_FEATURES, uses);
        records.set(RECORD_MEMBERS, data.clone());
        records.set(RECORD_SYSTEM_CHUNKS, self.system.clone());
        self.record = data;
        Ok(())
    }

    fn put_slot(&mut self, slot: &[u8; BLOCK_SIZE]) -> SlotPut {
        // (A failure from here on needs another one.)
        self.fence = false;
        let put = match self.try_slot(slot) {
            Ok(true) => SlotPut::Done,
            Ok(false) => SlotPut::Again,
            Err(crate::storage::ENOMEM) => return SlotPut::NoMemory,
            Err(_) => return SlotPut::Lost,
        };
        self.opened.slot.copy_from_slice(slot);
        put
    }

    fn chunk_list(&self) -> Vec<ChunkItem> {
        self.chunks.values().cloned().collect()
    }

    fn blocked(&self) -> Vec<(u64, u64)> {
        if self.device_tree_only {
            return Vec::new();
        }
        let may_not = |c: &&ChunkItem| {
            let mut at = c.stripes.iter().map(|s| self.at(s.0));
            at.any(|m| self.blocks_writes(m) || self.members[m].removing && !self.use_leaving)
        };
        let blocked = self.chunks.values().filter(may_not);
        blocked.map(|c| (c.logical, c.len)).collect()
    }

    fn newly_blocked(&mut self) -> Option<Vec<(u64, u64)>> {
        core::mem::take(&mut self.unblocked).then(|| self.blocked())
    }

    fn device_tree_only(&mut self, on: bool) {
        self.device_tree_only = on;
        self.unblocked = true;
    }

    #[cfg(test)]
    fn test_is_settled(&self) -> bool {
        !self.unblocked && !self.use_leaving
    }

    fn use_leaving(&mut self, on: bool) -> bool {
        let other = self.use_leaving != on && self.members.iter().any(|m| m.removing);
        self.use_leaving = on;
        self.unblocked |= other;
        other
    }

    fn grow_chunk(&mut self, mode: usize) -> Option<(u64, u64, Vec<u8>)> {
        let system = mode == 2;
        let c = self.plan_new(mode)?;
        let out = (c.logical, c.len, c.encode());
        if system {
            self.map_system(c).ok()?;
        } else {
            self.chunks.insert(c.logical, c);
        }
        Some(out)
    }

    fn growable(&self) -> u64 {
        self.data_growth()
    }

    fn drop_chunk(&mut self, logical: u64) {
        let Some(c) = self.chunks.remove(&logical) else {
            return;
        };
        self.pending.retain(|k, _| k.0 != logical);
        if c.flags == CHUNK_SYSTEM
            && let Ok(Some(system)) = set_system_chunk(&self.system, logical, None)
        {
            self.system = system;
        }
    }
}
