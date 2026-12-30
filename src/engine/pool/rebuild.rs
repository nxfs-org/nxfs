// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The steps of a rebuild that change slots only (POOLS 8, steps 0 to 3 and 6), and
//! access to the blocks of single members. What is copied: `fs/pool_rebuild.rs`.

use super::*;
use crate::format::slot::SlotRef;

impl<D: BlockDevice> Pool<D> {
    /// The member that a rebuild is to go on with.
    pub(crate) fn being_rebuilt(&self) -> Option<usize> {
        let rebuilding = |m: &Member<D>| m.state == MemberState::Rebuilding;
        self.members.iter().position(rebuilding)
    }

    /// The first member that is here, is not current, and gets no blocks.
    pub(super) fn first_behind(&self) -> Option<usize> {
        let behind = |m: &Member<D>| m.state == MemberState::Behind && m.dev.is_some();
        self.members.iter().position(behind)
    }

    /// Step 1: what the record says of it in the next slot, `S`.
    pub(super) fn begin_rebuild(&mut self, m: usize) {
        let mem = &mut self.members[m];
        mem.cursor = 0;
        mem.since = self.leaves;
        mem.known.cursor_slot = 0;
        mem.known.given_up = mem.newest;
    }

    /// Step 3: all slots on member `m` are cleared, the copies of the newest one last, and
    /// it gets `slot`. `false`: that did not work, or somebody has left since the
    /// first step.
    pub(super) fn first_slot(&mut self, m: usize, slot: &[u8; BLOCK_SIZE]) -> Result<bool> {
        let mem = &self.members[m];
        if mem.since != self.leaves || mem.state != MemberState::Behind {
            return Ok(false);
        }
        let s = SlotRef::over(slot)?;
        let uuid = self.label.volume_uuid;
        let mut buf = try_boxed_zero_block()?;
        // The copies of the newest slot. (The other copy of its place can have the one of 16
        // generations before, which would be the newest one if it went last too.)
        let (mut newest, mut last) = (0, Vec::new());
        for i in 0..RING_SLOTS {
            for b in mem.slot_blocks(i) {
                let dev = mem.dev.as_ref().ok_or(NxfsError::Io)?;
                if but_no_mem_dev(dev.read_block(b, &mut buf))?.is_some()
                    && let Ok(old) = SlotRef::parse(&buf, &uuid, i)
                {
                    if last.is_empty() || old.generation() > newest {
                        newest = old.generation();
                        last.clear();
                    }
                    if old.generation() == newest {
                        try_push(&mut last, b)?;
                    }
                }
            }
        }
        let others = (0..RING_SLOTS).flat_map(|i| mem.slot_blocks(i));
        let others = others.filter(|b| !last.contains(b)).collect();
        let zero = try_boxed_zero_block()?;
        let steps: [(Vec<u64>, &[u8; BLOCK_SIZE]); 3] = [
            (others, &zero),
            (last, &zero),
            (mem.slot_blocks(s.generation() % RING_SLOTS).to_vec(), slot),
        ];
        let mem = &mut self.members[m];
        let dev = mem.dev.as_mut().ok_or(NxfsError::Io)?;
        for (step, (mut blocks, data)) in steps.into_iter().enumerate() {
            if step == 2 {
                // From here on it can have this one, also if that fails: the next try,
                // or the next mount, has to know it.
                mem.newest = s.commit_id();
            }
            // One of the two copies can be unreadable after a power cut: it is written
            // first, and is on the disk before the other one is touched. (With both
            // unreadable the next mount leaves the device out.)
            let mut spoilt = Vec::new();
            for &b in &blocks {
                if but_no_mem_dev(dev.read_block(b, &mut buf))?.is_none() {
                    try_push(&mut spoilt, b)?;
                }
            }
            blocks.retain(|b| !spoilt.contains(b));
            for part in [spoilt, blocks] {
                let mut good = true;
                for &b in &part {
                    good &= but_no_mem_dev(dev.write_block(b, data))?.is_some();
                }
                if !part.is_empty() && but_no_mem_dev(dev.flush())?.is_none() || !good {
                    return Ok(false);
                }
            }
        }
        mem.state = MemberState::Rebuilding;
        self.unblocked = true;
        // (Its labels, if one of them is bad: no matter now.)
        let _ = self.mend_member(m);
        Ok(true)
    }

