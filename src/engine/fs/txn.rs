// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// How many transactions of freeing `make_room` does before it looks again
/// whether there is room now.
const ROOM_RECLAIM_TXNS: u64 = 16;

impl<D: BlockDevice> Volume<D> {
    /// Run one API call's changes. Per-call mode: one transaction,
    /// committed before returning. Batched mode: the call joins the running
    /// transaction behind a savepoint, so a failing call discards only its
    /// own changes; the batch commits on `sync`, `fsync`, `unmount` or when
    /// it reaches the dirty threshold.
    ///
    /// `cost` is the most that `f` changes. Without room for it the call fails
    /// with `NoSpace` before anything is changed (SPACE 3 and 4). `Freeing`: `f`
    /// asks before each step (`may_free`), and `cost` is that of one.
    pub(super) fn txn<T>(
        &mut self,
        class: Class,
        cost: Cost,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        if self.sv_read_only {
            return Err(NxfsError::ReadOnly); // a read-only snapshot
        }
        // After a failed commit nothing more is accepted: calls that
        // succeed now could not be made durable (see `commit_batch`).
        if self.changes_lost() {
            return Err(NxfsError::Io);
        }
        if let Some((_, mut cached)) = self.zcache.get_mut().take() {
            cached.zeroize();
        }
        if self.grouped {
            return f(self); // in the transaction of the whole group
        }
        if !self.store.is_read_only() && !self.store.needs_remount() {
            match self.make_room(class, &cost) {
                // (Each step looks for itself what it may use: `may_free`.)
                Err(NxfsError::NoSpace) if class == Class::Freeing => {}
                r => r?,
            }
        }
        let Durability::Batched { max_dirty_nodes } = self.durability else {
            return self.txn_now(class, |v| {
                v.store.enter(class, &cost);
                #[cfg(test)]
                let limit = v.store.test_limit(&cost);
                let r = f(v)?;
                #[cfg(test)]
                v.store.test_check_limit(limit, &cost);
                Ok(r)
            });
        };
        if !self.store.in_txn() {
            self.store.begin()?;
        }
        self.store.enter(class, &cost);
        #[cfg(test)]
        let limit = self.store.test_limit(&cost);
        let sp = self.store.savepoint().ok_or(NxfsError::Invalid)?;
        #[cfg(test)]
        let txn_before_call = self.store.test_txn_snapshot();
        let res = f(self).and_then(|v| self.store.not_poisoned().map(|()| v));
        // (It never takes more than it said. If it did, the batch could not be
        // committed.)
        let res = res.and_then(|v| match self.store.has_room(class, &Cost::NONE) {
            true => Ok(v),
            false => Err(NxfsError::NoSpace),
        });
        match res {
            Ok(v) => {
                #[cfg(test)]
                if TEST_UNDO_SUCCESSFUL_CALL.with(core::cell::Cell::get) {
                    self.store.test_record_txn_changes(
                        &txn_before_call,
                        "forced successful call before rollback",
                    );
                    self.store.rollback(sp);
                    self.store.test_assert_txn_restored(
                        &txn_before_call,
                        "forced successful call rollback",
                    );
                    return Err(NxfsError::Invalid);
                }
                self.store.release_savepoint();
                #[cfg(test)]
                {
                    self.store
                        .test_assert_undo_released("successful batched call");
                    self.store.test_check_limit(limit, &cost);
                }
                self.store.use_leaving(false);
                // (Without freeing what was deleted: this call has not asked for it.)
                if self.store.dirty_len() >= max_dirty_nodes || self.store.batch_is_long() {
                    self.commit_batch()?;
                }
                Ok(v)
            }
            Err(e) => {
                #[cfg(test)]
                self.store
                    .test_record_txn_changes(&txn_before_call, "batched call before rollback");
                self.wipe_io_block();
                self.store.rollback(sp);
                #[cfg(test)]
                self.store
                    .test_assert_txn_restored(&txn_before_call, "batched call rollback");
                self.store.use_leaving(false);
                Err(e)
            }
        }
    }

    /// Run several calls as one: all of them are done, or none is, in memory
    /// and on disk. If one fails after it changed something, `f` must return
    /// the error. `cost` is what all of them change at most. Only for calls that
    /// are one transaction each and have nothing to do after it: `sync` and
    /// `commit_batch` are refused in `f`.
    pub fn grouped<T>(
        &mut self,
        class: Class,
        cost: Cost,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.txn(class, cost, |v| {
            // (A group in a group is a part of it.)
            let outer = core::mem::replace(&mut v.grouped, true);
            let res = f(v);
            v.grouped = outer;
            res
        })
    }

    /// After a call that failed: it can have left decrypted data there.
    fn wipe_io_block(&mut self) {
        if self.selected_is_encrypted()
            && let Some(b) = self.io_block.get_mut()
        {
            b.as_mut_slice().zeroize();
        }
    }

