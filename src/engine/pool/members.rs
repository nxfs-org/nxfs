// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Who takes part, and what happens when somebody leaves (POOLS 6).

use super::*;

impl<D: BlockDevice> Pool<D> {
    /// Whether a chunk can be read if only the marked members are there.
    fn can_read(&self, c: &ChunkItem, here: &dyn Fn(&Member<D>) -> bool) -> bool {
        let on = |s: &&(u16, u64)| here(&self.members[self.at(s.0)]);
        let n = c.stripes.iter().filter(on).count();
        match c.raidz() {
            Some((p, _)) => c.stripes.len() - n <= p as usize,
            None => n > 0,
        }
    }

    /// Whether everything can be read with the marked members. (A stripe that is being
    /// moved counts where it was: its chunk changes only when the new place has
    /// everything and its member is current.)
    pub(super) fn all_readable(&self, here: &dyn Fn(&Member<D>) -> bool) -> bool {
        self.members.iter().any(here) && self.chunks.values().all(|c| self.can_read(c, here))
    }

    /// Whether the pool can do without member `m`. A member that has not become
    /// current yet does not count: its device may have no slot that says so.
    pub(super) fn can_spare(&self, m: usize) -> bool {
        let seat = self.members[m].seat;
        self.all_readable(&|o| o.is_online() && !o.joining && o.seat != seat)
    }

    /// The chunk of `mv` as it will be.
    pub(crate) fn moved_chunk(&self, mv: &MigrateItem) -> Option<ChunkItem> {
        let mut c = self.chunks.get(&mv.chunk)?.clone();
        *c.stripes.iter_mut().find(|s| s.0 == mv.from)? = (mv.to, mv.to_phys);
        Some(c)
    }

    /// A write or a flush on member `m` failed: go on without it for the rest of the
    /// session, if the others have everything. Otherwise the error stands and nothing
    /// has changed.
    #[cold]
    #[inline(never)]
    pub(super) fn fail_member(&mut self, m: usize, error: i32) -> DevResult<()> {
        // (A full disk below an image, or a lack of memory, is not its fault.)
        if matches!(error, crate::storage::ENOSPC | crate::storage::ENOMEM) {
            return Err(error);
        }
        match self.members[m].state {
            MemberState::Missing | MemberState::Behind => return Ok(()),
            MemberState::Online if !self.can_spare(m) => return Err(error),
            MemberState::Online | MemberState::Rebuilding => {}
        }
        self.leave(m);
        self.members[m].state = MemberState::Missing;
        self.members[m].fault = MemberFault::Failed;
        if !self.write_degraded {
            self.write_degraded = true;
        }
        self.unblocked = true;
        if let Some(tell) = self.on_member_failed {
            tell(self.members[m].seat);
        }
        Ok(())
    }

    /// Member `m` is not used as before from now on. If it was current, every rebuild
    /// stops before another block is written: with the slot that says so there can be
    /// two parts of the pool (POOLS 4, "The fence").
    pub(super) fn leave(&mut self, m: usize) {
        let was = self.members[m].state;
        self.members[m].state = MemberState::Behind;
        self.members[m].cursor = 0;
        self.fence = true;
        if was == MemberState::Online {
            self.leaves += 1;
            self.stop_rebuilds();
        }
    }

    pub(super) fn stop_rebuilds(&mut self) {
        for m in &mut self.members {
            if m.state == MemberState::Rebuilding {
                m.state = MemberState::Behind;
                self.unblocked = true;
            }
            if m.cursor != 0 {
                m.cursor = 0;
                self.fence = true;
            }
        }
    }

    pub fn writes_degraded(&self) -> bool {
        self.write_degraded
    }

    /// Whether some member is not current.
    pub fn degraded(&self) -> bool {
        self.members.iter().any(|m| !m.is_online())
    }

    /// Numbers of the members that are here and not current, and are not being
    /// rebuilt.
    pub fn behind(&self) -> Vec<u16> {
        let behind = |m: &&Member<D>| m.state == MemberState::Behind && m.dev.is_some();
        self.members.iter().filter(behind).map(|m| m.seat).collect()
    }

    /// Whether member `m` is on some chunk, or will be.
    #[cfg(test)]
    pub(crate) fn has_stripes(&self, seat: u16) -> bool {
        let mut chunks = self.chunks.values();
        chunks.any(|c| c.stripes.iter().any(|s| s.0 == seat))
            || self.moves.iter().any(|mv| mv.to == seat)
    }

    /// All devices that were given, in no order.
    pub fn into_devices(self) -> Vec<D> {
        let members = self.members.into_iter().filter_map(|m| m.dev);
        let others = self.spare.into_iter().map(|s| s.0);
        let replaced = self.replaced.into_iter().map(|r| r.1);
        let others = others.chain(replaced).chain(self.given_back);
        members.chain(others).collect()
    }

    /// Buffered RAID-Z rows. None may outlive a transaction.
    #[cfg(test)]
    pub(crate) fn pending_rows(&self) -> usize {
        self.pending.len()
    }
}
