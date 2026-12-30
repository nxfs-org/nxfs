// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Members that come and go, and stripes that move to another member (POOLS 9): what
//! changes here in memory. The commits: `fs/pool_change.rs`.

use super::*;
use crate::format::items::device::{ChunkRef, STRIPE_LEN};
use crate::format::records_pool::{add_member, remove_member, set_system_chunk};
use crate::format::{END_DEVICE, put_u16, put_u64};

/// Most stripes that are being moved at a time (POOLS 3).
pub(crate) const MOST_MOVES: usize = 16;

/// What a commit may change besides the state of members, as it was before.
pub(crate) struct Before {
    moves: Vec<MigrateItem>,
    record: Vec<u8>,
    system: Vec<u8>,
}

/// A device that is to become a member, with its label and without any slot.
pub(crate) struct NewDevice<D> {
    dev: D,
    uuid: [u8; 16],
    size: u64,
}

/// The value of a chunk item with the stripe of `mv` at its new place. All other bytes
/// stay (COMPATIBILITY 4.3).
pub(crate) fn moved_item(item: &[u8], mv: &MigrateItem) -> Result<Vec<u8>> {
    let c = ChunkRef::over(item)?;
    let i = c.stripes().position(|s| s.device == mv.from);
    let at = ChunkRef::LEN + STRIPE_LEN * i.ok_or(NxfsError::Corrupted)?;
    let mut v = item.to_vec();
    put_u16(&mut v, at, mv.to);
    put_u64(&mut v, at + 2, mv.to_phys);
    Ok(v)
}

impl<D: BlockDevice> Pool<D> {
    pub(crate) fn before(&self) -> Before {
        Before {
            moves: self.moves.clone(),
            record: self.record.clone(),
            system: self.system.clone(),
        }
    }

    /// How many members have left since the mount.
    pub(crate) fn have_left(&self) -> u32 {
        self.leaves
    }

    /// Whether so many members are enough for new chunks of each kind.
    pub(crate) fn are_enough(&self, members: usize) -> bool {
        self.fewest_members() <= members
    }

    /// The commit did not happen.
    pub(crate) fn put_back(&mut self, b: Before) {
        self.moves = b.moves;
        self.record = b.record;
        self.system = b.system;
        self.unblocked = true;
    }

    pub(crate) fn seat_index(&self, seat: u16) -> Option<usize> {
        self.members.iter().position(|m| m.seat == seat)
    }

    /// Whether everything can be read without the members with these seats, all at once.
    pub(crate) fn can_go_together(&self, seats: &[u16]) -> bool {
        let goes = |m: &Member<D>| seats.contains(&m.seat);
        !self.members.iter().any(|m| goes(m) && m.is_online())
            || self.all_readable(&|m| m.is_online() && !m.joining && !goes(m))
    }

    /// Whether everything can be read without member `m` (POOLS 9, "Replace").
    pub(crate) fn can_go(&self, m: usize) -> bool {
        !self.members[m].is_online() || self.can_spare(m)
    }

    /// Prepare a device for the seat `seat`, or for a new one: nothing of what was on it
    /// can be opened any more, and it has a label of this pool.
    pub(crate) fn prepare(
        &self,
        mut dev: D,
        uuid: [u8; 16],
        seat: Option<u16>,
        time: u64,
    ) -> Result<NewDevice<D>> {
        let size = dev.total_blocks();
        let taken = |m: &Member<D>| m.uuid == uuid;
        if uuid == [0; 16] || self.members.iter().any(taken) {
            return Err(NxfsError::Invalid);
        }
        let seat = self.seat_for(size, seat)?;
        // One that is in use here must not be given to another seat.
        if let Some(l) = open::label_of(&dev)?
            && l.volume_uuid == self.label.volume_uuid
            && (self.members.iter()).any(|m| m.uuid == l.device_uuid && m.dev.is_some())
        {
            return Err(NxfsError::Invalid);
        }
        create::clear_device(&mut dev, size)?;
        let label = Label {
            device_uuid: uuid,
            device_id: seat,
            format_blocks: size,
            format_time: time as i64,
            ..self.label
        };
        create::label_device(&mut dev, &label)?;
        Ok(NewDevice { dev, uuid, size })
    }

