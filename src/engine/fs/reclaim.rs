// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// What stands in `Volume::stuck` for a marked inode of a subvolume that cannot
/// be worked on; inode 0: the marks themselves cannot be read.
pub(super) fn work_key(sv: u64, ino: u64) -> Key {
    Key::new(sv, T_PENDING, ino)
}

impl<D: BlockDevice> Volume<D> {
    pub(super) fn reclaim_after_commit(&mut self, ino: u64) {
        // In batched mode the mark is not durable until the batch
        // commits: reclamation waits for `sync`. With reclamation on
        // request it waits for `reclaim(budget)` (R7).
        if self.open.contains_key(&ino) || self.store.in_txn() || self.reclaim_on_request {
            return;
        }
        // The mark is durable: a failure here is retried later.
        if self.reclaim_inode(ino, u64::MAX).is_err() {
            self.deferred_reclaim_errors += 1;
        }
    }

    /// Reclaim orphaned inodes, truncate tails, subvolume drops, and leftover
    /// `SUBVOL_RECEIVING` subvolumes, at most `budget` transactions. Returns
    /// the number of objects fully reclaimed.
    #[inline(never)]
    pub fn reclaim(&mut self, budget: u64) -> Result<u64> {
        if self.store.in_txn() || budget == 0 {
            return Ok(0);
        }
        if self.changes_lost() {
            return Err(NxfsError::Io);
        }
        let mut left = budget;
        self.convert_receiving_subvols(&mut left)?;
        self.reclaim_all(left)
    }

    /// Turn leftover `SUBVOL_RECEIVING` subvolumes into `SUBVOL_DELETING`
    /// ones, one transaction each, within `*left`;
    /// `reclaim_all` then drops them in bounded steps. A receive never runs
    /// concurrently with reclaim. Out of line so its frame is not under
    /// `reclaim_all`'s (stack budget).
    #[inline(never)]
    fn convert_receiving_subvols(&mut self, left: &mut u64) -> Result<()> {
        for (id, flags) in self.sound_subvols()? {
            if flags & SUBVOL_RECEIVING == 0 {
                continue;
            }
            if *left == 0 {
                break;
            }
            // The selected subvolume is in use: leave it for a later call
            // rather than fail all reclamation.
            if id == self.store.selected() {
                continue;
            }
            self.txn_now(Class::Freeing, |v| v.receive_to_deleting(id))?;
            *left -= 1;
        }
        Ok(())
    }

    /// Test helper: drop an open handle without its release (as a crash
    /// would), leaving an unlinked inode a committed, closed orphan.
    #[cfg(test)]
    pub(crate) fn forget_handle(&mut self, ino: u64) {
        self.open.remove(&ino);
    }

    /// Unfinished work in the selected subvolume (FORMAT 7.5). Returns (marks
    /// finished, transactions spent). One that is damaged, or in a node that
    /// cannot be read, is passed over (`stuck`): it must not keep the others
    /// waiting, nor fail every `sync` of the volume. What has no room, as it is
    /// shared with a snapshot, waits as well: `short` says so.
    #[inline(never)]
    pub(crate) fn reclaim_selected(
        &mut self,
        budget: u64,
        honor_open: bool,
        short: &mut bool,
    ) -> Result<(u64, u64)> {
        let sv = self.store.selected();
        let (mut done, mut spent) = (0, 0);
        self.store.take_unread();
        // After a failure the next one goes into a transaction of its own, so
        // that only a damaged one is passed over.
        let mut single = false;
        let mut from = 0;
        while spent < budget && !self.stuck.contains(&work_key(sv, 0)) {
            // A transaction only for work: skip open files first.
            let first = match self.next_work(from, honor_open) {
                Ok(Some(ino)) => ino,
                Ok(None) => break,
                Err(e) if !self.cannot_be_read(e) => return Err(e),
                Err(_) => {
                    // Nobody knows which marks there are.
                    self.pass_over(work_key(sv, 0));
                    break;
                }
            };
            from = first;
            spent += 1;
            match self.txn_now(Class::Freeing, |v| v.work_from(first, honor_open, single)) {
                Ok((finished, next)) => {
                    done += finished;
                    match next {
                        Some(ino) => from = ino,
                        None => break,
                    }
                }
                Err(NxfsError::NoSpace) if !self.store.needs_remount() => {
                    *short = true;
                    match first.checked_add(1) {
                        Some(ino) => from = ino,
                        None => break,
                    }
                }
                Err(e) if !self.cannot_be_read(e) => return Err(e),
                // Not counted: with a budget of 1 there would be no progress.
                Err(_) if !single => {
                    single = true;
                    spent -= 1;
                }
                Err(_) => {
                    self.pass_over(work_key(sv, first));
                    single = false;
                }
            }
        }
        Ok((done, spent))
    }