    /// See that there is room for a change of `class` that costs `cost`; for a
    /// deletion as much as others need (`Giving`), or it goes without. What helps,
    /// in this order: committing the running batch,
    /// what waits to be reclaimed (not with reclamation on request, R7: nothing
    /// reclaims implicitly), and in a dynamic pool a new chunk, in a commit of its
    /// own. `NoSpace`: nothing did, and nothing has changed.
    pub(super) fn make_room(&mut self, class: Class, cost: &Cost) -> Result<()> {
        let class = match class {
            Class::Freeing => Class::Giving,
            class => class,
        };
        self.store.refresh_blocked();
        if self.store.batch_is_long() {
            self.commit_batch()?;
        }
        if self.store.has_room_with_chunk(class, cost) {
            return Ok(());
        }
        if self.store.in_txn() {
            self.commit_batch()?;
            self.store.refresh_blocked();
            if self.store.has_room_with_chunk(class, cost) {
                return Ok(());
            }
        }
        if !self.reclaim_on_request && self.reclaim_pending()? {
            // In steps: a small change need not wait until all is freed.
            let mut budget = ROOM_RECLAIM_TXNS;
            loop {
                let before = self.store.generation();
                let failed = self.reclaim(budget).is_err();
                if failed {
                    self.deferred_reclaim_errors += 1;
                    if self.store.needs_remount() {
                        return Err(NxfsError::Io);
                    }
                }
                if self.store.has_room_with_chunk(class, cost) {
                    return Ok(());
                }
                if failed || self.store.generation() == before {
                    if failed || budget == u64::MAX {
                        break;
                    }
                    // What comes first has no room itself; what is behind it may.
                    budget = u64::MAX;
                }
            }
        }
        if self.store.is_dynamic() {
            // (Without room for the chunk in the trees, there is none.)
            let grown = self.txn_now(Class::Freeing, |v| v.store.grow_for(class, cost));
            if !matches!(grown, Ok(_) | Err(NxfsError::NoSpace)) {
                grown?;
            }
        }
        match self.store.has_room(class, cost) {
            true => Ok(()),
            false => Err(NxfsError::NoSpace),
        }
    }

    /// One transaction, committed before returning (whatever the mode).
    /// It leaves what `class` has to; if it cannot, it fails with `NoSpace`, and
    /// nothing has changed.
    pub(crate) fn txn_now<T>(
        &mut self,
        class: Class,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        // Reclaiming too: nothing is accepted after a failed commit.
        if self.lost_batch {
            return Err(NxfsError::Io);
        }
        if let Some((_, mut cached)) = self.zcache.get_mut().take() {
            cached.zeroize();
        }
        self.store.begin()?;
        self.store.enter(class, &Cost::NONE);
        let res = f(self).and_then(|v| match self.store.has_room(class, &Cost::NONE) {
            true => Ok(v),
            false => Err(NxfsError::NoSpace),
        });
        match res {
            Ok(v) => {
                self.store.commit(self.now)?;
                Ok(v)
            }
            Err(e) => {
                self.wipe_io_block();
                self.store.abort();
                Err(e)
            }
        }
    }

    /// Tell the device about up to `ranges` runs of blocks that are free and that it does
    /// not know of yet (`MountOptions::discards`). Returns how many still wait. Commits
    /// nothing.
    pub fn discard_pending(&mut self, ranges: usize) -> usize {
        self.store.discard_pending(ranges)
    }

    /// Select the durability mode. Switching commits any running batch.
    pub fn set_durability(&mut self, d: Durability) -> Result<()> {
        if let Durability::Batched { max_dirty_nodes } = d
            && max_dirty_nodes == 0
        {
            return Err(NxfsError::Invalid);
        }
        self.commit_batch()?;
        self.durability = d;
        Ok(())
    }

    /// Commit the running batch, if any, without reclaiming pending work.
    ///
    /// A failed commit drops every call in the batch, including completed
    /// calls of other files. From then on this fails with `Io`, also when
    /// no batch is open, until the volume is mounted again: a later `fsync`
    /// must not report the dropped calls as durable. Calls that change
    /// something fail with `Io` too; reads go on, from the last commit. The
    /// same holds after a failed commit of a single call that left open what
    /// the device has (`needs_remount`).
    pub fn commit_batch(&mut self) -> Result<()> {
        if self.grouped {
            return Err(NxfsError::Invalid); // the group is not complete
        }
        if self.store.in_txn()
            && let Err(e) = self.store.commit(self.now)
        {
            self.lost_batch = true;
            return Err(e);
        }
        if self.changes_lost() {
            return Err(NxfsError::Io);
        }
        Ok(())
    }

    /// Give the volume up: drop the running batch, and refuse every change as
    /// after a failed commit until it is mounted again. Reads go on from the
    /// last commit.
    pub fn shut_down(&mut self) {
        self.wipe_io_block();
        self.store.abort();
        self.lost_batch = true;
    }

    /// Allocations and frees that the running batch keeps in lists until its
    /// commit. (`max_dirty_nodes` does not limit them: one changed leaf can
    /// stand for a hundred.)
    pub fn batch_events(&self) -> usize {
        self.store.batch_events()
    }

    /// Make every completed call durable (commits the running batch), then
    /// reclaim orphans whose removal is now durable. Reclamation that fails is
    /// counted in `deferred_reclaim_errors` and tried again later: the calls are
    /// durable, so `fsync` and unmount must not fail for it. The exception is a
    /// failure after which the volume has to be mounted again.
    pub fn sync(&mut self) -> Result<()> {
        self.commit_batch()?;
        if !self.store.is_read_only()
            && !self.store.needs_remount()
            && !self.reclaim_on_request
            && let Err(e) = self.reclaim_all(u64::MAX)
        {
            self.deferred_reclaim_errors += 1;
            if self.store.needs_remount() {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Make the inode's changes durable: commits the whole batch
    /// (docs/API.md 4). It frees nothing: after the deletion of a large file
    /// that can take long, and whoever calls this waits for it.
    pub fn fsync(&mut self, r: InodeRef) -> Result<()> {
        // (Also for a file that went with the lost changes.)
        if self.changes_lost() {
            return Err(NxfsError::Io);
        }
        self.checked(r)?;
        self.commit_batch()
    }

    /// Commit everything, record a clean unmount and return the device.
    pub fn unmount(mut self) -> Result<D> {
        self.sync()?;
        self.store.mark_clean(self.now)?;
        Ok(self.into_dev())
    }

    /// Whether the volume was cleanly unmounted before this mount.
    pub fn was_clean(&self) -> bool {
        self.store.was_clean()
    }
}
