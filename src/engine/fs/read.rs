// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::window::Checksums;

impl<D: BlockDevice> Volume<D> {
    /// Read one file block (zeros for holes), verifying its checksum.
    #[cfg_attr(not(test), allow(dead_code))]
    fn read_file_block(&self, ino: u64, fb: u64) -> Result<[u8; BLOCK]> {
        let mut b = [0u8; BLOCK];
        self.read_file_block_into(ino, fb, &mut b)?;
        Ok(b)
    }

    /// Read, CRC-verify, authenticate, and decrypt one encrypted data block
    /// of the selected encryption root into `out`.
    #[inline(never)]
    pub(crate) fn read_enc_block_into(
        &self,
        pb: u64,
        write_gen: u64,
        out: &mut [u8; BLOCK],
    ) -> Result<()> {
        let root = self.store.selected();
        let Some(c) = self.csum_get(pb)? else {
            out.zeroize();
            return Err(NxfsError::Corrupted);
        };
        let Some(tag) = self.store.tag_get_shared(root, pb)? else {
            out.zeroize();
            return Err(NxfsError::Corrupted);
        };
        self.store
            .read_verified_encrypted_into(root, pb, c, write_gen, &tag, out)
    }

    /// Read, CRC-verify, authenticate, and decrypt a contiguous run of
    /// encrypted data blocks of the selected encryption root into `out`.
    #[inline(never)]
    fn read_enc_run_into(
        &self,
        physical: u64,
        blocks: u64,
        crcs: &[u32],
        write_gen: u64,
        out: &mut [u8],
    ) -> Result<()> {
        let root = self.store.selected();
        let end = physical.checked_add(blocks).ok_or(NxfsError::Corrupted)?;
        let tags = self
            .store
            .tag_run(root, physical, end)
            .inspect_err(|_| out.zeroize())?;
        self.store
            .read_verified_encrypted_run(root, physical, crcs, write_gen, &tags, out)
    }

    fn read_inline_into(&self, ino: u64, out: &mut [u8; BLOCK]) -> Result<()> {
        self.store
            .get_with_shared(SV, &Key::new(ino, T_EXTENT_DATA, 0), |v| {
                if let Some(v) = v {
                    let e = FileExtent::parse(v)?;
                    if e.kind == EXT_INLINE {
                        out[..e.inline.len()].copy_from_slice(e.inline);
                    }
                }
                Ok(())
            })
    }

