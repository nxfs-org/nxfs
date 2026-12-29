// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Members that are added, replaced and removed (`POOLS.md` 9). Whatever a commit
//! changes in the pool, it changes in memory first; if the commit did not happen, it is
//! put back.

use super::pool::{Gone, remember};
use super::pool_copy::{Goal, Mended};
use super::*;
use crate::engine::pool::{MemberState, Pool, moved_item};
use crate::engine::store::{CheckAbort, MODE_DEVICE, MODE_META};
use crate::format::items::device::MigrateMut;

/// How far the removal of a member has come.
#[derive(Debug)]
pub struct RemoveProgress<M> {
    /// Blocks that were copied in this call.
    pub copied: u64,
    /// Chunks that it still has a stripe of.
    pub left: usize,
    /// It is no member any more.
    pub done: bool,
    /// Its device then, if it was here.
    pub device: Option<M>,
    /// Its labels were overwritten. Not if it could still have blocks that nobody else
    /// has (`lost_blocks`).
    pub cleared: bool,
}

impl<M> RemoveProgress<M> {
    fn after(copied: u64) -> Self {
        RemoveProgress {
            copied,
            left: 0,
            done: false,
            device: None,
            cleared: false,
        }
    }
}

impl<M: BlockDevice> Volume<Pool<M>> {
    /// Nothing is under way, and members can change.
    fn ready_for_change(&mut self) -> Result<()> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        self.sync()?;
        self.store.settle_members()
    }

    /// Whether the last commit is still `generation`, so that nobody can have seen what
    /// the one that failed was to say.
    fn nothing_written(&self, generation: u64) -> bool {
        !self.store.needs_remount() && self.store.generation() == generation
    }

    /// The store learns what the chunks are now.
    fn chunks_changed(&mut self) -> Result<()> {
        use crate::engine::pool::PoolHooks;
        let (chunks, blocked) = (self.store.dev.chunk_list(), self.store.dev.blocked());
        self.store.set_zones(&chunks, &blocked)
    }

    /// Add `dev` to the pool, as the device `uuid` (a random one). The number of its
    /// seat. Chunks that are made from now on can use it.
    ///
    /// `Invalid`: it is too small, or is a member already. `NoSpace`: there are 16, or no
    /// number is left. `Io`: it failed at once; if its number is in the list of members
    /// then, it can be removed or replaced.
    pub fn add_member(&mut self, dev: M, uuid: [u8; 16]) -> Result<u16> {
        self.ready_for_change()?;
        let new = self.store.dev.prepare(dev, uuid, None, self.now.0)?;
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        let seat = self.store.dev.join(new)?;
        if let Err(e) = self.store.commit_members() {
            if self.nothing_written(generation) {
                self.store.dev.unjoin();
                self.store.dev.put_back(before);
            }
            return Err(e);
        }
        let m = self.store.dev.seat_index(seat);
        if m.is_some_and(|m| self.store.dev.members[m].is_online()) {
            Ok(seat)
        } else {
            Err(NxfsError::Io)
        }
    }

    /// Whether `replace_member` can give away all these seats, one after the other and
    /// before a rebuild. `Io`: not everything can be read without their devices.
    pub fn may_replace(&mut self, seats: &[u16]) -> Result<()> {
        self.ready_for_change()?;
        if seats
            .iter()
            .any(|&s| self.store.dev.seat_index(s).is_none())
        {
            return Err(NxfsError::Invalid);
        }
        match self.store.dev.can_go_together(seats) {
            true => Ok(()),
            false => Err(NxfsError::Io),
        }
    }

    /// Whether a device of `blocks` blocks could take the seat `seat` now, or a new one:
    /// the errors of `replace_member` and `add_member` that can be known before anything
    /// is written to it.
    pub fn may_be_member(&mut self, blocks: u64, seat: Option<u16>) -> Result<()> {
        self.ready_for_change()?;
        if let Some(seat) = seat {
            let m = self.store.dev.seat_index(seat).ok_or(NxfsError::Invalid)?;
            if !self.store.dev.can_go(m) {
                return Err(NxfsError::Io);
            }
        }
        self.store.dev.seat_for(blocks, seat).map(|_| ())
    }

    /// Give the seat `seat` to `dev`, as the device `uuid` (a random one). `rebuild`
    /// then copies everything to it. The device that had the seat is not changed, and the
    /// pool knows it if it comes back. If it is here it is still read until the new one has
    /// everything: it can have the only good copy of a block (`take_replaced`).
    ///
    /// `Io`: not everything can be read without the old one. `NoSpace`: `dev` is smaller
    /// than what has to be on it. `Invalid`: see `add_member`.
    pub fn replace_member(&mut self, seat: u16, dev: M, uuid: [u8; 16]) -> Result<()> {
        self.ready_for_change()?;
        let m = self.store.dev.seat_index(seat).ok_or(NxfsError::Invalid)?;
        if !self.store.dev.can_go(m) {
            return Err(NxfsError::Io);
        }
        let new = self.store.dev.prepare(dev, uuid, Some(seat), self.now.0)?;
        // (That can have shown that another one has failed.)
        self.store.settle_members()?;
        let gone = self.gone(m);
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        let mut old = self.store.dev.swap(m, new);
        let kept = self.store.dev.keep_replaced(&mut old);
        // (Whoever replaces a member wants to keep the seat: a removal is called off.)
        let moves = self.store.dev.drop_moves(&|mv| mv.from == seat);
        let time = self.now;
        let done = self.store.change_device_tree(time, &|store| {
            delete_moves(store, &moves)?;
            remember(store, &gone, time.0 as i64)
        });
        if let Err(e) = done {
            if self.nothing_written(generation) {
                self.store.dev.not_replaced(m, old, kept);
                self.store.dev.put_back(before);
                self.store.read_lost_again();
            }
            return Err(e);
        }
        self.store.refresh_blocked();
        // (It has the seat, whatever comes now. `rebuild` begins with the same.)
        self.store.dev.give_back(old.dev);
        let _ = self.store.start_rebuilds();
        Ok(())
    }

    /// The devices that `replace_member` has taken out of their seats, as soon as the new
    /// ones have everything. (`into_devices` of the pool gives back the others, too.)
    pub fn take_replaced(&mut self) -> Vec<M> {
        self.store.dev.take_replaced()
    }

    /// What will be written down of member `m` when it goes.
    fn gone(&self, m: usize) -> Gone {
        let mem = &self.store.dev.members[m];
        Gone {
            uuid: mem.uuid,
            number: mem.seat,
            known: self.store.dev.remembered(m, &self.store.last_commit()),
        }
    }

    /// Go on with the removal of the member on `seat`, for about `budget` blocks. To be
    /// called until it is `done`; the pool can be used in between, and be mounted again.
    /// `keep_member` calls it off.
    ///
    /// `NoSpace`: the other members have no place for what it holds, and nothing has
    /// changed. (Each chunk needs so many members as it has stripes.) `Io`: a chunk could
    /// not be read without it, or the device that got one of them has failed: call it
    /// again. Blocks without a good copy do not stop it: `lost_blocks`.
    pub fn remove_member(&mut self, seat: u16, budget: u64) -> Result<RemoveProgress<M>> {
        let outer = self.store.watch_memory();
        let r = self.remove_some(seat, budget.max(1));
        self.store.end_memory_watch(outer);
        self.store.dev.avoid(None);
        let mut p = r?;
        let chunks = self.store.dev.chunks.values();
        let on = |c: &&crate::engine::format::ChunkItem| c.stripes.iter().any(|s| s.0 == seat);
        p.left = chunks.filter(on).count();
        Ok(p)
    }

    fn remove_some(&mut self, seat: u16, budget: u64) -> Result<RemoveProgress<M>> {
        self.ready_for_change()?;
        let m = self.store.dev.seat_index(seat).ok_or(NxfsError::Invalid)?;
        if self.store.dev.members.len() < 2 {
            return Err(NxfsError::NoSpace);
        }
        // What was begun comes first.
        let begun = self.store.dev.moves.iter().find(|mv| mv.from == seat);
        if let Some(mv) = begun.copied() {
            return self.go_on_moving(mv, budget);
        }
        if !self.store.dev.members[m].removing {
            if !self.store.dev.are_enough(self.store.dev.members.len() - 1) {
                return Err(NxfsError::NoSpace);
            }
            if !self.store.dev.others_have_room(seat, None) {
                return self.no_place(budget);
            }
            let first = self.store.dev.next_to_move(seat);
            let first = first.filter(|c| c.flags != CHUNK_DATA).map(|c| c.logical);
            if let Some(chunk) = first
                && let Some(short) = self.others_are_short(seat)?
            {
                // The groups of this member go out of the free space with the flag, and
                // the others have not enough yet.
                // (Nor may a new chunk take the places for what is to be moved.)
                self.store.dev.avoid(Some(m));
                let room = self.store.dev.others_have_room(seat, Some(short));
                return if room && self.grow_one(short)? {
                    Ok(RemoveProgress::after(0))
                } else {
                    self.store.dev.avoid(None);
                    self.start_move(chunk, seat, budget)
                };
            }
            self.set_removing(m, true)?;
            return Ok(RemoveProgress::after(0));
        }
        match self.store.dev.next_to_move(seat).map(|c| c.logical) {
            Some(chunk) => self.start_move(chunk, seat, budget),
            None => self.finish_removal(m),
        }
    }

    /// What the chunks without a stripe on `seat` have too little of (SPACE 5.2).
    fn others_are_short(&mut self, seat: u16) -> Result<Option<usize>> {
        let chunks = self.store.dev.chunks.values();
        let on = |c: &&crate::engine::format::ChunkItem| c.stripes.iter().any(|s| s.0 == seat);
        let with: Vec<u64> = chunks.filter(on).map(|c| c.logical).collect();
        self.store.short_on(&|start| !with.contains(&start))
    }

    /// One more chunk. `false`: there is no place.
    fn grow_one(&mut self, mode: usize) -> Result<bool> {
        let r = if mode == MODE_DEVICE {
            self.store.grow_system(self.now)
        } else {
            self.txn_now(Class::Freeing, |v| v.store.grow(MODE_META))
        };
        match r {
            Err(NxfsError::NoSpace) => Ok(false),
            r => r,
        }
    }

    /// Commit that member `m` is being removed, or is not any more. The moves to it are
    /// called off with it, or those away from it.
    fn set_removing(&mut self, m: usize, on: bool) -> Result<()> {
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        let seat = self.store.dev.members[m].seat;
        let was = self.store.dev.members[m].removing;
        self.store.dev.set_removing(m, on);
        let dropped = self
            .store
            .dev
            .drop_moves(&|mv| if on { mv.to == seat } else { mv.from == seat });
        let done = if dropped.is_empty() {
            self.store.commit_members()
        } else {
            self.store
                .change_device_tree(self.now, &|store| delete_moves(store, &dropped))
        };
        if done.is_err() && self.nothing_written(generation) {
            self.store.dev.set_removing(m, was);
            self.store.dev.put_back(before);
        }
        self.store.refresh_blocked();
        done
    }

    /// Call off the removal of the member on `seat`. What was moved stays where it is.
    pub fn keep_member(&mut self, seat: u16) -> Result<()> {
        self.ready_for_change()?;
        let m = self.store.dev.seat_index(seat).ok_or(NxfsError::Invalid)?;
        let moves = self.store.dev.moves.iter().any(|mv| mv.from == seat);
        if !moves && !self.store.dev.members[m].removing {
            return Ok(());
        }
        self.set_removing(m, false)
    }

    /// Seats of the members that are being removed.
    pub fn being_removed(&self) -> Vec<u16> {
        let members = self.store.dev.members.iter();
        members.filter(|m| m.removing).map(|m| m.seat).collect()
    }

    /// Commit that the stripe of `chunk` on `from` moves, and copy the first part.
    fn start_move(&mut self, chunk: u64, from: u16, budget: u64) -> Result<RemoveProgress<M>> {
        // (One that somebody began for another member, and left.)
        let other = self.store.dev.moves.iter().find(|mv| mv.chunk == chunk);
        if let Some(mv) = other.copied() {
            return self.go_on_moving(mv, budget);
        }
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        let Some(mv) = self.store.dev.begin_move(chunk, from) else {
            return self.no_place(budget);
        };
        let done = self.store.change_device_tree(self.now, &|store| {
            store.insert(DEVICE_TREE, mv.key(), &mv.encode())
        });
        if done.is_err() && self.nothing_written(generation) {
            self.store.dev.put_back(before);
        }
        done?;
        self.go_on_moving(mv, budget)
    }

    /// Only current members get stripes. One that is being rebuilt can be the place that
    /// is missing.
    fn no_place(&mut self, budget: u64) -> Result<RemoveProgress<M>> {
        if self.store.dev.being_rebuilt().is_none() {
            return Err(NxfsError::NoSpace);
        }
        self.rebuild_for_move(budget)
    }

    fn rebuild_for_move(&mut self, budget: u64) -> Result<RemoveProgress<M>> {
        let m = self.store.dev.being_rebuilt();
        match self.rebuild_some(budget) {
            // (It has failed. The next call looks for another one. If it is still there,
            // somebody else has failed who cannot be spared: the next call would end the
            // same way.)
            Err(NxfsError::Io)
                if !self.store.needs_remount() && self.store.dev.being_rebuilt() != m =>
            {
                Ok(RemoveProgress::after(0))
            }
            r => r.map(|p| RemoveProgress::after(p.copied)),
        }
    }

    fn go_on_moving(&mut self, mv: MigrateItem, budget: u64) -> Result<RemoveProgress<M>> {
        let to = self.store.dev.at(mv.to);
        match self.store.dev.members[to].state {
            MemberState::Online => self.copy_stripe(mv, to, budget),
            // It lacks something, perhaps of this chunk, and nobody could tell. Its rebuild
            // begins the move again.
            MemberState::Rebuilding => self.rebuild_for_move(budget),
            // Another place.
            MemberState::Missing | MemberState::Behind => {
                let (before, generation) = (self.store.dev.before(), self.store.generation());
                let gone = self.store.dev.drop_moves(&|o| o.chunk == mv.chunk);
                let done = self
                    .store
                    .change_device_tree(self.now, &|store| delete_moves(store, &gone));
                if done.is_err() && self.nothing_written(generation) {
                    self.store.dev.put_back(before);
                }
                done.map(|()| RemoveProgress::after(0))
            }
        }
    }

    fn copy_stripe(
        &mut self,
        mv: MigrateItem,
        to: usize,
        budget: u64,
    ) -> Result<RemoveProgress<M>> {
        let c = self.store.dev.chunks.get(&mv.chunk);
        let end = c.map(|c| c.logical + c.len).ok_or(NxfsError::Corrupted)?;
        let own = self.own_nodes()?;
        let left = self.store.dev.have_left();
        let mut done = Mended::default();
        let mut at = mv.cursor;
        while at < end && done.copied < budget {
            let next = self.whole_rows(at, end.min(at.saturating_add(budget)), end);
            self.mend_range(Goal::Move(mv.chunk), (at, next), &own, &mut done)?;
            at = next;
        }
        self.store.enough_memory()?;
        // (All of them: if the old place is gone, what came from there is nothing but errors.
        // That must be seen before the chunk does not need it any more.)
        self.store.dev.flush().map_err(device_error)?;
        if self.store.dev.members[to].is_online() && self.store.dev.have_left() == left {
            if at < end {
                self.commit_cursors(&[(mv.chunk, at)])?;
            } else {
                self.switch(&mv)?;
            }
        } else {
            // Somebody has failed: this one (the next call finds another place), or one
            // that was read, perhaps with errors only.
            self.store.settle_members()?;
        }
        Ok(RemoveProgress::after(done.copied))
    }

    /// Commit how far moves have come: (chunk, cursor).
    fn commit_cursors(&mut self, new: &[(u64, u64)]) -> Result<()> {
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        for &(chunk, at) in new {
            self.store.dev.set_move_cursor(chunk, at);
        }
        let done = self.store.change_device_tree(self.now, &|store| {
            for &(chunk, at) in new {
                let key = Key::new(chunk, T_MIGRATE, 0);
                let mut v = store.get(DEVICE_TREE, &key)?.ok_or(NxfsError::Corrupted)?;
                MigrateMut::over(&mut v)?.set_cursor(at);
                store.insert(DEVICE_TREE, key, &v)?;
            }
            Ok(())
        });
        if done.is_err() && self.nothing_written(generation) {
            self.store.dev.put_back(before);
        }
        done
    }

    /// Everything is at the new place, on a current member: the chunk says so from now on.
    /// (Until then the old place counts, and what this commit writes there is not in it.)
    fn switch(&mut self, mv: &MigrateItem) -> Result<()> {
        let c = self.store.dev.chunks.get(&mv.chunk);
        let key = c.ok_or(NxfsError::Corrupted)?.key();
        let old = self.store.get(DEVICE_TREE, &key)?;
        let item = moved_item(&old.ok_or(NxfsError::Corrupted)?, mv)?;
        // (Only what is in use has been copied, not what an online check still reads.)
        self.store.revoke_check_pin(CheckAbort::StateChanged);
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        let chunk = self.store.dev.switch(mv, &item)?;
        let done = self.store.change_device_tree(self.now, &|store| {
            store.insert(DEVICE_TREE, key, &item)?;
            delete_moves(store, &[mv.chunk])
        });
        if let Err(e) = done {
            if self.nothing_written(generation) {
                self.store.dev.put_chunk_back(chunk);
                self.store.dev.put_back(before);
            }
            return Err(e);
        }
        self.chunks_changed()
    }

    /// Member `m` has nothing any more: commit the pool without it.
    fn finish_removal(&mut self, m: usize) -> Result<RemoveProgress<M>> {
        if !self.store.dev.can_go(m) {
            return Err(NxfsError::Io);
        }
        let gone = self.gone(m);
        let (before, generation) = (self.store.dev.before(), self.store.generation());
        let old = self.store.dev.take_out(m)?;
        let time = self.now;
        let done = self
            .store
            .change_device_tree(time, &|store| remember(store, &gone, time.0 as i64));
        if let Err(e) = done {
            if self.nothing_written(generation) {
                self.store.dev.members.insert(m, old);
                self.store.dev.put_back(before);
            }
            return Err(e);
        }
        self.store.dev.drop_replaced(gone.number);
        // (A place that cannot be read now can perhaps be read another time.)
        let clear = self.store.dev.lost.is_empty();
        let (device, cleared) = Pool::release(old, clear);
        Ok(RemoveProgress {
            done: true,
            cleared,
            device,
            ..RemoveProgress::after(0)
        })
    }

    /// The rebuild of member `m` begins: what it has of stripes that move to it lacks
    /// everything that was written since it left, and only here is that known (POOLS 9).
    pub(super) fn begin_moves_again(&mut self, m: usize) -> Result<()> {
        let seat = self.store.dev.members[m].seat;
        let moves = self.store.dev.moves.iter();
        let stale = moves.filter(|mv| mv.to == seat && mv.cursor != mv.chunk);
        let stale: Vec<_> = stale.map(|mv| (mv.chunk, mv.chunk)).collect();
        if stale.is_empty() {
            return Ok(());
        }
        self.commit_cursors(&stale)
    }
}

fn delete_moves<D: BlockDevice>(store: &mut Store<D>, chunks: &[u64]) -> Result<()> {
    for &chunk in chunks {
        if !store.delete(DEVICE_TREE, &Key::new(chunk, T_MIGRATE, 0))? {
            return Err(NxfsError::Corrupted);
        }
    }
    Ok(())
}
