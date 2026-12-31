// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// What a clone does with a part of the source.
enum Part {
    /// Nothing is there, or only preallocated space: nothing in the copy either.
    Hole,
    Shared(u64, FileExtent),
    Copied,
}

/// What there is to do for `dedupe_range` at one place.
enum Same {
    /// Nothing: shared already, or it cannot be.
    Leave(u64),
    /// The destination can have the blocks of the source, or its hole.
    Share(u64),
    Differs,
}

impl<D: BlockDevice> Volume<D> {
    /// Clone bytes into `dst`, sharing block-aligned plain extents where
    /// possible. Physical checksums are extent-backed, so a shared mapping
    /// needs only one reference-count increment and one destination extent
    /// item. In-memory fallback data is bounded to one I/O run.
    ///
    /// Many extents take several transactions, as in a large `write_at`: if
    /// a later one fails, what is cloned by then stays, and the call returns
    /// its byte count. A hole at the start is passed whatever its length is;
    /// `MAX_CLONE_BYTES` limits only what comes behind it.
    pub fn clone_range(
        &mut self,
        src: InodeRef,
        src_off: u64,
        dst: InodeRef,
        dst_off: u64,
        len: u64,
    ) -> Result<u64> {
        const MAX_CLONE_BYTES: u64 = 64 * 1024 * 1024;
        let src_item = self.checked(src)?;
        let dst_item = self.checked(dst)?;
        if self.selected_is_encrypted() {
            return Err(NxfsError::NotSupported);
        }
        if !matches!(src_item.mode & S_IFMT, S_IFREG) || !matches!(dst_item.mode & S_IFMT, S_IFREG)
        {
            return Err(NxfsError::Invalid);
        }
        let n = src_item.size.saturating_sub(src_off).min(len);
        dst_off
            .checked_add(n.min(MAX_CLONE_BYTES))
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        if n == 0 {
            return Ok(0);
        }
        let hole = self
            .unmapped_bytes(src, src_off, n)?
            .min(self.unmapped_bytes(dst, dst_off, n)?);
        let n = n.min(hole.saturating_add(MAX_CLONE_BYTES));
        let dst_limit = dst_off
            .checked_add(n)
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        if src.ino == dst.ino && src_off < dst_limit && dst_off < src_off + n {
            return Err(NxfsError::Invalid);
        }
        let mut done = 0;
        let mut most = self.reclaim_items_per_txn as u64;
        while done < n {
            // (Asked before: the attempt itself opens a batch, and leaves it empty.)
            let batch = self.store.in_txn();
            match self.clone_once(
                (src, src_off + done),
                (dst, dst_off + done),
                n - done,
                most,
                false,
            ) {
                Ok(m) => done += m,
                // Short of space: in smaller steps, and what the batch has freed helps.
                Err(NxfsError::NoSpace) if (most > 1 || batch) && !self.grouped => {
                    self.commit_batch()?;
                    most /= 4;
                }
                Err(e) if done == 0 || self.changes_lost() => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    /// Let `dst` use the blocks of `src` in a range in which both have the same data: the
    /// caller has compared it. Nothing else about `dst` changes, its times and privileges
    /// neither. What cannot be shared (compressed data of the source, or if either is inline)
    /// stays as it is.
    ///
    /// Returns how many bytes are done, shared or left alone. What is to be shared is checked
    /// once more, but where possible by the checksums only, which have 32 bits: fewer bytes than asked for, also
    /// none, if it differs behind them, or if it was a lot to read. The range has to be in both
    /// files, and of whole blocks, but for the last one if both files end there.
    pub fn dedupe_range(
        &mut self,
        src: InodeRef,
        src_off: u64,
        dst: InodeRef,
        dst_off: u64,
        len: u64,
    ) -> Result<u64> {
        /// Blocks that one call reads to compare them.
        const MAX_READ: u64 = 256;
        let block = BLOCK as u64;
        self.may_dedupe((src, src_off), (dst, dst_off), len)?;
        if self.inline_data(dst.ino)?.is_some() {
            return Ok(len);
        }
        let blocks = len.div_ceil(block);
        let (sb, db) = (src_off / block, dst_off / block);
        let (mut done, mut read) = (0, 0);
        let mut most = self.reclaim_items_per_txn as u64;
        while done < blocks && read < MAX_READ {
            // (Asked before, as in `clone_range`.)
            let batch = self.store.in_txn();
            let part = self.same_part(
                (src.ino, sb + done),
                (dst.ino, db + done),
                blocks - done,
                &mut read,
            );
            let r = part.and_then(|part| match part {
                Same::Leave(n) => Ok(n),
                Same::Differs => Ok(0),
                Same::Share(n) => {
                    let bytes = (n * block).min(len - done * block);
                    let (from, to) = (src_off + done * block, dst_off + done * block);
                    let n = self.clone_once((src, from), (dst, to), bytes, most, true)?;
                    Ok(n.div_ceil(block))
                }
            });
            match r {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(NxfsError::NoSpace) if (most > 1 || batch) && !self.grouped => {
                    self.commit_batch()?;
                    most /= 4;
                }
                Err(e) if done == 0 || self.changes_lost() => return Err(e),
                Err(_) => break,
            }
        }
        Ok((done * block).min(len))
    }

    /// (Out of line, as the next ones: less stack below `clone_once`.)
    #[inline(never)]
    fn may_dedupe(
        &self,
        (src, src_off): (InodeRef, u64),
        (dst, dst_off): (InodeRef, u64),
        len: u64,
    ) -> Result<()> {
        let block = BLOCK as u64;
        let (s, d) = (self.checked(src)?, self.checked(dst)?);
        if self.selected_is_encrypted() {
            return Err(NxfsError::NotSupported);
        }
        let ends = |off: u64, size: u64| off.checked_add(len).filter(|&end| end <= size);
        let (Some(src_end), Some(dst_end)) = (ends(src_off, s.size), ends(dst_off, d.size)) else {
            return Err(NxfsError::Invalid);
        };
        let whole = len.is_multiple_of(block) || src_end == s.size && dst_end == d.size;
        if !matches!(s.mode & S_IFMT, S_IFREG)
            || !matches!(d.mode & S_IFMT, S_IFREG)
            || !src_off.is_multiple_of(block)
            || !dst_off.is_multiple_of(block)
            || !whole
            || src.ino == dst.ino && src_off < dst_end && dst_off < src_end
        {
            return Err(NxfsError::Invalid);
        }
        Ok(())
    }

    /// What `dedupe_range` can do with the blocks from `sb` of `src` and `db` of `dst` on, at
    /// most `max`. `read`: counts the blocks that it had to read.
    #[inline(never)]
    fn same_part(
        &self,
        (src, sb): (u64, u64),
        (dst, db): (u64, u64),
        max: u64,
        read: &mut u64,
    ) -> Result<Same> {
        let (n, from) = self.part_of(src, sb, sb + max)?;
        let (m, to) = self.part_of(dst, db, db + max)?;
        let n = n.min(m);
        let start = |fb: u64, s: u64, e: &FileExtent| e.disk_start + (fb - s);
        let same = match (&from, &to) {
            // (A block for a hole would be no gain.)
            (Part::Copied, _) | (_, Part::Hole) => return Ok(Same::Leave(n)),
            (Part::Shared(s, a), Part::Shared(d, b)) => {
                let (a, b) = (start(sb, *s, a), start(db, *d, b));
                if a == b {
                    return Ok(Same::Leave(n));
                }
                self.same_checksums(a, b, n)?
            }
            _ => {
                let n = n.min(IO_RUN_BLOCKS);
                *read += n;
                self.same_blocks((src, sb), (dst, db), n)?
            }
        };
        Ok(match same {
            0 => Same::Differs,
            n => Same::Share(n),
        })
    }

    /// How many of the `n` blocks on the disk from `a` and from `b` on have the same
    /// checksums, up to the first that does not.
    fn same_checksums(&self, a: u64, b: u64, n: u64) -> Result<u64> {
        let (mut of_a, mut of_b) = (Vec::new(), Vec::new());
        self.store.csum_run(a, a + n, &mut of_a)?;
        self.store.csum_run(b, b + n, &mut of_b)?;
        if of_a.len() as u64 != n || of_b.len() as u64 != n {
            return Err(NxfsError::Corrupted);
        }
        let same = of_a.iter().zip(&of_b).take_while(|(a, b)| a == b);
        Ok(same.count() as u64)
    }

    /// The same for the data of two files.
    fn same_blocks(&self, a: (u64, u64), b: (u64, u64), n: u64) -> Result<u64> {
        let (mut of_a, mut of_b) = (self.try_take_io()?, try_boxed_zero_block()?);
        let mut same = 0;
        let r = loop {
            if same == n {
                break Ok(same);
            }
            let read = self
                .read_file_block_into(a.0, a.1 + same, &mut of_a)
                .and_then(|()| self.read_file_block_into(b.0, b.1 + same, &mut of_b));
            match read {
                Ok(()) if of_a == of_b => same += 1,
                Err(e) if same == 0 => break Err(e),
                _ => break Ok(same),
            }
        };
        self.put_io(of_a);
        r
    }

    /// Clone as much of `len` bytes as fits in one transaction, at most `most`
    /// extents; returns how much that was. `same`: for `dedupe_range`.
    fn clone_once(
        &mut self,
        (src, src_off): (InodeRef, u64),
        (dst, dst_off): (InodeRef, u64),
        len: u64,
        most: u64,
        same: bool,
    ) -> Result<u64> {
        let most = most.max(1);
        let to = dst_off.saturating_add(len).div_ceil(BLOCK as u64);
        self.shorten_tail(dst, to, u64::MAX, 0)?;
        let aligned = src_off.is_multiple_of(BLOCK as u64) && dst_off.is_multiple_of(BLOCK as u64);
        // Data in the tree is in the way of extents. Behind it, it goes into a block of its
        // own first; else the destination is copied, not shared.
        let mut inline = self.inline_data(dst.ino)?.is_some();
        if inline && aligned && dst_off != 0 {
            let cost = self.write_cost(dst.ino, 0, 1)?.0;
            self.txn(Class::Adding, cost.guessed(), |v| {
                let mut i = v.checked(dst)?;
                v.uninline(dst.ino, &mut i)?;
                v.put_inode(dst.ino, &mut i)
            })?;
            inline = false;
        }
        let copied = !aligned || inline;
        let last = !copied && self.shares_last_block(src, src_off, dst, dst_off, len)?;
        let (n, cost) = if copied {
            let blocks = (WRITE_TXN_BLOCKS / self.reclaim_items_per_txn as u64).max(1) * most;
            let n = len.min(blocks.min(WRITE_TXN_BLOCKS) * BLOCK as u64);
            let to = dst_off + n;
            let (b0, b1) = (dst_off / BLOCK as u64, to.div_ceil(BLOCK as u64));
            (n, self.write_cost(dst.ino, b0, b1)?.0)
        } else {
            self.clone_step((src.ino, src_off), (dst.ino, dst_off), len, last, most)?
        };
        self.txn(Class::Adding, cost.guessed(), |v| {
            let mut out = v.checked(dst)?;
            let end = dst_off + n;
            // Inside the last block nothing of a tail shows up (`shorten_tail`).
            if end.div_ceil(BLOCK as u64) > out.size.div_ceil(BLOCK as u64) {
                v.finish_tail(dst.ino, &mut out, end.div_ceil(BLOCK as u64))?;
            }
            if copied {
                v.copy_bytes_inner(src.ino, src_off, dst.ino, &mut out, dst_off, n)?;
            } else {
                let whole = match last && n == len {
                    true => n.next_multiple_of(BLOCK as u64),
                    false => n / BLOCK as u64 * BLOCK as u64,
                };
                let times = (out.mtime, out.ctime);
                v.clone_aligned_inner((src.ino, src_off), dst.ino, &mut out, dst_off, n, whole)?;
                if same {
                    (out.mtime, out.ctime) = times;
                }
            }
            if !same {
                v.strip_in(dst.ino, &mut out)?;
            }
            v.put_inode(dst.ino, &mut out)?;
            Ok(n)
        })
    }

    /// Whether an aligned clone that ends inside a block can share that block: both
    /// files end there. (Behind the end there are zeros.)
    fn shares_last_block(
        &self,
        src: InodeRef,
        src_off: u64,
        dst: InodeRef,
        dst_off: u64,
        len: u64,
    ) -> Result<bool> {
        Ok(!len.is_multiple_of(BLOCK as u64)
            && src_off + len == self.checked(src)?.size
            && dst_off + len >= self.checked(dst)?.size)
    }

    /// The part of an aligned clone for one transaction, and what it changes: at
    /// most `most` extents of the source are shared, as many of the destination
    /// replaced, and as large a part of `WRITE_TXN_BLOCKS` blocks copied. `last`:
    /// `shares_last_block`.
    fn clone_step(
        &mut self,
        (src, src_off): (u64, u64),
        (dst, dst_off): (u64, u64),
        len: u64,
        last: bool,
        most: u64,
    ) -> Result<(u64, Cost)> {
        let dst_run = match self.inode(dst) {
            Ok(i) if self.compress_on(&i) => IO_RUN_BLOCKS.min(COMPRESS_MAX_BLOCKS),
            _ => IO_RUN_BLOCKS,
        };
        let copied = (WRITE_TXN_BLOCKS / self.reclaim_items_per_txn as u64).max(1) * most;
        let whole = match last {
            true => len.div_ceil(BLOCK as u64),
            false => len / BLOCK as u64,
        };
        let sb = src_off / BLOCK as u64;
        let (mut n, mut shared, mut holes, mut copies, mut copied_runs) = (0, 0, 0, 0, 0);
        while n < whole && shared < most && holes < most && copies < copied && copied_runs < most {
            let (blocks, part) = match self.part_of(src, sb + n, sb + whole) {
                // Up to there it can be done.
                Err(NxfsError::Io) if n > 0 => break,
                r => r?,
            };
            n += match part {
                Part::Shared(..) => {
                    shared += 1;
                    blocks
                }
                Part::Hole => {
                    holes += 1;
                    blocks
                }
                Part::Copied => {
                    let blocks = blocks.min(copied - copies);
                    copies += blocks;
                    copied_runs += blocks.div_ceil(dst_run);
                    blocks
                }
            };
        }
        // A part of a block is copied.
        let db = dst_off / BLOCK as u64;
        if !last && n == whole && !len.is_multiple_of(BLOCK as u64) && copies < copied {
            match self.extent_at(src, sb + n) {
                Err(NxfsError::Io) if n > 0 => {}
                r => {
                    r?;
                    if !(self.is_hole(src, sb + n)? && self.is_hole(dst, db + n)?) {
                        copies += 1;
                        copied_runs += 1;
                    }
                    n += 1;
                }
            }
        }
        let mut replaced = 0;
        let mut at = db;
        while let Some((fb, e)) = self.next_extent(dst, at, db + n)? {
            if replaced == most {
                n = fb - db;
                break;
            }
            replaced += 1;
            let next = fb.saturating_add(e.lblocks());
            if next <= at {
                return Err(NxfsError::Corrupted);
            }
            at = next;
        }
        let mut cost = Cost {
            extents: shared,
            ..Cost::items(shared, shared)
        };
        cost = cost + Cost::punched(replaced) + Cost::INODE + self.strip_cost(dst)?;
        if copies > 0 {
            let pieces = copies.min(copied_runs.max(copies.div_ceil(dst_run)) + 4);
            cost = cost + Cost::write(copies, pieces, 0);
        }
        Ok(((n * BLOCK as u64).min(len), cost))
    }

    /// What to do with block `fb` of the source, and for how many blocks before `end`
    /// it is the same.
    fn part_of(&self, ino: u64, fb: u64, end: u64) -> Result<(u64, Part)> {
        if let Some((s, e)) = self.extent_at(ino, fb)? {
            let left = s.saturating_add(e.lblocks()).min(end).saturating_sub(fb);
            let part = match e.compression {
                0 => Part::Shared(s, e),
                _ => Part::Copied,
            };
            return Ok((left.clamp(1, MAX_WRITE_RUN), part));
        }
        let next = match self.next_extent(ino, fb, end)? {
            None => end,
            Some((s, e)) if s <= fb && e.kind == EXT_PREALLOC => {
                s.saturating_add(e.lblocks()).min(end)
            }
            Some((s, _)) => s,
        };
        Ok(match next.saturating_sub(fb) {
            // (Data inside the inode's items.)
            0 => (1, Part::Copied),
            n => (n, Part::Hole),
        })
    }

    /// Whether nothing is stored for a block: inside the inode, or lost, is no hole.
    fn is_hole(&self, ino: u64, fb: u64) -> Result<bool> {
        Ok(self.next_extent(ino, fb, fb + 1)?.is_none())
    }

    /// How many of the `len` bytes behind `off` come before the first extent of the
    /// file, whether that has data or is preallocated. 0 if `off` is inside a block.
    pub fn unmapped_bytes(&self, r: InodeRef, off: u64, len: u64) -> Result<u64> {
        self.checked(r)?;
        let block = BLOCK as u64;
        if !off.is_multiple_of(block) {
            return Ok(0);
        }
        let end = off.saturating_add(len).div_ceil(block);
        Ok(match self.next_extent(r.ino, off / block, end)? {
            Some((s, _)) => s.saturating_mul(block).saturating_sub(off).min(len),
            None => len,
        })
    }

    /// The extent that maps file block `fb`, or else the first one between it
    /// and block `end`.
    pub(crate) fn next_extent(
        &self,
        ino: u64,
        fb: u64,
        end: u64,
    ) -> Result<Option<(u64, FileExtent)>> {
        if let Some(x) = self.extent_any_at(ino, fb)? {
            return Ok(Some(x));
        }
        let at = |fb: u64| Key::new(ino, T_EXTENT_DATA, fb.saturating_mul(BLOCK as u64));
        match self.store.first_in_shared(SV, &at(fb), &at(end))? {
            Some((k, v)) => Ok(Some((extent_block(&k)?, FileExtent::decode(&v)?))),
            None => Ok(None),
        }
    }

    fn copy_bytes_inner(
        &mut self,
        src: u64,
        src_off: u64,
        dst_ino: u64,
        dst: &mut InodeItem,
        dst_off: u64,
        len: u64,
    ) -> Result<()> {
        let mut done = 0u64;
        let max = IO_RUN_BLOCKS * BLOCK as u64;
        while done < len {
            let pos = src_off + done;
            let take = (len - done).min(max) as usize;
            let mut data = Vec::new();
            data.try_reserve_exact(take).map_err(|_| no_mem())?;
            data.resize(take, 0);
            let mut blk = self.try_take_io()?;
            let copy_res = (|| -> Result<()> {
                let mut copied = 0usize;
                while copied < take {
                    let at = pos + copied as u64;
                    self.read_file_block_into(src, at / BLOCK as u64, &mut blk)?;
                    let bo = (at % BLOCK as u64) as usize;
                    let n = (BLOCK - bo).min(take - copied);
                    data[copied..copied + n].copy_from_slice(&blk[bo..bo + n]);
                    copied += n;
                }
                Ok(())
            })();
            if self.selected_is_encrypted() {
                blk.as_mut_slice().zeroize();
            }
            self.put_io(blk);
            copy_res?;
            self.write_inner(dst_ino, dst, dst_off + done, &data)?;
            done += take as u64;
        }
        Ok(())
    }

    /// `whole`: `len` without the part of the last block that is to be copied, in whole
    /// blocks.
    fn clone_aligned_inner(
        &mut self,
        (src, src_off): (u64, u64),
        dst_ino: u64,
        dst: &mut InodeItem,
        dst_off: u64,
        len: u64,
        whole: u64,
    ) -> Result<()> {
        let block = BLOCK as u64;
        let end = dst_off.checked_add(whole).ok_or(NxfsError::FileTooLarge)?;
        let b0 = dst_off / block;
        let b1 = end / block;
        if b1 > b0 {
            let freed = self.punch(dst_ino, b0, b1)?;
            dst.blocks = dst.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
        }
        let mut left = whole;
        let mut src_at = src_off;
        let mut dst_at = dst_off;

        while left != 0 {
            let sb = src_at / block;
            let (blocks, part) = self.part_of(src, sb, sb + left / block)?;
            let bytes = blocks * block;
            if let Part::Shared(s, extent) = part {
                let mut mapped = extent.part(sb - s, blocks)?;
                let m = mapped.mapping().ok_or(NxfsError::Corrupted)?;
                self.store.add_data_ref(&m, None, 1)?;
                mapped.generation = self.store.txn_gen();
                self.store.insert(
                    SV,
                    Key::new(dst_ino, T_EXTENT_DATA, dst_at),
                    &mapped.encode(),
                )?;
                dst.blocks = dst.blocks.checked_add(blocks).ok_or(NxfsError::Corrupted)?;
            } else if let Part::Copied = part {
                // (What is shared already is no rest of a truncate: `expose`.)
                dst.size = dst.size.max(dst_at);
                let bytes = bytes.min(dst_off + len - dst_at);
                self.copy_bytes_inner(src, src_at, dst_ino, dst, dst_at, bytes)?;
            }
            src_at += bytes;
            dst_at += bytes;
            left -= bytes;
        }
        let tail = len.saturating_sub(whole);
        if tail != 0 && !(self.is_hole(src, src_at / block)? && self.is_hole(dst_ino, b1)?) {
            dst.size = dst.size.max(dst_at);
            self.copy_bytes_inner(src, src_at, dst_ino, dst, dst_at, tail)?;
        }
        dst.size = dst.size.max(dst_off + len);
        dst.mtime = self.now;
        dst.ctime = self.now;
        Ok(())
    }

    /// What a write to file blocks [b0, b1) changes, and whether all of them are
    /// preallocated.
    pub(crate) fn write_cost(&mut self, ino: u64, b0: u64, b1: u64) -> Result<(Cost, bool)> {
        /// New pieces that a write of several blocks may be made of, beside one for
        /// each run or compressed piece.
        const SOME: u64 = 4;
        let blocks = b1 - b0;
        // (A member of a pool can have failed since the last call.)
        if !self.is_read_only() && !self.store.needs_remount() {
            self.store.refresh_blocked();
        }
        let Ready {
            blocks: ready,
            mappings,
            others,
        } = self.prealloc_blocks_in(ino, b0, b1)?;
        let ready = ready.min(blocks);
        let mut cost = Cost::INODE + self.strip_cost(ino)?;
        if self.can_be_inline(ino) {
            // It stays inside, or first goes into a block.
            cost = cost + Cost::INLINE + Cost::written(1, 1);
        }
        if ready > 0 {
            cost = cost + Cost::convert(ready, mappings);
        }
        if ready < blocks {
            let n = blocks - ready;
            let run = match self.inode(ino) {
                Ok(i) if self.compress_on(&i) => COMPRESS_MAX_BLOCKS,
                _ => MAX_WRITE_RUN,
            };
            // (Each preallocated extent ends a run: `new_run`.)
            let pieces = n.min(n.div_ceil(run) + mappings + SOME);
            cost = cost + Cost::write(n, pieces, others);
        }
        if blocks > 1 {
            cost = cost.guessed();
        }
        Ok((cost, blocks > 0 && ready == blocks))
    }
}