    /// The first marked inode from `ino` on that has work to do now: not one
    /// that was passed over, nor a deleted one that an open handle keeps
    /// (handles belong to the subvolume they were opened in).
    pub(super) fn next_work(&mut self, mut ino: u64, honor_open: bool) -> Result<Option<u64>> {
        let sv = self.store.selected();
        while let Some(next) = self.store.next_mark(sv, ino)? {
            let waits = self.stuck.contains(&work_key(sv, next))
                || honor_open
                    && self.open.contains_key(&next)
                    && match self.inode(next) {
                        Ok(i) => i.nlink == 0,
                        Err(NxfsError::NotFound) => false,
                        Err(e) => return Err(e),
                    };
            if !waits {
                return Ok(Some(next));
            }
            let Some(n) = next.checked_add(1) else {
                break; // the key space ends here
            };
            ino = n;
        }
        Ok(None)
    }

    /// One transaction of work, beginning with the marked inode `ino`: as many
    /// deleted inodes as fit (up to `reclaim_items_per_txn` items), or a step of
    /// one tail. `single`: only that one. Returns the marks finished, and where
    /// to go on, if there is more.
    #[inline(never)]
    fn work_from(
        &mut self,
        mut ino: u64,
        honor_open: bool,
        single: bool,
    ) -> Result<(u64, Option<u64>)> {
        let mut allowance = self.reclaim_items_per_txn;
        let mut budget = self.store.commit_budget();
        let mut done = 0;
        loop {
            let tail = matches!(self.inode(ino), Ok(i) if i.nlink != 0);
            if tail && done > 0 {
                return Ok((done, Some(ino)));
            }
            let finished = if tail {
                self.tail_step(ino)?
            } else {
                self.reclaim_orphan_step(ino, &mut allowance, &mut budget)?
            };
            if !finished {
                return Ok((done, Some(ino)));
            }
            done += 1;
            let Some(after) = ino.checked_add(1) else {
                return Ok((done, None));
            };
            if tail || single || allowance == 0 || self.store.commit_is_full(&mut budget)? {
                return Ok((done, Some(after)));
            }
            match self.next_work(after, honor_open) {
                Ok(Some(next)) => ino = next,
                Ok(None) => return Ok((done, None)),
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                // What is done is right. The next look finds this again.
                Err(_) => return Ok((done, Some(after))),
            }
        }
    }

    /// Reclamation does not try mark `k` again before the next mount or repair.
    pub(crate) fn pass_over(&mut self, k: Key) {
        self.stuck.insert(k);
        self.deferred_reclaim_errors += 1;
    }

    /// `e` comes from what the volume holds, damage, something of a later version
    /// or a node that the device cannot read, and not from a change that was
    /// refused.
    #[inline(never)]
    pub(crate) fn cannot_be_read(&self, e: NxfsError) -> bool {
        let node = self.store.take_unread();
        !self.store.needs_remount()
            && (matches!(e, NxfsError::Corrupted | NxfsError::NotSupported)
                || e == NxfsError::Io && node.is_some_and(|(_, why)| why == e))
    }

    /// Free the tail extents (start >= EOF block) of a live file in batches
    /// of K, deleting its mark in the batch that finds none left. Nothing to do
    /// for a deleted file: its tail goes with it, after the last release if it
    /// is open.
    #[inline(never)]
    pub(super) fn reclaim_tail(&mut self, ino: u64) -> Result<()> {
        if self.inode(ino)?.nlink == 0 {
            return Ok(());
        }
        while !self.txn_now(Class::Freeing, |v| v.tail_step(ino))? {}
        Ok(())
    }