    /// The seat that a device of `size` blocks can have: `seat`, or a new one.
    pub(crate) fn seat_for(&self, size: u64, seat: Option<u16>) -> Result<u16> {
        if !(MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&size) {
            return Err(NxfsError::Invalid);
        }
        match seat {
            // Its stripes stay where they are.
            Some(s) if self.end_of_stripes(s) > size - TAIL_BLOCKS => Err(NxfsError::NoSpace),
            Some(s) => Ok(s),
            None => {
                let next = self.next_seat()?;
                if self.members.len() >= MAX_MEMBERS || next == END_DEVICE {
                    return Err(NxfsError::NoSpace);
                }
                Ok(next)
            }
        }
    }

    pub(crate) fn next_seat(&self) -> Result<u16> {
        use crate::format::records_pool::MembersHeadRef;
        Ok(MembersHeadRef::over(&self.record)?.next_device_id())
    }

    fn end_of_stripes(&self, seat: u16) -> u64 {
        let chunks = self.chunks.values().flat_map(|c| {
            let on = c.stripes.iter().filter(|s| s.0 == seat);
            on.map(|s| s.1 + c.stripe_len())
        });
        let moves = self.moves.iter().filter(|mv| mv.to == seat);
        let moves = moves.filter_map(|mv| {
            let c = self.chunks.get(&mv.chunk)?;
            Some(mv.to_phys + c.stripe_len())
        });
        chunks.chain(moves).max().unwrap_or(0)
    }

    /// `new` is a member from the next slot on. It holds nothing, so it lacks nothing.
    pub(crate) fn join(&mut self, new: NewDevice<D>) -> Result<u16> {
        let seat = self.next_seat()?;
        self.record = add_member(&self.record, new.uuid, new.size)?.ok_or(NxfsError::NoSpace)?;
        let mut m = Member::new(Some(new.dev), seat, new.uuid, new.size);
        m.state = MemberState::Online;
        self.members.push(m);
        self.fence = true;
        Ok(seat)
    }

    /// The slot with it was not written.
    pub(crate) fn unjoin(&mut self) {
        self.members.pop();
    }

    /// `new` has the seat of member `m` from the next slot on, and has nothing yet.
    /// The member that had it.
    pub(crate) fn swap(&mut self, m: usize, new: NewDevice<D>) -> Member<D> {
        let seat = self.members[m].seat;
        self.leaves_for_good(m);
        let mut n = Member::new(Some(new.dev), seat, new.uuid, new.size);
        n.state = MemberState::Behind;
        core::mem::replace(&mut self.members[m], n)
    }

    /// The seat of `old` belongs to another device now. If `old` is here it can have the
    /// only good copy of a block: it is read until the new one has everything. Whether it
    /// is kept for that.
    pub(crate) fn keep_replaced(&mut self, old: &mut Member<D>) -> bool {
        // (The first of several: the others got what they had from the rest of the pool.)
        if old.had_something()
            && self.replaced.iter().all(|r| r.0 != old.seat)
            && let Some(dev) = old.dev.take()
        {
            self.replaced.push((old.seat, dev));
            return true;
        }
        false
    }

    /// `old` has its seat again. `kept`: what `keep_replaced` said.
    pub(crate) fn not_replaced(&mut self, m: usize, mut old: Member<D>, kept: bool) {
        if kept {
            old.dev = self.replaced.pop().map(|r| r.1);
        }
        self.members[m] = old;
    }

    /// The member on `seat` has everything, or is none any more.
    pub(crate) fn drop_replaced(&mut self, seat: u16) {
        while let Some(i) = self.replaced.iter().position(|r| r.0 == seat) {
            self.given_back.push(self.replaced.remove(i).1);
        }
    }

