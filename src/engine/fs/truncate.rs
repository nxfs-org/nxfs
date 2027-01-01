// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    #[inline(never)]
    fn truncate_zero_tail_enc(
        &mut self,
        ino: u64,
        fb: u64,
        tail: usize,
        hint: Option<u64>,
        i: &mut InodeItem,
    ) -> Result<()> {
        let root = self.store.selected();
        let tg = self.store.txn_gen();
        let backref = self.store.data_backref(ino, fb * BLOCK as u64);
        let (nb, _) = self.store.alloc_data(1, hint, backref)?;
        self.read_file_block_scratch(ino, fb)?;
        let blk = io(&mut self.io_block);
        blk[tail..].fill(0);
        let tag = self.store.seal_data_block_for(root, nb, tg, blk)?;
        let crc = crc32c(blk.as_ref());
        self.store.write_data(nb, blk)?;
        self.csum_insert(nb, &[crc])?;
        self.store.tag_insert(root, nb, &[tag])?;
        let f = self.map_over(ino, fb, &FileExtent::written(nb, 1, tg))?;
        i.blocks = i
            .blocks
            .checked_add(1)
            .and_then(|b| b.checked_sub(f))
            .ok_or(NxfsError::Corrupted)?;
        Ok(())
    }

    pub fn truncate(&mut self, r: InodeRef, size: u64) -> Result<()> {
        self.truncate_setattr(r, size, &SetAttr::default())
            .map(|_| ())
    }

    /// Truncate and change other attributes in one transaction: either
    /// both are committed or neither is (FORMAT 8: a
    /// frontend's size-plus-mtime request must not fail after
    /// the size changed).
    pub fn truncate_setattr(&mut self, r: InodeRef, size: u64, a: &SetAttr) -> Result<InodeItem> {
        if size > i64::MAX as u64 {
            return Err(NxfsError::FileTooLarge);
        }
        if !a.times_valid() {
            return Err(NxfsError::Invalid);
        }
        let to = size.div_ceil(BLOCK as u64);
        let mut tail = false;
        let mut res = self.truncate_once(r, size, a, &mut tail);
        if tail {
            self.shorten_tail(r, to, to, 0)?;
            res = self.truncate_once(r, size, a, &mut false);
        }
        Ok(self.truncated(res?))
    }

    /// One attempt, a transaction. (Out of line, like the next one: what they need on the
    /// stack is gone when the rest is reclaimed.)
    #[inline(never)]
    fn truncate_once(
        &mut self,
        r: InodeRef,
        size: u64,
        a: &SetAttr,
        long_tail: &mut bool,
    ) -> Result<(bool, u64, InodeItem)> {
        let (class, cost) = self.truncate_cost(r, size)?;
        match class {
            Class::Freeing => self.truncate_freeing(r, size, a, &cost, long_tail),
            _ => self.truncate_changing(class, r, size, a, &cost, long_tail),
        }
    }

    /// (Not as the result of the transaction, as in `setattr_as`. And apart from the
    /// other one: `removing` needs much of the stack, and here the last block is written.)
    #[inline(never)]
    fn truncate_changing(
        &mut self,
        class: Class,
        r: InodeRef,
        size: u64,
        a: &SetAttr,
        cost: &Cost,
        long_tail: &mut bool,
    ) -> Result<(bool, u64, InodeItem)> {
        let mut done = None;
        self.txn(class, *cost, |v| {
            done = Some(v.truncate_to(r, size, a, cost, long_tail)?);
            Ok(())
        })?;
        done.ok_or(NxfsError::Invalid)
    }

    #[inline(never)]
    fn truncate_freeing(
        &mut self,
        r: InodeRef,
        size: u64,
        a: &SetAttr,
        cost: &Cost,
        long_tail: &mut bool,
    ) -> Result<(bool, u64, InodeItem)> {
        let mut done = None;
        self.removing(*cost, |v| {
            done = Some(v.truncate_to(r, size, a, cost, long_tail)?);
            Ok(())
        })?;
        done.ok_or(NxfsError::Invalid)
    }

    #[inline(never)]
    fn truncate_cost(&self, r: InodeRef, size: u64) -> Result<(Class, Cost)> {
        // To the same size is no change either: opening an empty file with
        // `O_TRUNC` must work on a full volume.
        let shrinking = size <= self.checked(r)?.size;
        let strip = self.strip_cost(r.ino)?;
        let basic = Cost::INODE + strip;
        // With the mark for what is left behind the end.
        let marked = basic + Cost::items(1, 1);
        Ok(match shrinking {
            // Cutting at a block boundary writes no data, and may use everything.
            true if size.is_multiple_of(BLOCK as u64) && strip == Cost::NONE => {
                (Class::Freeing, marked)
            }
            // The last block is written again.
            true => {
                let block = Cost::items(1, 1) + Cost::written(1, 1);
                (Class::Giving, marked + block + Cost::punched(1))
            }
            // Data inside the inode's items can move to a block.
            false if self.can_be_inline(r.ino) => {
                (Class::Adding, basic + Cost::INLINE + Cost::written(1, 1))
            }
            false => (Class::Adding, basic),
        })
    }

    /// Before a group of calls that sets the size of a file: if it gets longer, what
    /// an earlier truncate has left there goes, in as many steps as that takes.
    pub fn before_growing(&mut self, r: InodeRef, size: u64) -> Result<()> {
        let to = size.div_ceil(BLOCK as u64);
        self.shorten_tail(r, to, to, 0)
    }

    /// Per-call mode: free now what is left behind the end, in bounded batches
    /// (separate commits); batched mode does it after the batch is durable.
    fn truncated(&mut self, (marked, ino, item): (bool, u64, InodeItem)) -> InodeItem {
        if marked
            && !self.store.in_txn()
            && !self.reclaim_on_request
            && self.reclaim_tail(ino).is_err()
        {
            self.deferred_reclaim_errors += 1;
        }
        item
    }

    /// `truncate_setattr` in the transaction. `cost`: what it changes at least.
    /// Returns whether something is left behind the end. `long_tail`: the file gets
    /// longer, and what an earlier truncate has left there has to go first.
    fn truncate_to(
        &mut self,
        r: InodeRef,
        size: u64,
        a: &SetAttr,
        cost: &Cost,
        long_tail: &mut bool,
    ) -> Result<(bool, u64, InodeItem)> {
        let v = self;
        let mut marked = false;
        let mut i = v.checked(r)?;
        if i.is_dir() {
            return Err(NxfsError::IsDir);
        }
        if i.mode & S_IFMT != S_IFREG {
            return Err(NxfsError::Invalid);
        }
        // How the rest is marked, if there is one.
        let mut by_item = true;
        if v.store.class() == Class::Freeing {
            let first = Key::new(r.ino, T_EXTENT_DATA, 0);
            by_item = v.may_remove(r.ino, false, &[inode_key(r.ino), first], cost)?;
        }
        let close = match by_item {
            true => *cost,
            false => cost.without_mark(),
        };
        let inline = v.inline_truncate(r.ino, &mut i, size)?;
        // (To the same size: what was preallocated behind the end goes.)
        if size <= i.size && !inline {
            let keep = size.div_ceil(BLOCK as u64);
            // Bounded shrink (FORMAT 7.5): at most K extents
            // here; the rest stay as tail extents under a marker and are
            // reclaimed in later batches.
            let limit = v.reclaim_items_per_txn;
            // (If there is room for nothing of it now, all of it stays.)
            let (freed, done) = match v.punch_limited(r.ino, keep, u64::MAX, limit, &close) {
                Err(NxfsError::NoSpace) if v.store.not_poisoned().is_ok() => (0, false),
                r => r?,
            };
            i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
            if !done {
                v.mark_removed(r.ino, by_item)?;
                marked = true;
            }
            let tail = (size % BLOCK as u64) as usize;
            if tail != 0
                && size < i.size
                && let Some((s, e)) = v.good_extent_at(r.ino, keep - 1)?
            {
                let fb = keep - 1;
                let hint = Some(e.disk_start + (fb - s));
                if v.selected_is_encrypted() {
                    v.truncate_zero_tail_enc(r.ino, fb, tail, hint, &mut i)?;
                } else {
                    // CoW the last block with its tail zeroed, so a later
                    // extension reads zeros there.
                    v.read_file_block_scratch(r.ino, fb)?;
                    io(&mut v.io_block)[tail..].fill(0);
                    let backref = BackRef::Data {
                        subvol: v.store.selected(),
                        ino: r.ino,
                        offset: fb * BLOCK as u64,
                    };
                    let (nb, _) = v.store.alloc_data(1, hint, backref)?;
                    v.store.write_data(nb, io(&mut v.io_block))?;
                    let crc = crc32c(io(&mut v.io_block).as_ref());
                    v.csum_insert(nb, &[crc])?;
                    let ne = FileExtent::written(nb, 1, v.store.txn_gen());
                    let f = v.map_over(r.ino, fb, &ne)?;
                    i.blocks = i
                        .blocks
                        .checked_add(1)
                        .and_then(|b| b.checked_sub(f))
                        .ok_or(NxfsError::Corrupted)?;
                }
            }
        }
        if size > i.size && !inline {
            // Growth rule: free tail extents in the exposed range (only
            // a marked tail; preallocated extents past EOF stay).
            let e_old = i.size.div_ceil(BLOCK as u64);
            let e_new = size.div_ceil(BLOCK as u64);
            if !v.tail_fits(r.ino, &i, e_new, cost)? {
                *long_tail = true;
                return Err(NxfsError::NoSpace);
            }
            v.expose(r.ino, &mut i, e_old, e_new)?;
        }
        i.size = size;
        i.mtime = v.now;
        i.ctime = v.now;
        a.apply(&mut i);
        v.strip_in(r.ino, &mut i)?;
        i.ctime = a.ctime.unwrap_or(i.ctime);
        v.put_inode(r.ino, &mut i)?;
        Ok((marked, r.ino, i))
    }
}