    /// Free one batch of what `ino` has behind its end. `true`: that was all.
    /// Then a file with a name has no mark any more.
    pub(super) fn tail_step(&mut self, ino: u64) -> Result<bool> {
        let mut i = self.inode(ino)?;
        let eof = i.size.div_ceil(BLOCK as u64);
        let limit = self.reclaim_items_per_txn;
        // (The inode, and its mark.)
        let close = Cost::items(2, 0);
        let (freed, done) = self.punch_limited(ino, eof, u64::MAX, limit, &close)?;
        if freed > 0 {
            i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
            self.put_inode(ino, &mut i)?;
        }
        if done && i.nlink != 0 {
            self.store.mark_clear(self.store.selected(), ino)?;
        }
        Ok(done)
    }

    pub(super) fn reclaim_inode(&mut self, ino: u64, budget: u64) -> Result<bool> {
        self.reclaim_inode_counted(ino, budget).map(|r| r.0)
    }

    /// One bounded orphan-reclamation step against a shared item
    /// `allowance`. Returns `true` when the orphan is fully deleted; when
    /// `allowance` runs out mid-orphan, saves `put_inode` if modified and
    /// returns `false` so the next transaction resumes cleanly.
    /// Returns early in the same way when the commit is full (`budget`).
    #[inline(never)]
    pub(crate) fn reclaim_orphan_step(
        &mut self,
        ino: u64,
        allowance: &mut usize,
        budget: &mut Option<CommitBudget>,
    ) -> Result<bool> {
        if *allowance == 0 {
            return Ok(false);
        }
        let mut i = match self.inode(ino) {
            Ok(i) => i,
            // Nothing left to reclaim: a stale mark must not fail every later
            // reclamation.
            Err(NxfsError::NotFound) => {
                self.store.mark_clear(self.store.selected(), ino)?;
                *allowance -= 1;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        // A deleted directory has no entries, and the root is never deleted: a
        // mark there is a mistake.
        if i.nlink != 0 || ino == ROOT_INO || i.is_dir() && !self.dir_is_empty(ino)? {
            return Err(NxfsError::Corrupted);
        }
        let was = (i.blocks, i.xattr_count);
        let lo = Key::new(ino, T_EXTENT_DATA, 0);
        let hi = Key::new(ino, T_EXTENT_DATA + 1, 0);
        let items = self.store.range(SV, lo, hi, *allowance)?;
        // Items this transaction has taken already, from other orphans too:
        // the ones it takes without asking are counted once (a few of them
        // can write thousands of blocks).
        let before = self.reclaim_items_per_txn.saturating_sub(*allowance);
        for (n, (k, val)) in items.iter().enumerate() {
            if before + n >= COMMIT_MIN_FREES && self.store.commit_is_full(budget)? {
                return self.orphan_goes_on(ino, &mut i, was);
            }
            let e = FileExtent::decode(val)?;
            let step = if e.is_mapped() {
                self.free_from(k, &e, 0, &Cost::INODE)?
            } else if self.may_free(&[*k, inode_key(ino)], &Cost::items(2, 0))? {
                self.store.delete(SV, k)?;
                Freed::All(0)
            } else {
                Freed::Nothing
            };
            let (blocks, whole) = match step {
                Freed::All(n) => (n, true),
                Freed::Part(n) => (n, false),
                Freed::Nothing => (0, false),
            };
            i.blocks = i.blocks.checked_sub(blocks).ok_or(NxfsError::Corrupted)?;
            if !whole {
                return self.orphan_goes_on(ino, &mut i, was);
            }
        }
        *allowance -= items.len();
        if *allowance == 0 {
            return self.orphan_goes_on(ino, &mut i, was);
        }
        // No extents left: remove its other items in bounded batches,
        // the inode item and the mark last,
        // so a crash leaves a resumable orphan.
        let hi = match ino.checked_add(1) {
            Some(n) => Key::new(n, 0, 0),
            None => Key::MAX,
        };
        let rest = self
            .store
            .range(SV, Key::new(ino, T_INODE + 1, 0), hi, *allowance)?;
        let before = self.reclaim_items_per_txn.saturating_sub(*allowance);
        for (n, (k, val)) in rest.iter().enumerate() {
            if before + n >= COMMIT_MIN_FREES && self.store.commit_is_full(budget)?
                || !self.free_other_item(&mut i, k, val)?
            {
                return self.orphan_goes_on(ino, &mut i, was);
            }
        }
        *allowance -= rest.len();
        let finish_cost = 2;
        let mark = Key::new(0, T_PENDING, ino);
        if *allowance < finish_cost
            || !self.may_free(&[inode_key(ino), mark], &Cost::items(2, 0))?
        {
            return self.orphan_goes_on(ino, &mut i, was);
        }
        self.store.delete(SV, &Key::new(ino, T_INODE, 0))?;
        self.store.mark_clear(self.store.selected(), ino)?;
        *allowance -= finish_cost;
        Ok(true)
    }

    /// The transaction ends with a part of deleted inode `ino`. `NoSpace` if it has
    /// not changed anything. `was`: how many blocks and attributes the inode had before. (If
    /// neither has changed, nobody asked for the room to write it, and it can be missing after the
    /// inodes that were finished first.)
    fn orphan_goes_on(&mut self, ino: u64, i: &mut InodeItem, was: (u64, u64)) -> Result<bool> {
        if !self.store.has_changes() {
            return Err(NxfsError::NoSpace);
        }
        if (i.blocks, i.xattr_count) != was {
            self.put_inode(ino, i)?;
        }
        Ok(false)
    }

    /// Remove an item of deleted inode `i` that is not an extent. `false` if there is
    /// no room for that; of the values of its attributes one run can have gone then.
    fn free_other_item(&mut self, i: &mut InodeItem, k: &Key, val: &[u8]) -> Result<bool> {
        let keys = [*k, inode_key(k.objectid)];
        let entries = match k.ty {
            T_XATTR => decode_xattrs(val)?.1,
            _ => Vec::new(),
        };
        let runs = || entries.iter().flat_map(|e| e.value.mappings());
        let blocks = runs().map(|m| m.len).sum();
        let all = Cost::items(2, 0) + Cost::freed(blocks, runs().count() as u64);
        // What stays of its attributes, if not all of it goes.
        let mut left = None;
        // The item goes first, then extent-backed xattr values
        // free their blocks (R6: see `free_from`).
        if self.may_free(&keys, &all)? {
            self.store.delete(SV, k)?;
            for e in &entries {
                self.xattr_free_value(&e.value)?;
            }
        } else {
            let Some(m) = runs().next().filter(|_| !self.store.has_changes()) else {
                return Ok(false);
            };
            if !self.may_free(&keys, &(Cost::items(2, 0) + Cost::freed(m.len, 1)))? {
                return Ok(false);
            }
            let short = without_runs(val, 1)?;
            left = Some(decode_xattrs(&short)?.1.len());
            self.store.insert(SV, *k, &short)?;
            self.unmap_all(&m)?;
        }
        let gone = entries.len() - left.unwrap_or(0);
        let count = i.xattr_count.checked_sub(gone as u64);
        i.xattr_count = count.ok_or(NxfsError::Corrupted)?;
        Ok(left.is_none())
    }

    /// Free an orphan's extents in bounded transactions, then delete the
    /// inode and its mark. Each step is a complete commit, so a crash at any
    /// point resumes from the mark.
    fn reclaim_inode_counted(&mut self, ino: u64, budget: u64) -> Result<(bool, u64)> {
        let mut used = 0;
        while used < budget {
            used += 1;
            let finished = self.txn_now(Class::Freeing, |v| {
                let mut allowance = v.reclaim_items_per_txn;
                let mut budget = v.store.commit_budget();
                v.reclaim_orphan_step(ino, &mut allowance, &mut budget)
            })?;
            if finished {
                return Ok((true, used));
            }
        }
        Ok((false, used))
    }
}