    /// The commit has happened, and `keep_replaced` had no use for this device.
    pub(crate) fn give_back(&mut self, dev: Option<D>) {
        self.given_back.extend(dev);
    }

    /// Devices that were replaced and are not needed any more.
    pub(crate) fn take_replaced(&mut self) -> Vec<D> {
        core::mem::take(&mut self.given_back)
    }

    /// Read what a device that was replaced has at a place of member `m`. `None`: there is
    /// no such device.
    pub(crate) fn read_replaced(
        &self,
        m: usize,
        at: u64,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> Option<DevResult<()>> {
        Some(self.replaced_dev(m)?.read_block(at, buf).noted())
    }

    pub(super) fn replaced_dev(&self, m: usize) -> Option<&D> {
        let seat = self.members[m].seat;
        self.replaced.iter().find(|r| r.0 == seat).map(|r| &r.1)
    }

    /// Member `m` is none from the next slot on. It has no stripes any more.
    pub(crate) fn take_out(&mut self, m: usize) -> Result<Member<D>> {
        self.record = remove_member(&self.record, self.members[m].seat)?;
        self.leaves_for_good(m);
        Ok(self.members.remove(m))
    }

    /// As when it fails, but it is still used if the commit does not happen.
    fn leaves_for_good(&mut self, m: usize) {
        self.fence = true;
        self.unblocked = true;
        if self.members[m].is_online() {
            self.leaves += 1;
            self.stop_rebuilds();
        }
    }

    /// What the pool will know of member `m` when it is gone. `last`: the last slot.
    pub(crate) fn remembered(&self, m: usize, last: &CommitIds) -> Known {
        let m = &self.members[m];
        if !m.current {
            return m.known;
        }
        Known {
            base_id: last.id,
            base_parent: last.parent,
            base_trees: last.trees,
            base_parent_trees: last.parent_trees,
            cursor_slot: m.known.cursor_slot,
            given_up: 0,
        }
    }

    /// Member `m` gets nothing new any more, or it does again.
    pub(crate) fn set_removing(&mut self, m: usize, on: bool) {
        self.members[m].removing = on;
        self.fence = true;
        self.unblocked = true;
    }

    /// New chunks avoid member `m`, for the time being.
    pub(crate) fn avoid(&mut self, m: Option<usize>) {
        self.avoid = m.map(|m| self.members[m].seat);
    }

    // ------------------------------------------------------------ stripes

    /// The next chunk to move away from `seat`: first those that the pool cannot do
    /// without.
    pub(crate) fn next_to_move(&self, seat: u16) -> Option<&ChunkItem> {
        let on = |c: &&ChunkItem| c.stripes.iter().any(|s| s.0 == seat);
        let rank = |c: &&ChunkItem| match c.flags {
            CHUNK_SYSTEM => 0,
            CHUNK_DATA => 2,
            _ => 1,
        };
        self.chunks.values().filter(on).min_by_key(rank)
    }

    /// A place for the stripe that chunk `c` has on `from`. `extra`: places that are
    /// taken, too (member, start, end).
    fn plan_move(
        &self,
        c: &ChunkItem,
        from: u16,
        extra: &[(usize, u64, u64)],
    ) -> Option<MigrateItem> {
        let need = c.stripe_len();
        let may = |m: &usize| {
            let mem = &self.members[*m];
            mem.is_online()
                && !mem.removing
                && mem.seat != from
                && c.stripes.iter().all(|s| s.0 != mem.seat)
        };
        let places = (0..self.members.len()).filter(may).filter_map(|m| {
            let runs = self.free_runs(m, extra);
            let at = runs.iter().find(|r| r.1 >= need)?.0;
            Some((runs.iter().map(|r| r.1).sum::<u64>(), m, at))
        });
        let (_, to, at) = places.max_by_key(|&(free, m, _)| (free, core::cmp::Reverse(m)))?;
        Some(MigrateItem {
            chunk: c.logical,
            from,
            to: self.members[to].seat,
            to_phys: at,
            cursor: c.logical,
        })
    }

    /// Whether every stripe on `seat` finds a place on another member, also after a new
    /// chunk for allocation mode `more`.
    pub(crate) fn others_have_room(&self, seat: u16, more: Option<usize>) -> bool {
        let new = more.and_then(|mode| self.plan_new(mode));
        let mut taken: Vec<_> = new
            .iter()
            .flat_map(|c| {
                c.stripes
                    .iter()
                    .map(|s| (self.at(s.0), s.1, s.1 + c.stripe_len()))
            })
            .collect();
        let on = |c: &&ChunkItem| c.stripes.iter().any(|s| s.0 == seat);
        // (The long ones first: they have the fewest places.)
        let mut all: Vec<_> = self.chunks.values().filter(on).collect();
        all.sort_unstable_by_key(|c| core::cmp::Reverse(c.stripe_len()));
        let moving = |c: &ChunkItem| {
            let mut m = self.moves.iter();
            m.any(|mv| mv.chunk == c.logical && mv.from == seat)
        };
        all.into_iter().filter(|c| !moving(c)).all(|c| {
            let mv = self.plan_move(c, seat, &taken);
            mv.is_some_and(|mv| {
                taken.push((self.at(mv.to), mv.to_phys, mv.to_phys + c.stripe_len()));
                true
            })
        })
    }

    /// Begin to move the stripe of chunk `logical` on `from`: from now on it is written
    /// to both places.
    pub(crate) fn begin_move(&mut self, logical: u64, from: u16) -> Option<MigrateItem> {
        let mv = self.plan_move(self.chunks.get(&logical)?, from, &[])?;
        if self.moves.len() >= MOST_MOVES {
            return None;
        }
        self.moves.push(mv);
        Some(mv)
    }

    pub(crate) fn set_move_cursor(&mut self, chunk: u64, cursor: u64) {
        for mv in self.moves.iter_mut().filter(|mv| mv.chunk == chunk) {
            mv.cursor = cursor;
        }
    }

    /// Without the moves for which `gone` says so: their chunks.
    pub(crate) fn drop_moves(&mut self, gone: &dyn Fn(&MigrateItem) -> bool) -> Vec<u64> {
        let out = self.moves.iter().filter(|mv| gone(mv));
        let out = out.map(|mv| mv.chunk).collect();
        self.moves.retain(|mv| !gone(mv));
        out
    }

    /// The chunk of `mv` has its stripe at the new place. `item`: its value then. The
    /// chunk as it was.
    pub(crate) fn switch(&mut self, mv: &MigrateItem, item: &[u8]) -> Result<ChunkItem> {
        let new = self.moved_chunk(mv).ok_or(NxfsError::Corrupted)?;
        if new.flags == CHUNK_SYSTEM {
            let entry = Some((new.len, &ChunkRef::over(item)?));
            let system = set_system_chunk(&self.system, new.logical, entry)?;
            self.system = system.ok_or(NxfsError::NoSpace)?;
        }
        self.moves.retain(|m| m.chunk != mv.chunk);
        self.unblocked = true;
        let old = self.chunks.insert(new.logical, new);
        old.ok_or(NxfsError::Corrupted)
    }

    pub(crate) fn put_chunk_back(&mut self, c: ChunkItem) {
        self.chunks.insert(c.logical, c);
    }

    /// The device of a member that is gone, and whether it was cleared: `clear` asks that
    /// nothing of the pool stays on it. If that fails, or the power does, a GONE item says
    /// what it is.
    pub(crate) fn release(m: Member<D>, clear: bool) -> (Option<D>, bool) {
        let Some(mut dev) = m.dev.filter(|_| m.fault != MemberFault::Failed) else {
            return (None, false);
        };
        let cleared = clear && create::clear_device(&mut dev, m.size).is_ok();
        (Some(dev), cleared)
    }
}
