// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Whether file `ino`, which has a name, has a mark: a truncate has left
    /// extents behind its end. (Every deleted file has a mark, for all of it.)
    pub(crate) fn has_marked_tail(&mut self, ino: u64, i: &InodeItem) -> Result<bool> {
        Ok(i.nlink != 0 && self.store.mark_has(self.store.selected(), ino)?)
    }

    /// Free what a bounded truncate left past the end of the file, and its
    /// mark. Whatever maps blocks there must do this first: old extents
    /// would show up as data, or new ones be freed as part of the old tail.
    /// For a deleted file (up to file block `to`) see `expose`.
    pub(crate) fn finish_tail(&mut self, ino: u64, i: &mut InodeItem, to: u64) -> Result<()> {
        let eof = i.size.div_ceil(BLOCK as u64);
        if i.nlink == 0 {
            return self.expose(ino, i, eof, to);
        }
        if self.has_marked_tail(ino, i)? {
            let freed = self.punch(ino, eof, u64::MAX)?;
            i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
            self.store.mark_clear(self.store.selected(), ino)?;
        }
        Ok(())
    }

    /// The file is going to grow over its blocks `[from, to)`, which are behind
    /// its end: free what a truncate has left there. Preallocated blocks read as
    /// zeros. They go as well if the file has a mark, but not in a deleted file
    /// that is still open: it always has a mark, and what `fallocate` has
    /// promised it holds.
    pub(crate) fn expose(&mut self, ino: u64, i: &mut InodeItem, from: u64, to: u64) -> Result<()> {
        let mut freed = 0;
        if i.nlink != 0 {
            if from < to && self.has_marked_tail(ino, i)? {
                freed = self.punch(ino, from, to)?;
            }
        } else {
            freed = self.punch_written(ino, from, to, usize::MAX)?;
        }
        i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
        Ok(())
    }

    /// Free up to `limit` extents of file blocks `[at, to)`, but none that are
    /// only preallocated. Returns the number of blocks.
    fn punch_written(&mut self, ino: u64, mut at: u64, to: u64, mut limit: usize) -> Result<u64> {
        let mut freed = 0;
        while at < to
            && limit > 0
            && let Some((fb, e)) = self.next_extent(ino, at, to)?
        {
            let end = fb.saturating_add(e.lblocks());
            if end <= at {
                return Err(NxfsError::Corrupted);
            }
            if e.kind != EXT_PREALLOC {
                // (Without a limit the caller has counted it.)
                let step = Cost::punched(1) + Cost::INODE;
                if limit != usize::MAX && !self.store.may(self.store.class(), &step) {
                    return match freed {
                        0 => Err(NxfsError::NoSpace),
                        _ => Ok(freed),
                    };
                }
                freed += self.punch(ino, fb.max(at), end.min(to))?;
                limit = limit.saturating_sub(usize::from(limit != usize::MAX));
            }
            at = end;
        }
        Ok(freed)
    }

    /// One step of `shorten_tail` for a deleted file that is still open.
    fn expose_step(&mut self, ino: u64, from: u64, to: u64) -> Result<()> {
        let mut i = self.inode(ino)?;
        let freed = self.punch_written(ino, from, to, self.reclaim_items_per_txn)?;
        i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
        self.put_inode(ino, &mut i)
    }

    /// Whether a call that costs `cost` has room if it also frees what a truncate has
    /// left before block `to`, and not more than one step may.
    pub(super) fn tail_fits(
        &mut self,
        ino: u64,
        i: &InodeItem,
        to: u64,
        cost: &Cost,
    ) -> Result<bool> {
        let n = self.tail_items(ino, i, to)?;
        if n == 0 || self.grouped {
            return Ok(true);
        }
        let cost = Cost::punched(n as u64) + Cost::items(1, 0) + *cost;
        Ok(n <= self.reclaim_items_per_txn && self.store.may(self.store.class(), &cost))
    }

    /// Before a call that ends at file block `end`, behind the end of the file: a
    /// bounded truncate can have left any number of extents there, and the call has
    /// to free those before block `to` (`finish_tail`, the growth rule). In one
    /// transaction that can take all the room the batch needs for its commit. So
    /// free them in steps of their own, all but `keep`.
    #[inline(never)]
    pub(crate) fn shorten_tail(
        &mut self,
        r: InodeRef,
        end: u64,
        to: u64,
        keep: usize,
    ) -> Result<()> {
        if self.grouped || self.is_read_only() || self.changes_lost() {
            return Ok(());
        }
        loop {
            // (What is wrong with `r` is for the call to say.)
            let Ok(i) = self.checked(r) else {
                return Ok(());
            };
            let eof = i.size.div_ceil(BLOCK as u64);
            if end <= eof || self.tail_items(r.ino, &i, to)? <= keep {
                return Ok(());
            }
            self.commit_batch()?;
            if i.nlink == 0 {
                self.txn_now(Class::Giving, |v| v.expose_step(r.ino, eof, to))?;
            } else if self.txn_now(Class::Freeing, |v| v.tail_step(r.ino))? {
                return Ok(());
            }
        }
    }

    /// How many extents a truncate has left behind the end, before block `to`. (Of
    /// more than one step may free, not all are counted.)
    pub(super) fn tail_items(&mut self, ino: u64, i: &InodeItem, to: u64) -> Result<usize> {
        let deleted = i.nlink == 0;
        if !deleted && !self.has_marked_tail(ino, i)? {
            return Ok(0);
        }
        let (mut n, mut at) = (0, i.size.div_ceil(BLOCK as u64));
        while at < to
            && n <= self.reclaim_items_per_txn
            && let Some((fb, e)) = self.next_extent(ino, at, to)?
        {
            n += usize::from(!deleted || e.kind != EXT_PREALLOC);
            let next = fb.saturating_add(e.lblocks());
            if next <= at {
                return Err(NxfsError::Corrupted);
            }
            at = next;
        }
        Ok(n)
    }
}
