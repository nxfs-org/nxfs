// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// How much is stored uncompressed after a chunk that LZ4 did not make smaller,
/// before the next chunk is tried. It doubles each time: data that does not
/// compress neither ends up in many small extents nor is tried chunk by chunk.
struct PlainPieces(u64);

impl PlainPieces {
    fn new() -> Self {
        Self(COMPRESS_MAX_BLOCKS)
    }

    fn next(&mut self, want: u64) -> u64 {
        let n = self.0.min(want);
        self.0 = (self.0 * 2).min(MAX_WRITE_RUN);
        n
    }
}

impl<D: BlockDevice> Volume<D> {
    /// Write `data` at `off`. A write of up to `WRITE_TXN_BLOCKS` blocks is
    /// one transaction. A larger one, or one that has no room as a whole, is
    /// split at block boundaries into several, so memory and the up-front space
    /// check stay bounded however big the caller's buffer is (G7b). If a later piece fails, the pieces already committed stay
    /// and the call returns their byte count (a short write); the error is
    /// returned only when nothing was written.
    pub fn write_at(&mut self, r: InodeRef, off: u64, data: &[u8]) -> Result<usize> {
        if data.is_empty() {
            self.checked(r)?;
            return Ok(0);
        }
        let end = off
            .checked_add(data.len() as u64)
            .filter(|&e| e <= i64::MAX as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        let (mut done, mut most) = (0usize, WRITE_TXN_BLOCKS);
        while done < data.len() {
            let pos = off + done as u64;
            let piece_end = ((pos / BLOCK as u64 + most) * BLOCK as u64).min(end);
            let len = (piece_end - pos) as usize;
            match self.write_once(r, pos, &data[done..done + len]) {
                Ok(n) => done += n,
                // Short of space: as much as there is room for.
                Err(NxfsError::NoSpace)
                    if !self.grouped && len > (BLOCK as u64 - pos % BLOCK as u64) as usize =>
                {
                    most = (piece_end.div_ceil(BLOCK as u64) - pos / BLOCK as u64) / 2;
                }
                // A failed commit may have taken the first pieces with it.
                Err(e) if done == 0 || self.changes_lost() => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    /// One write transaction (at most `WRITE_TXN_BLOCKS` blocks when called
    /// from `write_at`'s split).
    pub(super) fn write_once(&mut self, r: InodeRef, off: u64, data: &[u8]) -> Result<usize> {
        self.write_call(r, off, data.len() as u64, false, |v, i| {
            v.write_to(r.ino, i, off, data)
        })
    }

    /// The transaction of a write of `len` bytes at `off`, which `f` does.
    /// `promised`: it was accepted before (`write_cached`).
    pub(super) fn write_call<T>(
        &mut self,
        r: InodeRef,
        off: u64,
        len: u64,
        promised: bool,
        mut f: impl FnMut(&mut Self, InodeItem) -> Result<T>,
    ) -> Result<T> {
        let (b0, b1) = (off / BLOCK as u64, (off + len).div_ceil(BLOCK as u64));
        // Nor may a write into preallocated blocks fail because the volume is
        // full (`fallocate`): its tree nodes may use what deletions need.
        let (cost, reserved) = self.write_cost(r.ino, b0, b1)?;
        let class = match promised || reserved {
            true => Class::Giving,
            false => Class::Adding,
        };
        let mut again = !self.grouped;
        loop {
            // Almost no write exposes much of a truncate tail: the write finds out
            // itself, before it changes anything, and is then done again.
            let mut tail = false;
            let batch = self.store.in_txn();
            let res = self.txn(class, cost, |v| {
                let i = v.writable(r)?;
                if b0 > i.size.div_ceil(BLOCK as u64) && !v.tail_fits(r.ino, &i, b0, &cost)? {
                    tail = true;
                    return Err(NxfsError::NoSpace);
                }
                f(v, i)
            });
            if !again || !matches!(res, Err(NxfsError::NoSpace)) || !(tail || batch) {
                return res;
            }
            again = false;
            // What the batch has freed can be used once it is committed.
            self.commit_batch()?;
            if tail {
                self.shorten_tail(r, b0, b0, 0)?;
            }
        }
    }

    /// The inode of a regular file.
    pub(super) fn writable(&self, r: InodeRef) -> Result<InodeItem> {
        let i = self.checked(r)?;
        if i.is_dir() {
            return Err(NxfsError::IsDir);
        }
        if i.mode & S_IFMT != S_IFREG {
            return Err(NxfsError::Invalid);
        }
        Ok(i)
    }

    /// `write_once` inside the transaction.
    fn write_to(&mut self, ino: u64, mut i: InodeItem, off: u64, data: &[u8]) -> Result<usize> {
        let end = off + data.len() as u64;
        if let Some(old) = self.inline_write_data(ino, &i, end)? {
            self.write_inline(ino, &mut i, off, data, old)?;
        } else {
            self.write_inner(ino, &mut i, off, data)?;
        }
        self.strip_in(ino, &mut i)?;
        self.put_inode(ino, &mut i)?;
        Ok(data.len())
    }

    /// Convert a preallocated extent range in place (`write_inner` helper,
    /// kept out of line so its locals stay off plain CoW writes).
    #[inline(never)]
    fn write_prealloc_plain(
        &mut self,
        ctx: &WriteCtx<'_>,
        fb: u64,
        b1: u64,
        s: u64,
        e: &FileExtent,
    ) -> Result<u64> {
        // Before anything is written over blocks that may be somebody else's.
        let m = e.mapping().ok_or(NxfsError::Corrupted)?;
        self.store.mapped_extent(&m, None)?;
        let ext_end = s + e.lblocks();
        let n = ext_end.min(b1) - fb;
        let first = e.disk_start + (fb - s);
        let mut crcs = try_vec_with_capacity(n as usize)?;
        for j in 0..n {
            let blk = fb + j;
            self.prepare_write_block(ctx.ino, blk, ctx.old_size, ctx.off, ctx.end, ctx.data)?;
            self.store
                .write_prealloc_block(first + j, io(&mut self.io_block))?;
            crcs.push(crc32c(io(&mut self.io_block).as_ref()));
        }
        self.csum_insert(first, &crcs)?;
        let tg = self.store.txn_gen();
        // (What stays in front keeps its key, and so does what is all written.)
        if s < fb {
            let p = e.part(0, fb - s)?;
            self.store.insert(
                SV,
                Key::new(ctx.ino, T_EXTENT_DATA, s * BLOCK as u64),
                &p.encode(),
            )?;
        }
        let mut w = e.part(fb - s, n)?;
        w.kind = EXT_REGULAR;
        w.generation = tg;
        self.store.insert(
            SV,
            Key::new(ctx.ino, T_EXTENT_DATA, fb * BLOCK as u64),
            &w.encode(),
        )?;
        if fb + n < ext_end {
            let p = e.part(fb + n - s, ext_end - fb - n)?;
            self.store.insert(
                SV,
                Key::new(ctx.ino, T_EXTENT_DATA, (fb + n) * BLOCK as u64),
                &p.encode(),
            )?;
        }
        // One item became up to three items mapping the same data
        // extent: each counts as a reference.
        let pieces = 1 + i64::from(s < fb) + i64::from(fb + n < ext_end);
        if pieces > 1 {
            self.store.add_ref(e.disk_start, pieces - 1)?;
        }
        Ok(n)
    }

    /// Compress and write up to `COMPRESS_MAX_BLOCKS` blocks (`write_inner`
    /// helper, kept out of line so LZ4 buffers stay off uncompressed writes).
    #[inline(never)]
    fn write_compressed_plain(
        &mut self,
        ctx: &WriteCtx<'_>,
        i: &mut InodeItem,
        fb: u64,
        n: u64,
        hint: Option<u64>,
        crcs: &mut Vec<u32>,
    ) -> Result<bool> {
        let mut raw = try_vec_with_capacity(n as usize * BLOCK)?;
        for j in 0..n {
            let blk = fb + j;
            self.prepare_write_block(ctx.ino, blk, ctx.old_size, ctx.off, ctx.end, ctx.data)?;
            raw.extend_from_slice(io(&mut self.io_block).as_ref());
        }
        let mut comp = try_vec_zeroed(raw.len())?;
        let Some(clen) = crate::lz4::compress_block(&raw, &mut comp) else {
            return Ok(false);
        };
        let stored = ((COMPRESS_HDR + clen) as u64).div_ceil(BLOCK as u64);
        if stored >= n {
            return Ok(false);
        }
        let backref = BackRef::Data {
            subvol: self.store.selected(),
            ino: ctx.ino,
            offset: fb * BLOCK as u64,
        };
        let Some(ds) = contig(self.store.alloc_data_contig(stored, hint, backref))? else {
            return Ok(false);
        };
        let mut buf = try_vec_zeroed((stored as usize) * BLOCK)?;
        put_u32(&mut buf, 0, raw.len() as u32);
        put_u32(&mut buf, 4, clen as u32);
        buf[COMPRESS_HDR..COMPRESS_HDR + clen].copy_from_slice(&comp[..clen]);
        crcs.clear();
        crcs.try_reserve(stored as usize).map_err(|_| no_mem())?;
        for block in buf.as_chunks::<BLOCK>().0 {
            crcs.push(crc32c(block));
        }
        self.store.write_data_run(ds, &buf)?;
        self.csum_insert(ds, crcs)?;
        let freed = self.punch(ctx.ino, fb, fb + n)?;
        let e = FileExtent::compressed(ds, stored, n, self.store.txn_gen());
        self.store.insert(
            SV,
            Key::new(ctx.ino, T_EXTENT_DATA, fb * BLOCK as u64),
            &e.encode(),
        )?;
        i.blocks = i
            .blocks
            .checked_add(n)
            .and_then(|b| b.checked_sub(freed))
            .ok_or(NxfsError::Corrupted)?;
        Ok(true)
    }

    /// Write `data` at `off` inside the running transaction, updating the
    /// in-memory inode (size, blocks, times); the caller stores it.
    pub(crate) fn write_inner(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        off: u64,
        data: &[u8],
    ) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.selected_is_encrypted() {
            return self.write_inner_enc(ino, i, off, data);
        }
        let end = off
            .checked_add(data.len() as u64)
            .filter(|&e| e <= i64::MAX as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        self.uninline(ino, i)?;
        // Growth rule (FORMAT 7.5): with a pending tail marker,
        // blocks at or past the old EOF block are tail; free the exposed hole
        // before the write and build written blocks there from zeros. Without
        // a marker, extents past EOF are only preallocated ones, which
        // read as zeros and stay.
        let old_size = i.size;
        let b0 = off / BLOCK as u64;
        self.expose(ino, i, old_size.div_ceil(BLOCK as u64), b0)?;
        let b1 = end.div_ceil(BLOCK as u64);
        let ctx = WriteCtx {
            ino,
            old_size,
            off,
            end,
            data,
        };
        let mut fb = b0;
        let mut run = Vec::new();
        let mut crcs = Vec::new();
        let mut plain = PlainPieces::new();
        while fb < b1 {
            // Writing into a preallocated range converts it in place: the
            // reserved blocks are written directly (no committed state reads
            // them) and the extent is split into written / unwritten parts.
            // Another one is written below, like ordinary data.
            if let Some((s, e)) = self.extent_any_at(ino, fb)?
                && self.written_in_place(&e)
            {
                let n = self.write_prealloc_plain(&ctx, fb, b1, s, &e)?;
                fb += n;
                continue;
            }
            let want = self.new_run(ino, fb, (b1 - fb).min(MAX_WRITE_RUN))?;
            let hint = self.hint_at(ino, fb)?;
            let backref = BackRef::Data {
                subvol: self.store.selected(),
                ino,
                offset: fb * BLOCK as u64,
            };
            // LZ4: a chunk of up to 16 blocks is stored compressed
            // when that saves at least one block.
            let plain_want = if self.compress_on(i) && want >= 2 {
                let n = want.min(COMPRESS_MAX_BLOCKS);
                if self.write_compressed_plain(&ctx, i, fb, n, hint, &mut crcs)? {
                    fb += n;
                    plain = PlainPieces::new();
                    continue;
                }
                plain.next(want)
            } else {
                want
            };
            let (ds, n) = self.store.alloc_data(plain_want, hint, backref)?;
            run.clear();
            crcs.clear();
            crcs.try_reserve_exact(n as usize).map_err(|_| no_mem())?;
            // Blocks the caller's data covers whole are written from there;
            // only the others go through a buffer. A short stretch is
            // buffered too, so that a small write stays one device call.
            let bs = BLOCK as u64;
            let mut whole = off.div_ceil(bs).max(fb)..(end / bs).min(fb + n);
            if whole.end.saturating_sub(whole.start) < MIN_DIRECT_BLOCKS {
                whole = fb + n..fb + n;
            }
            for part in [fb..whole.start, whole.clone(), whole.end..fb + n] {
                if part.is_empty() {
                    continue;
                }
                if part == whole {
                    let at = (part.start * bs - off) as usize;
                    let bytes = &data[at..at + (part.end - part.start) as usize * BLOCK];
                    let mut to = ds + (part.start - fb);
                    for piece in bytes.chunks(IO_RUN_BLOCKS as usize * BLOCK) {
                        crcs.extend(piece.as_chunks::<BLOCK>().0.iter().map(|b| crc32c(b)));
                        self.store.write_data_run(to, piece)?;
                        to += (piece.len() / BLOCK) as u64;
                    }
                    continue;
                }
                // Sized once, never by doubling; a fragmented heap shortens
                // the run (`reserve_run`) instead of failing the write.
                let room = reserve_run(&mut run, (part.end - part.start).min(IO_RUN_BLOCKS))?;
                for blk in part.clone() {
                    self.prepare_write_block(ino, blk, old_size, off, end, data)?;
                    crcs.push(crc32c(io(&mut self.io_block).as_ref()));
                    run.extend_from_slice(io(&mut self.io_block).as_ref());
                    let blocks = (run.len() / BLOCK) as u64;
                    if blocks == room || blk + 1 == part.end {
                        self.store
                            .write_data_run(ds + (blk + 1 - blocks - fb), &run)?;
                        run.clear();
                    }
                }
            }
            self.csum_insert(ds, &crcs)?;
            let freed = self.punch(ino, fb, fb + n)?;
            let e = FileExtent::written(ds, n, self.store.txn_gen());
            self.store.insert(
                SV,
                Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64),
                &e.encode(),
            )?;
            i.blocks = i
                .blocks
                .checked_add(n)
                .and_then(|b| b.checked_sub(freed))
                .ok_or(NxfsError::Corrupted)?;
            fb += n;
        }
        i.size = i.size.max(end);
        self.stamp_write(i);
        Ok(())
    }

    /// Encrypted counterpart of `write_inner` (ENCRYPTION 7
    /// and 8): encrypts every written data block (prealloc in-place
    /// conversion, LZ4 compressed extents, and uncompressed CoW runs), records
    /// `CRC32C(ciphertext)` in `CSUM_TREE` and detached 16-byte GCM-SIV tags
    /// in the root's tag tree. Out-of-line so plain `write_inner` pays zero
    /// stack overhead.
    #[inline(never)]
    fn write_inner_enc(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        off: u64,
        data: &[u8],
    ) -> Result<()> {
        let end = off
            .checked_add(data.len() as u64)
            .filter(|&e| e <= i64::MAX as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        self.uninline(ino, i)?;
        let root = self.store.selected();
        let old_size = i.size;
        let b0 = off / BLOCK as u64;
        self.expose(ino, i, old_size.div_ceil(BLOCK as u64), b0)?;
        let b1 = end.div_ceil(BLOCK as u64);
        let mut fb = b0;
        let mut run = Vec::new();
        let mut crcs = Vec::new();
        let mut tags: Vec<[u8; TAG_LEN]> = Vec::new();
        let mut plain = PlainPieces::new();
        while fb < b1 {
            // In-place conversion of unwritten EXT_PREALLOC extents: encrypt
            // each written block with `tg`, the generation of the written piece.
            // What stays unwritten keeps its own (ENCRYPTION 7).
            if let Some((s, e)) = self.extent_any_at(ino, fb)?
                && self.written_in_place(&e)
            {
                // Before anything is written over blocks that may be somebody
                // else's.
                let m = e.mapping().ok_or(NxfsError::Corrupted)?;
                self.store.mapped_extent(&m, Some(root))?;
                let ext_end = s + e.lblocks();
                let n = ext_end.min(b1) - fb;
                let first = e.disk_start + (fb - s);
                let tg = self.store.txn_gen();
                crcs.clear();
                tags.clear();
                crcs.try_reserve_exact(n as usize).map_err(|_| no_mem())?;
                tags.try_reserve_exact(n as usize).map_err(|_| no_mem())?;
                for j in 0..n {
                    let blk_idx = fb + j;
                    self.prepare_write_block(ino, blk_idx, old_size, off, end, data)?;
                    let blk = io(&mut self.io_block);
                    let tag = self.store.seal_data_block_for(root, first + j, tg, blk)?;
                    let crc = crc32c(blk.as_ref());
                    self.store.write_prealloc_block(first + j, blk)?;
                    crcs.push(crc);
                    tags.push(tag);
                }
                self.csum_insert(first, &crcs)?;
                self.store.tag_insert(root, first, &tags)?;
                if s < fb {
                    let p = e.part(0, fb - s)?;
                    self.store.insert(
                        SV,
                        Key::new(ino, T_EXTENT_DATA, s * BLOCK as u64),
                        &p.encode(),
                    )?;
                }
                let mut w = e.part(fb - s, n)?;
                w.kind = EXT_REGULAR;
                w.generation = tg;
                self.store.insert(
                    SV,
                    Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64),
                    &w.encode(),
                )?;
                if fb + n < ext_end {
                    let p = e.part(fb + n - s, ext_end - fb - n)?;
                    self.store.insert(
                        SV,
                        Key::new(ino, T_EXTENT_DATA, (fb + n) * BLOCK as u64),
                        &p.encode(),
                    )?;
                }
                let pieces = 1 + i64::from(s < fb) + i64::from(fb + n < ext_end);
                if pieces > 1 {
                    self.store.add_ref(e.disk_start, pieces - 1)?;
                }
                fb += n;
                continue;
            }
            let want = self.new_run(ino, fb, (b1 - fb).min(MAX_WRITE_RUN))?;
            let hint = self.hint_at(ino, fb)?;
            let backref = self.store.data_backref(ino, fb * BLOCK as u64);
            // LZ4 before encryption when `CRYPT_FLAG_LZ4` is enabled on the root.
            let plain_want = if self.compress_on(i) && want >= 2 {
                let n = want.min(COMPRESS_MAX_BLOCKS);
                let mut raw = Vec::new();
                raw.try_reserve_exact(n as usize * BLOCK)
                    .map_err(|_| no_mem())?;
                for j in 0..n {
                    let blk_idx = fb + j;
                    if let Err(e) = self.prepare_write_block(ino, blk_idx, old_size, off, end, data)
                    {
                        raw.as_mut_slice().zeroize();
                        return Err(e);
                    }
                    raw.extend_from_slice(io(&mut self.io_block).as_ref());
                }
                io(&mut self.io_block).zeroize();
                let mut comp = Vec::new();
                if comp.try_reserve_exact(raw.len()).is_err() {
                    raw.as_mut_slice().zeroize();
                    return Err(no_mem());
                }
                comp.resize(raw.len(), 0);
                let clen_opt = crate::lz4::compress_block(&raw, &mut comp);
                let raw_len = raw.len();
                raw.as_mut_slice().zeroize();
                if let Some(clen) = clen_opt {
                    let stored = ((COMPRESS_HDR + clen) as u64).div_ceil(BLOCK as u64);
                    let ds = if stored < n {
                        match contig(self.store.alloc_data_contig(stored, hint, backref)) {
                            Ok(ds) => ds,
                            Err(e) => {
                                comp.as_mut_slice().zeroize();
                                return Err(e);
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(ds) = ds {
                        let tg = self.store.txn_gen();
                        crcs.clear();
                        tags.clear();
                        if crcs.try_reserve_exact(stored as usize).is_err()
                            || tags.try_reserve_exact(stored as usize).is_err()
                        {
                            comp.as_mut_slice().zeroize();
                            return Err(no_mem());
                        }
                        let mut buf = Vec::new();
                        if buf.try_reserve_exact((stored as usize) * BLOCK).is_err() {
                            comp.as_mut_slice().zeroize();
                            return Err(no_mem());
                        }
                        buf.resize((stored as usize) * BLOCK, 0);
                        put_u32(&mut buf, 0, raw_len as u32);
                        put_u32(&mut buf, 4, clen as u32);
                        buf[COMPRESS_HDR..COMPRESS_HDR + clen].copy_from_slice(&comp[..clen]);
                        comp.as_mut_slice().zeroize();
                        for (j, block) in buf.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
                            let tag =
                                match self
                                    .store
                                    .seal_data_block_for(root, ds + j as u64, tg, block)
                                {
                                    Ok(t) => t,
                                    Err(e) => {
                                        buf.as_mut_slice().zeroize();
                                        return Err(e);
                                    }
                                };
                            crcs.push(crc32c(block.as_ref()));
                            tags.push(tag);
                        }
                        self.store.write_data_run(ds, &buf)?;
                        self.csum_insert(ds, &crcs)?;
                        self.store.tag_insert(root, ds, &tags)?;
                        let freed = self.punch(ino, fb, fb + n)?;
                        let e = FileExtent::compressed(ds, stored, n, tg);
                        self.store.insert(
                            SV,
                            Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64),
                            &e.encode(),
                        )?;
                        i.blocks = i
                            .blocks
                            .checked_add(n)
                            .and_then(|b| b.checked_sub(freed))
                            .ok_or(NxfsError::Corrupted)?;
                        fb += n;
                        plain = PlainPieces::new();
                        continue;
                    }
                }
                comp.as_mut_slice().zeroize();
                plain.next(want)
            } else {
                want
            };
            let (ds, n) = self.store.alloc_data(plain_want, hint, backref)?;
            let tg = self.store.txn_gen();
            run.clear();
            crcs.clear();
            tags.clear();
            let run_blocks = reserve_run(&mut run, n.min(IO_RUN_BLOCKS))?;
            crcs.try_reserve_exact(n as usize).map_err(|_| no_mem())?;
            tags.try_reserve_exact(n as usize).map_err(|_| no_mem())?;
            for j in 0..n {
                let blk_idx = fb + j;
                self.prepare_write_block(ino, blk_idx, old_size, off, end, data)?;
                let blk = io(&mut self.io_block);
                let tag = self.store.seal_data_block_for(root, ds + j, tg, blk)?;
                crcs.push(crc32c(blk.as_ref()));
                tags.push(tag);
                run.extend_from_slice(blk.as_ref());
                if run.len() == run_blocks as usize * BLOCK || j + 1 == n {
                    let first = j + 1 - (run.len() / BLOCK) as u64;
                    self.store.write_data_run(ds + first, &run)?;
                    run.clear();
                }
            }
            self.csum_insert(ds, &crcs)?;
            self.store.tag_insert(root, ds, &tags)?;
            let freed = self.punch(ino, fb, fb + n)?;
            let e = FileExtent::written(ds, n, tg);
            self.store.insert(
                SV,
                Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64),
                &e.encode(),
            )?;
            i.blocks = i
                .blocks
                .checked_add(n)
                .and_then(|b| b.checked_sub(freed))
                .ok_or(NxfsError::Corrupted)?;
            fb += n;
        }
        i.size = i.size.max(end);
        self.stamp_write(i);
        Ok(())
    }
}