    /// File block `fb` of `ino` into `out`: a hole or inline data, a block
    /// of a compressed extent, or a verified data block.
    pub(crate) fn read_file_block_into(
        &self,
        ino: u64,
        fb: u64,
        out: &mut [u8; BLOCK],
    ) -> Result<()> {
        match self.extent_at(ino, fb)? {
            None => {
                out.fill(0);
                if fb == 0 {
                    self.read_inline_into(ino, out)?;
                }
                Ok(())
            }
            Some((s, e)) => {
                if e.compression != 0 {
                    return self.read_packed(&e, fb - s, 0, out);
                }
                let pb = e
                    .disk_start
                    .checked_add(fb - s)
                    .ok_or(NxfsError::Corrupted)?;
                if self.selected_is_encrypted() {
                    return self.read_enc_block_into(pb, e.generation, out);
                }
                let c = self.csum_get(pb)?.ok_or(NxfsError::Corrupted)?;
                self.store.read_verified_into(pb, c, out)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn test_prealloc_blocks(&mut self, r: InodeRef, b0: u64, b1: u64) -> u64 {
        self.prealloc_blocks_in(r.ino, b0, b1).unwrap().blocks
    }

    #[cfg(test)]
    pub(crate) fn test_read_file_block(&mut self, ino: u64, fb: u64) -> Result<[u8; BLOCK]> {
        self.read_file_block(ino, fb)
    }

    /// `read_file_block_into` the I/O block.
    pub(crate) fn read_file_block_scratch(&mut self, ino: u64, fb: u64) -> Result<()> {
        let mut b = self.take_io();
        let r = self.read_file_block_into(ino, fb, &mut b);
        self.put_io(b);
        r
    }

    /// Take the I/O block out (a fresh one if a concurrent reader has it),
    /// returning `NoMem` on allocation failure.
    pub(super) fn try_take_io(&self) -> Result<Box<[u8; BLOCK]>> {
        match self.io_block.with(|o| o.take()) {
            Some(b) => Ok(b),
            None => try_boxed_zero_block(),
        }
    }

    /// Take the I/O block out (a fresh one if a concurrent reader has it).
    pub(super) fn take_io(&self) -> Box<[u8; BLOCK]> {
        self.io_block.with(|o| o.take()).unwrap_or_else(zero_block)
    }

    /// Return a block taken with `take_io` (a second one is dropped).
    pub(super) fn put_io(&self, b: Box<[u8; BLOCK]>) {
        self.io_block.with(|o| {
            if o.is_none() {
                *o = Some(b);
            }
        });
    }

    pub(super) fn prepare_write_block(
        &mut self,
        ino: u64,
        fb: u64,
        old_size: u64,
        off: u64,
        end: u64,
        data: &[u8],
    ) -> Result<()> {
        let bs = fb * BLOCK as u64;
        let lo = off.max(bs);
        let hi = end.min(bs + BLOCK as u64);
        // (Behind the end there are zeros.)
        if lo == bs && hi >= old_size.min(bs + BLOCK as u64) || bs >= old_size {
            io(&mut self.io_block).fill(0);
        } else {
            self.read_file_block_scratch(ino, fb)?;
        }
        io(&mut self.io_block)[(lo - bs) as usize..(hi - bs) as usize]
            .copy_from_slice(&data[(lo - off) as usize..(hi - off) as usize]);
        Ok(())
    }

    /// Decompressed contents of a compressed extent, whole blocks; cached for
    /// sequential reads.
    #[inline(never)]
    pub(crate) fn decompress_extent(&self, e: &FileExtent) -> Result<Vec<u8>> {
        let key = self.unpacked_key(e);
        let hit = self.zcache.with(|z| match z {
            Some((at, data)) if *at == key => Some(try_vec_from_slice(data)),
            _ => None,
        });
        if let Some(res) = hit {
            return res;
        }
        let out = self.unpack_extent(e)?;
        if let Some(cached) = super::super::fallible::optional_copy(&out) {
            self.keep_unpacked(key, cached);
        }
        Ok(out)
    }

    /// `out.len()` bytes of the decompressed contents of `e`, from byte `skip` of its
    /// block `block` on (counted from the start of what the item maps).
    fn read_packed(&self, e: &FileExtent, block: u64, skip: usize, out: &mut [u8]) -> Result<()> {
        let copy = |data: &[u8], out: &mut [u8]| {
            let at = usize::try_from(e.extent_offset + block * BLOCK as u64).ok();
            let blocks = (skip + out.len()).next_multiple_of(BLOCK);
            let part = at.and_then(|at| data.get(at..at.checked_add(blocks)?));
            out.copy_from_slice(&part.ok_or(NxfsError::Corrupted)?[skip..][..out.len()]);
            Ok(())
        };
        let key = self.unpacked_key(e);
        let hit = self.zcache.with(|z| match z {
            Some((at, data)) if *at == key => Some(copy(data, out)),
            _ => None,
        });
        if let Some(res) = hit {
            return res;
        }
        let data = self.unpack_extent(e)?;
        let res = copy(&data, out);
        self.keep_unpacked(key, data);
        res
    }

    fn unpacked_key(&self, e: &FileExtent) -> (u64, u64, u64, u64) {
        let root = match self.selected_is_encrypted() {
            true => self.store.selected(),
            false => 0,
        };
        (root, e.disk_start, e.disk_len, e.generation)
    }

    fn keep_unpacked(&self, key: (u64, u64, u64, u64), data: Vec<u8>) {
        self.zcache.with(|z| {
            if let Some((_, mut prev)) = z.replace((key, data)) {
                prev.zeroize();
            }
        });
    }

    /// Read the stored blocks of a compressed extent, verified, and decompress them.
    fn unpack_extent(&self, e: &FileExtent) -> Result<Vec<u8>> {
        #[cfg(test)]
        TEST_DECOMPRESS_CALLS.with(|c| c.set(c.get() + 1));
        let end = self.store.run_end(e.disk_start, e.disk_len)?;
        let mut raw = try_vec_zeroed(e.disk_len as usize * BLOCK)?;
        let mut out = Vec::new();
        let enc = self.selected_is_encrypted();
        let mut unpack = || {
            let mut crcs = Vec::new();
            self.store.csum_run(e.disk_start, end, &mut crcs)?;
            if enc {
                self.read_enc_run_into(e.disk_start, e.disk_len, &crcs, e.generation, &mut raw)?;
            } else {
                self.store
                    .read_verified_run(e.disk_start, &crcs, &mut raw)?;
            }
            let logical = get_u32(&raw, 0) as usize;
            let max = COMPRESS_MAX_BLOCKS as usize * BLOCK;
            if logical == 0 || logical > max || !logical.is_multiple_of(BLOCK) {
                return Err(NxfsError::Corrupted);
            }
            let input = COMPRESS_HDR
                .checked_add(get_u32(&raw, 4) as usize)
                .and_then(|end| raw.get(COMPRESS_HDR..end))
                .ok_or(NxfsError::Corrupted)?;
            out = try_vec_zeroed(logical)?;
            match crate::lz4::decompress_block(input, &mut out) {
                Ok(n) if n == logical => Ok(()),
                _ => Err(NxfsError::Corrupted),
            }
        };
        let res = unpack();
        if enc {
            raw.as_mut_slice().zeroize();
            if res.is_err() {
                out.as_mut_slice().zeroize();
            }
        }
        res.map(|()| out)
    }

    pub fn read_at(&mut self, r: InodeRef, off: u64, buf: &mut [u8]) -> Result<usize> {
        let n = self.read_at_core(r, off, buf)?;
        if n > 0
            && let Err(e) = self.touch_atime(r, false)
        {
            buf.zeroize();
            return Err(e);
        }
        Ok(n)
    }

    /// `read_at` through `&self` (shared readers): returns the bytes read
    /// and whether atime is due; the caller then runs `touch_atime` with
    /// exclusive access (`NoAtime`, the default, is never due).
    pub fn read_at_shared(
        &self,
        r: InodeRef,
        off: u64,
        buf: &mut [u8],
        now: (u64, u32),
    ) -> Result<(usize, bool)> {
        let n = self.read_at_core(r, off, buf)?;
        let due = n > 0
            && self
                .atime_due(r, false, now)
                .inspect_err(|_| buf.zeroize())?;
        Ok((n, due))
    }

    fn read_at_core(&self, r: InodeRef, off: u64, buf: &mut [u8]) -> Result<usize> {
        let mut blk = None;
        let res = self.read_at_loop(r, off, buf, &mut blk);
        if let Some(mut b) = blk {
            if self.selected_is_encrypted() {
                b.as_mut_slice().zeroize();
            }
            self.put_io(b);
        }
        // (Whole blocks go to the caller at once, before their checksums are compared.)
        if res.is_err() {
            buf.zeroize();
        }
        res
    }

    /// The uncompressed run at file block `fb`, at most `most` blocks:
    /// (first device block, length). `None`: no such extent there. Extents that
    /// follow each other in the file and on the device are one run: a program that
    /// appends little by little leaves many of them.
    ///
    /// An extent ends where the next item starts: only a damaged tree has
    /// overlapping items, and then the later one counts, as for the boot reader,
    /// which looks up every block.
    fn plain_run(&self, ino: u64, fb: u64, most: u64) -> Result<Option<(u64, u64)>> {
        let Some((s, e)) = self.extent_at(ino, fb)? else {
            return Ok(None);
        };
        if e.compression != 0 {
            return Ok(None);
        }
        let end = s.checked_add(e.lblocks()).ok_or(NxfsError::Corrupted)?;
        let physical = e
            .disk_start
            .checked_add(fb - s)
            .ok_or(NxfsError::Corrupted)?;
        let most = most.min(self.store.data_end().saturating_sub(physical));
        let mut blocks = most.min(end - fb);
        let place = |b: u64| b.checked_mul(BLOCK as u64).ok_or(NxfsError::FileTooLarge);
        let from = Key::new(ino, T_EXTENT_DATA, place(fb)? + 1);
        let to = Key::new(ino, T_EXTENT_DATA, place(fb.saturating_add(most))?);
        // The blocks before the last item that was seen: no other item can be there.
        let mut sure = 0;
        let res = self
            .store
            .range_visit_shared(SV, from, to, usize::MAX, |k, v| {
                // (`extent_at` refuses one that starts inside a block.)
                let at = (k.offset / BLOCK as u64).max(fb + 1) - fb;
                sure = blocks.min(at);
                if at != blocks {
                    blocks = sure;
                    return Ok(false);
                }
                // Anything odd is for the read that begins there.
                let more = match FileExtent::parse(v) {
                    Ok(e) if e.kind == EXT_REGULAR && e.compression == 0 => {
                        let good = k.offset.is_multiple_of(BLOCK as u64)
                            && e.disk_start == physical + blocks
                            && self.store.run_end(e.disk_start, e.disk_len).is_ok();
                        if good { e.num_bytes / BLOCK as u64 } else { 0 }
                    }
                    _ => 0,
                };
                blocks += more.min(most - blocks);
                Ok(more > 0 && blocks < most)
            });
        if let Err(e) = res {
            // The read that begins with the last extent will meet it again.
            if sure == 0 {
                return Err(e);
            }
            blocks = sure;
        }
        Ok((blocks > 0).then_some((physical, blocks)))
    }

    /// For a frontend that reads the device itself: the plain run at file
    /// block `fb` (at most `most` blocks, none past the end of the file) and
    /// its checksums in `crcs`, which the frontend must compare. `None`: use
    /// `read_at`, also if a checksum differs, for by then the blocks may hold
    /// something else.
    pub fn map_read(
        &self,
        r: InodeRef,
        fb: u64,
        most: u64,
        crcs: &mut Vec<u32>,
    ) -> Result<Option<(u64, u64)>> {
        let i = self.checked(r)?;
        let blocks = i.size.div_ceil(BLOCK as u64);
        if i.mode & S_IFMT != S_IFREG || fb >= blocks || self.selected_is_encrypted() {
            return Ok(None);
        }
        let Some((physical, n)) = self.plain_run(r.ino, fb, most.min(blocks - fb))? else {
            return Ok(None);
        };
        if physical < FIRST_DATA_BLOCK || physical + n > self.store.data_end() {
            return Err(NxfsError::Corrupted);
        }
        self.store.csum_run(physical, physical + n, crcs)?;
        if n >= MAP_AHEAD_BLOCKS {
            // The reader goes on: it must not wait for each leaf in turn.
            let next = Key::new(Checksums::start(physical + n), T_CSUM, 0);
            self.store
                .will_need_leaves(CSUM_TREE, &next, MAP_AHEAD_LEAVES);
        }
        Ok(Some((physical, n)))
    }

    fn read_at_loop(
        &self,
        r: InodeRef,
        off: u64,
        buf: &mut [u8],
        blk: &mut Option<Box<[u8; BLOCK]>>,
    ) -> Result<usize> {
        let i = self.checked(r)?;
        if i.is_dir() {
            return Err(NxfsError::IsDir);
        }
        if i.mode & S_IFMT != S_IFREG {
            return Err(NxfsError::Invalid);
        }
        if off >= i.size {
            return Ok(0);
        }
        let n = (buf.len() as u64).min(i.size - off) as usize;
        let mut done = 0;
        let mut run_buf = Vec::new();
        let mut crcs = Vec::new();
        let encrypted = self.selected_is_encrypted();
        while done < n {
            let pos = off + done as u64;
            let fb = pos / BLOCK as u64;
            let bo = (pos % BLOCK as u64) as usize;
            let whole = ((n - done) / BLOCK) as u64;
            if bo == 0 && whole > 0 && !encrypted {
                // Whole blocks go straight into the caller's buffer.
                let most = whole.min(IO_DIRECT_BLOCKS);
                if let Some((physical, blocks)) = self.plain_run(r.ino, fb, most)? {
                    self.store
                        .csum_run(physical, physical + blocks, &mut crcs)?;
                    let bytes = blocks as usize * BLOCK;
                    self.store
                        .read_verified_run(physical, &crcs, &mut buf[done..done + bytes])?;
                    done += bytes;
                    continue;
                }
            }
            if let Some((s, e)) = self.extent_at(r.ino, fb)? {
                let request_blocks = ((n - done) as u64 + bo as u64).div_ceil(BLOCK as u64);
                // End the run where the next extent item starts: block by
                // block, a later item takes over from there (only a damaged
                // tree has overlapping items, and the boot reader, which
                // looks up every block, must read the same bytes).
                let next = self.next_extent_block(r.ino, fb)?;
                let blocks = request_blocks
                    .min(s.checked_add(e.lblocks()).ok_or(NxfsError::Corrupted)? - fb)
                    .min(next.saturating_sub(fb))
                    .min(IO_RUN_BLOCKS);
                if e.compression != 0 {
                    let take = (blocks as usize * BLOCK - bo).min(n - done);
                    self.read_packed(&e, fb - s, bo, &mut buf[done..done + take])?;
                    done += take;
                    continue;
                }
                // A fragmented heap shortens the run instead of failing.
                let blocks = reserve_run(&mut run_buf, blocks)?;
                let physical = e
                    .disk_start
                    .checked_add(fb - s)
                    .ok_or(NxfsError::Corrupted)?;
                let end = physical.checked_add(blocks).ok_or(NxfsError::Corrupted)?;
                self.store.csum_run(physical, end, &mut crcs)?;
                let bytes = blocks as usize * BLOCK;
                run_buf.resize(bytes, 0);
                if encrypted {
                    self.read_enc_run_into(
                        physical,
                        blocks,
                        &crcs,
                        e.generation,
                        &mut run_buf[..bytes],
                    )?;
                    let take = (bytes - bo).min(n - done);
                    buf[done..done + take].copy_from_slice(&run_buf[bo..bo + take]);
                    run_buf[..bytes].zeroize();
                    done += take;
                } else {
                    self.store
                        .read_verified_run(physical, &crcs, &mut run_buf[..bytes])?;
                    let take = (bytes - bo).min(n - done);
                    buf[done..done + take].copy_from_slice(&run_buf[bo..bo + take]);
                    done += take;
                }
            } else {
                let take = (BLOCK - bo).min(n - done);
                let b = match blk {
                    Some(b) => b,
                    None => blk.insert(self.try_take_io()?),
                };
                self.read_file_block_into(r.ino, fb, b)?;
                buf[done..done + take].copy_from_slice(&b[bo..bo + take]);
                done += take;
            }
        }
        Ok(n)
    }
}
