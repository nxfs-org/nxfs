// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a member that was away gets from the others (`POOLS.md` 8, steps 4 to 6), and
//! the scrub (`POOLS.md` 10).

use super::pool_copy::{Goal, Mended, Proof};
use super::*;
use crate::engine::pool::{Member, MemberState, Pool};
use crate::engine::store::CheckAbort;

/// So many blocks does a scrub look at in one go.
const SCRUB_BLOCKS: u64 = 4096;

/// How far rebuilding has come.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RebuildProgress {
    /// Blocks that were written in this call.
    pub copied: u64,
    /// Blocks of which no good copy is anywhere, since the mount.
    pub lost: u64,
    /// No member is being rebuilt any more.
    pub done: bool,
}

/// What a scrub found and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Blocks in use that were read.
    pub blocks: u64,
    /// Copies read and checked, parity among them.
    pub copies: u64,
    /// Copies that failed their check, or could not be read.
    pub bad: u64,
    /// Bad copies that were written again.
    pub healed: u64,
    /// Blocks without a good copy.
    pub unrecoverable: u64,
    /// Blocks without a checksum whose copies differ or cannot be read. No file has data
    /// there, or its checksum is lost, which `check` reports.
    pub unverifiable_mismatch: u64,
    /// Nothing could be written.
    pub read_only: bool,
    /// Members that are here and have failed since the mount: what they have does not
    /// count any more.
    pub failed: usize,
}

impl<M: BlockDevice> Volume<Pool<M>> {
    /// Go on with the rebuild of a member that is behind, for about `budget` blocks.
    /// Each call commits how far it has come. Blocks without a good copy do not stop
    /// it: `lost_blocks`.
    ///
    /// `Io`: the member or another one has failed, so not everybody is current in the end,
    /// or so many have that it cannot go on.
    pub fn rebuild(&mut self, budget: u64) -> Result<RebuildProgress> {
        let outer = self.store.watch_memory();
        let r = self.rebuild_some(budget.max(1));
        self.store.end_memory_watch(outer);
        r
    }

    pub(super) fn rebuild_some(&mut self, budget: u64) -> Result<RebuildProgress> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        // (Not `sync`: a step is short, and freeing a large deleted file is not.)
        self.commit_batch()?;
        // (One that was stopped because somebody else has left begins again.)
        self.store.start_rebuilds()?;
        let mut progress = RebuildProgress::default();
        let Some(m) = self.store.dev.being_rebuilt() else {
            // (One that failed did not get there, whoever else did.)
            self.nobody_failed()?;
            progress.done = true;
            progress.lost = self.store.dev.lost.blocks();
            return Ok(progress);
        };
        let from = self.store.dev.members[m].cursor();
        if from == 0 {
            self.begin_moves_again(m)?;
        }
        let mut at = from;
        let (goal, mut done) = (Goal::Member(m), Mended::default());
        // (Known from the start: what is copied without a proof could be the bad copy, and
        // go over a good one that only this member still has.)
        let own = self.own_nodes()?;
        while done.copied < budget
            && let Some((a, end)) = self.store.dev.next_on_member(m, at)
        {
            let to = self.whole_rows(a, end.min(a.saturating_add(budget)), end);
            self.mend_range(goal, (a, to), &own, &mut done)?;
            at = to;
        }
        let whole = self.store.dev.next_on_member(m, at).is_none();
        if whole {
            // Step 5: the nodes of the volume's own trees.
            for (&b, &crc) in &own {
                if self.store.dev.place_on(m, b).is_some() {
                    self.mend_block(goal, b, Proof::Node(crc), &mut done)?;
                }
            }
        }
        progress.copied = done.copied;
        self.store.enough_memory()?;
        // (All of them: one that is gone has given nothing but errors, and the slot could be
        // on the others before anybody sees that.)
        self.store.dev.flush().map_err(device_error)?;
        if self.store.dev.being_rebuilt() != Some(m) {
            // It has failed, or another one has and it begins again.
            return if self.store.dev.members[m].state == MemberState::Missing {
                self.store.settle_members()?;
                Err(NxfsError::Io)
            } else {
                Ok(progress)
            };
        }
        if whole {
            // (It has nothing that an online check reads and that was free already.)
            self.store.revoke_check_pin(CheckAbort::StateChanged);
            self.store.dev.rebuilt(m);
        } else {
            self.store.dev.rebuilt_up_to(m, at);
        }
        self.store.commit_members()?;
        if self.store.dev.members[m].is_online() {
            let seat = self.store.dev.members[m].seat;
            self.store.dev.drop_replaced(seat);
        }
        progress.done = whole && self.store.dev.being_rebuilt().is_none() && {
            let online = self.store.dev.members[m].is_online();
            online && self.store.dev.behind().is_empty()
        };
        if progress.done {
            self.nobody_failed()?;
        }
        progress.lost = self.store.dev.lost.blocks();
        Ok(progress)
    }

    /// `Io`: a member that is here has failed since the mount, and is not current.
    fn nobody_failed(&self) -> Result<()> {
        match self.store.dev.members.iter().any(Member::has_failed) {
            true => Err(NxfsError::Io),
            false => Ok(()),
        }
    }

    /// Blocks for which no device has a good copy, as far as the last scrub and the
    /// rebuilds since then have seen: (start, length).
    pub fn lost_blocks(&self) -> Vec<(u64, u64)> {
        self.store.dev.lost.iter().collect()
    }

    /// Read every copy of every block in use, and write good over bad. (Read-only: only
    /// count.) `NoMem` if memory was missing anywhere: a report would call good blocks
    /// bad. What was healed until then is right.
    pub fn scrub(&mut self) -> Result<ScrubReport> {
        let outer = self.store.watch_memory();
        let r = self.scrub_all();
        let r = r.and_then(|rep| self.store.enough_memory().map(|()| rep));
        self.store.end_memory_watch(outer);
        r
    }

    fn scrub_all(&mut self) -> Result<ScrubReport> {
        self.sync()?;
        let own = self.own_nodes()?;
        let mut done = Mended::default();
        let before = core::mem::take(&mut self.store.dev.lost);
        let chunks = self.store.dev.chunks.values();
        let chunks: Vec<_> = chunks.map(|c| (c.logical, c.len)).collect();
        let mut r = Ok(());
        'all: for (start, len) in chunks {
            let (mut at, end) = (start, start + len);
            while at < end {
                let to = self.whole_rows(at, end.min(at + SCRUB_BLOCKS), end);
                r = self.mend_range(Goal::Nobody, (at, to), &own, &mut done);
                if r.is_err() {
                    break 'all;
                }
                at = to;
            }
        }
        if r.is_err() {
            for (s, l) in before.iter() {
                self.store.dev.lost.insert(s, l);
            }
        }
        // (Also if it did not get to its end: the next one would find good blocks that
        // are in a cache only. For the same reason also if this one healed nothing: the
        // flush of the one before can have failed. A member that fails here is given up.)
        if done.healed > 0 || !self.store.is_read_only() {
            let flushed = self.store.dev.flush().map_err(device_error);
            r = r.and(flushed).and_then(|()| self.store.settle_members());
        }
        r?;
        if !self.store.is_read_only() {
            self.store.dev.no_doubt();
        }
        Ok(ScrubReport {
            blocks: done.blocks,
            copies: done.copies,
            bad: done.bad,
            healed: done.healed,
            unrecoverable: self.store.dev.lost.blocks(),
            unverifiable_mismatch: done.unsure,
            read_only: self.store.is_read_only(),
            failed: (self.store.dev.members.iter())
                .filter(|m| m.has_failed())
                .count(),
        })
    }
}