    /// It did not take a slot: its device has failed.
    pub(super) fn cannot_rebuild(&mut self, m: usize) {
        self.members[m].state = MemberState::Missing;
        self.members[m].fault = MemberFault::Failed;
        self.members[m].cursor = 0;
        // (As with every other one that fails: the pool goes on without it.)
        self.write_degraded = true;
        self.unblocked = true;
        if let Some(tell) = self.on_member_failed {
            tell(self.members[m].seat);
        }
    }

    /// Step 4: everything before `at` is on member `m`, and flushed.
    pub(crate) fn rebuilt_up_to(&mut self, m: usize, at: u64) {
        self.members[m].cursor = at;
        self.fence = true;
    }

    /// Step 6: everything is there. The next slot counts it as current.
    pub(crate) fn rebuilt(&mut self, m: usize) {
        self.members[m].state = MemberState::Online;
        self.fence = true;
    }

    /// The first part of a chunk on member `m` at or after `from`: (from, end of the
    /// chunk).
    pub(crate) fn next_on_member(&self, m: usize, from: u64) -> Option<(u64, u64)> {
        let seat = self.members[m].seat;
        let on = |c: &&ChunkItem| from < c.logical + c.len && c.stripes.iter().any(|s| s.0 == seat);
        let c = self.chunks.values().find(on)?;
        Some((c.logical.max(from), c.logical + c.len))
    }

    /// Where a block is on member `m`, if it is there: not for a row of RAID-Z.
    pub(crate) fn place_on(&self, m: usize, b: u64) -> Option<u64> {
        let c = self.chunk_of(b).filter(|c| c.raidz().is_none())?;
        let seat = self.members[m].seat;
        let s = c.stripes.iter().find(|s| s.0 == seat)?;
        Some(s.1 + (b - c.logical))
    }

    /// Whether everything on member `m` up to the logical address `end` counts, also
    /// what no checksum proves.
    pub(crate) fn counts(&self, m: usize, end: u64) -> bool {
        let m = &self.members[m];
        m.is_online() || (m.state == MemberState::Rebuilding && m.cursor >= end)
    }

    /// Read a block of a device, whatever its member is.
    pub(crate) fn read_member(
        &self,
        m: usize,
        at: u64,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> DevResult<()> {
        let dev = self.members[m].dev.as_ref().ok_or(-5)?;
        dev.read_block(at, buf).noted()
    }

    /// Write a block that belongs on member `m`. One that fails is given up, if the
    /// others have everything.
    pub(crate) fn write_member(
        &mut self,
        m: usize,
        at: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> DevResult<()> {
        self.put(m, at, buf)
    }

    /// Write a copy again that is bad on a member that counts. An error is no reason to
    /// give the member up: it has no less than before.
    pub(crate) fn write_again(
        &mut self,
        m: usize,
        at: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> DevResult<()> {
        self.put_one(m, at, buf).noted()
    }

    /// The new place of block `at` of member `m`, if it is being moved: (member, block,
    /// chunk, cursor of the move).
    pub(crate) fn moved_place(&self, m: usize, at: u64) -> Option<(usize, u64, u64, u64)> {
        let seat = self.members[m].seat;
        self.moves
            .iter()
            .filter(|mv| mv.from == seat)
            .find_map(|mv| {
                let c = self.chunks.get(&mv.chunk)?;
                let &(_, start) = c.stripes.iter().find(|s| s.0 == seat)?;
                let i = at.checked_sub(start).filter(|i| *i < c.stripe_len())?;
                Some((self.at(mv.to), mv.to_phys + i, mv.chunk, mv.cursor))
            })
    }

    pub(crate) fn flush_member(&mut self, m: usize) -> DevResult<()> {
        if let Some(Err(e)) = self.used_mut(m).map(|d| d.flush()) {
            self.members[m].doubtful = true;
            self.fail_member(m, e)?;
        }
        Ok(())
    }

    /// Whether what a read of member `m` shows can be in a cache only.
    pub(crate) fn is_doubtful(&self, m: usize) -> bool {
        self.members[m].doubtful
    }

    /// Everything on the members that were doubtful has been written again, and flushed.
    pub(crate) fn no_doubt(&mut self) {
        for m in &mut self.members {
            m.doubtful = false;
        }
    }
}
