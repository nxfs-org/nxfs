// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    pub fn into_dev(mut self) -> D {
        if let Some(keys) = self.crypt_keys.as_ref() {
            let owners: Vec<u64> = keys.keys().copied().collect();
            for owner in owners {
                self.lock_root(owner);
            }
        }
        self.dev
    }

    /// Read a data block whose CRC32C must be `crc` into `out`. Every copy is tried,
    /// and only verified bytes are returned.
    pub fn read_verified_into(&self, block: u64, crc: u32, out: &mut [u8; BLOCK]) -> Result<()> {
        // It is damaged only if every copy could be read (REPAIR 1).
        let mut unread = self.dev.copies_missing(block);
        match self.read_data_into(block, out) {
            Ok(()) if crate::storage::crc32c(out) == crc => return Ok(()),
            Ok(()) => {}
            Err(NxfsError::Io) => unread = true,
            Err(e) => return Err(e),
        }
        // (From 0: a pool may have taken the first read from another copy.)
        let copies = self.dev.copies(block);
        for i in (0..copies).filter(|_| copies > 1) {
            if but_no_mem_dev(self.dev.read_copy(block, i, out))?.is_none() {
                unread = true;
            } else if crate::storage::crc32c(out) == crc {
                self.nc.with(|c| c.note_corrected(block, None));
                return Ok(());
            }
        }
        let e = match unread {
            true => NxfsError::Io,
            false => NxfsError::Corrupted,
        };
        self.nc.with(|c| c.note_bad(block, None, e));
        Err(e)
    }

    /// Every copy is tried, and only verified bytes are returned (FORMAT 4); `Corrupted` when no copy matches.
    pub fn read_verified(&self, block: u64, crc: u32) -> Result<[u8; BLOCK]> {
        let mut buf = [0u8; BLOCK];
        self.read_verified_into(block, crc, &mut buf)?;
        Ok(buf)
    }

    /// Bulk-read a data run and verify every block. A failed bulk read or
    /// checksum is retried through `read_verified`, preserving redundant-copy
    /// fallback, repair semantics and corrected-read accounting.
    pub fn read_verified_run(&self, start: u64, crcs: &[u32], out: &mut [u8]) -> Result<()> {
        if !out.len().is_multiple_of(BLOCK) || out.len() / BLOCK != crcs.len() {
            return Err(NxfsError::Invalid);
        }
        let blocks = crcs.len() as u64;
        let end = start.checked_add(blocks).ok_or(NxfsError::Corrupted)?;
        if start < FIRST_DATA_BLOCK || end > self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        if self.dev.read_blocks(start, out).is_err() {
            for (i, &crc) in crcs.iter().enumerate() {
                let block = start + i as u64;
                let at = i * BLOCK;
                let part = (&mut out[at..at + BLOCK])
                    .try_into()
                    .map_err(|_| NxfsError::Corrupted)?;
                self.read_verified_into(block, crc, part)?;
            }
            return Ok(());
        }
        for (i, &crc) in crcs.iter().enumerate() {
            let at = i * BLOCK;
            if crate::storage::crc32c(&out[at..at + BLOCK]) != crc {
                let block = start + i as u64;
                let part = (&mut out[at..at + BLOCK])
                    .try_into()
                    .map_err(|_| NxfsError::Corrupted)?;
                self.read_verified_into(block, crc, part)?;
            }
        }
        Ok(())
    }

    /// Read one encrypted data block into `out`: checks `CRC32C(ciphertext)`
    /// first, then authenticates and decrypts with `root`'s `DataKey` and
    /// pinned `tag`. If a copy passes CRC32C but fails AEAD authentication,
    /// other copies (mirror/RAID-Z) are tried before returning `Corrupted`, or
    /// `Io` if one of them is missing or could not be read.
    /// On any failure `out` is zeroized so unauthenticated bytes never leak.
    #[inline(never)]
    pub(crate) fn read_verified_encrypted_into(
        &self,
        root: u64,
        block: u64,
        crc: u32,
        write_gen: u64,
        tag: &[u8; TAG_LEN],
        out: &mut [u8; BLOCK],
    ) -> Result<()> {
        if block < FIRST_DATA_BLOCK || block >= self.data_end() {
            out.zeroize();
            return Err(NxfsError::Corrupted);
        }
        let Some(keys) = self.get_crypt_keys(root) else {
            out.zeroize();
            return Err(NxfsError::Locked);
        };
        let uuid = self.label.volume_uuid;
        // The block is damaged only if every copy could be read: one that the
        // device cannot read now may be good.
        let mut unread = self.dev.copies_missing(block);
        match self.read_data_into(block, out) {
            Ok(()) => {
                if crate::storage::crc32c(out) == crc {
                    match open_data_block(&keys.data, &uuid, root, block, write_gen, tag, out) {
                        Ok(()) => return Ok(()),
                        Err(NxfsError::NoMem) => {
                            out.zeroize();
                            return Err(NxfsError::NoMem);
                        }
                        Err(_) => {}
                    }
                }
            }
            Err(NxfsError::Io) => unread = true,
            Err(e) => {
                out.zeroize();
                return Err(e);
            }
        }
        // (From 0: a pool may have taken the first read from another copy.)
        let copies = self.dev.copies(block);
        for i in (0..copies).filter(|_| copies > 1) {
            let read = but_no_mem_dev(self.dev.read_copy(block, i, out));
            if read.is_err() {
                out.zeroize();
            }
            if read?.is_none() {
                unread = true;
            } else if crate::storage::crc32c(out) == crc {
                match open_data_block(&keys.data, &uuid, root, block, write_gen, tag, out) {
                    Ok(()) => {
                        self.nc.with(|c| c.note_corrected(block, None));
                        return Ok(());
                    }
                    Err(NxfsError::NoMem) => {
                        out.zeroize();
                        return Err(NxfsError::NoMem);
                    }
                    Err(_) => {}
                }
            }
        }
        out.zeroize();
        let e = match unread {
            true => NxfsError::Io,
            false => NxfsError::Corrupted,
        };
        self.nc.with(|c| c.note_bad(block, None, e));
        Err(e)
    }

    /// Repair: the CRC32C of an encrypted block whose checksum is missing,
    /// taken from the first copy that its pinned tag proves to be the data
    /// written. `Corrupted` if no copy is, `Io` if one that may be is missing or
    /// could not be read.
    #[inline(never)]
    pub(crate) fn authenticated_crc(
        &self,
        root: u64,
        block: u64,
        write_gen: u64,
        tag: &[u8; TAG_LEN],
    ) -> Result<u32> {
        if block < FIRST_DATA_BLOCK || block >= self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        let keys = self.get_crypt_keys(root).ok_or(NxfsError::Locked)?;
        let uuid = self.label.volume_uuid;
        let mut buf = try_boxed_zero_block()?;
        let mut unread = self.dev.copies_missing(block);
        for i in 0..self.dev.copies(block).max(1) {
            let read = self.dev.read_copy(block, i, &mut buf);
            if but_no_mem_dev(read)?.is_none() {
                unread = true;
                continue;
            }
            let crc = crate::storage::crc32c(&buf[..]);
            let res = open_data_block(&keys.data, &uuid, root, block, write_gen, tag, &mut buf);
            buf.zeroize();
            match res {
                Ok(()) => return Ok(crc),
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(_) => {}
            }
        }
        Err(if unread {
            NxfsError::Io
        } else {
            NxfsError::Corrupted
        })
    }

    /// Bulk-read, CRC-verify, authenticate, and decrypt an encrypted data run
    /// in place. Any block that fails bulk read, CRC, or AEAD retries through
    /// [`Self::read_verified_encrypted_into`]. On any error, `out` is zeroized.
    #[inline(never)]
    pub(crate) fn read_verified_encrypted_run(
        &self,
        root: u64,
        start: u64,
        crcs: &[u32],
        write_gen: u64,
        tags: &[[u8; TAG_LEN]],
        out: &mut [u8],
    ) -> Result<()> {
        if !out.len().is_multiple_of(BLOCK)
            || out.len() / BLOCK != crcs.len()
            || tags.len() != crcs.len()
        {
            out.zeroize();
            return Err(NxfsError::Invalid);
        }
        let blocks = crcs.len() as u64;
        let Some(end) = start.checked_add(blocks) else {
            out.zeroize();
            return Err(NxfsError::Corrupted);
        };
        if start < FIRST_DATA_BLOCK || end > self.data_end() {
            out.zeroize();
            return Err(NxfsError::Corrupted);
        }
        let Some(keys) = self.get_crypt_keys(root) else {
            out.zeroize();
            return Err(NxfsError::Locked);
        };
        let uuid = self.label.volume_uuid;
        if self.dev.read_blocks(start, out).is_err() {
            for (i, (&crc, tag)) in crcs.iter().zip(tags.iter()).enumerate() {
                let block = start + i as u64;
                let at = i * BLOCK;
                let part: &mut [u8; BLOCK] = (&mut out[at..at + BLOCK])
                    .try_into()
                    .map_err(|_| NxfsError::Corrupted)?;
                if let Err(e) =
                    self.read_verified_encrypted_into(root, block, crc, write_gen, tag, part)
                {
                    out.zeroize();
                    return Err(e);
                }
            }
            return Ok(());
        }
        for (i, (&crc, tag)) in crcs.iter().zip(tags.iter()).enumerate() {
            let block = start + i as u64;
            let at = i * BLOCK;
            let part: &mut [u8; BLOCK] = (&mut out[at..at + BLOCK])
                .try_into()
                .map_err(|_| NxfsError::Corrupted)?;
            let ok = crate::storage::crc32c(part) == crc
                && match open_data_block(&keys.data, &uuid, root, block, write_gen, tag, part) {
                    Ok(()) => true,
                    Err(NxfsError::NoMem) => {
                        out.zeroize();
                        return Err(NxfsError::NoMem);
                    }
                    Err(_) => false,
                };
            if !ok
                && let Err(e) =
                    self.read_verified_encrypted_into(root, block, crc, write_gen, tag, part)
            {
                out.zeroize();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Zone kind of block `b` (`KIND_*`) and whether the pool is typed.
    pub fn zone_kind(&self, b: u64) -> (usize, bool) {
        (self.zones.kind_of(b), self.zones.typed)
    }

    /// Raidz geometry of block `b`'s chunk: (start, length, row size).
    pub fn raidz_at(&self, b: u64) -> Option<(u64, u64, u64)> {
        self.zones.raidz_at(b)
    }

    /// [s, e) widened to whole raidz rows, which a data extent there spans
    /// (the last row of a chunk can be shorter); as it is elsewhere.
    pub(crate) fn whole_rows(&self, s: u64, e: u64) -> (u64, u64) {
        let Some((cs, cl, d)) = self.zones.raidz_at(s) else {
            return (s, e);
        };
        let ce = cs + cl;
        let end = if e >= ce {
            e
        } else {
            (cs + (e - cs).div_ceil(d) * d).min(ce)
        };
        (cs + (s - cs) / d * d, end)
    }

    /// Whether the extent [b, b+len) may be written in place (preallocation
    /// conversion): not in a raidz chunk, whose rows are never partly
    /// rewritten, and not in a chunk with a stripe on a missing member,
    /// which takes no writes.
    pub fn in_place_ok(&self, b: u64, len: u64) -> bool {
        self.zones.raidz_at(b).is_none() && overlap_len(&self.pool_blocked, b, len) == 0
    }

    /// Reads served from a non-first copy after the first failed to verify.
    pub fn corrected_reads(&self) -> u64 {
        self.nc.with(|c| c.corrected_reads)
    }

    /// A bad block that a read has met since the last call, each one once.
    pub fn take_fault(&self) -> Option<Fault> {
        self.nc.with(|c| c.take_fault())
    }

    fn read_data_into(&self, block: u64, buf: &mut [u8; BLOCK]) -> Result<()> {
        if block < FIRST_DATA_BLOCK || block >= self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        self.read_raw_into(block, buf)
    }

    pub fn read_data(&self, block: u64) -> Result<[u8; BLOCK]> {
        let mut buf = [0u8; BLOCK];
        self.read_data_into(block, &mut buf)?;
        Ok(buf)
    }

    /// Write a data block; only blocks allocated in the running
    /// transaction may be written (they are unreferenced by any commit).
    pub fn write_data(&mut self, block: u64, b: &[u8; BLOCK]) -> Result<()> {
        if !self.allocated_in_txn(block, 1) {
            return Err(NxfsError::Invalid);
        }
        self.write_raw(block, b)
    }

    /// Write a whole run allocated by this transaction in one device call.
    pub fn write_data_run(&mut self, start: u64, buf: &[u8]) -> Result<()> {
        if !buf.len().is_multiple_of(BLOCK) {
            return Err(NxfsError::Invalid);
        }
        let blocks = (buf.len() / BLOCK) as u64;
        if blocks == 0 || !self.allocated_in_txn(start, blocks) {
            return Err(NxfsError::Invalid);
        }
        self.dev.write_blocks(start, buf).map_err(device_error)
    }

    /// Write a block of a *preallocated* extent in place. Safe without CoW because no committed state ever reads a
    /// preallocated block's contents: until the transaction that marks it
    /// written commits, readers see zeros. The caller guarantees the block
    /// belongs to a preallocated extent of the file it converts.
    pub fn write_prealloc_block(&mut self, block: u64, b: &[u8; BLOCK]) -> Result<()> {
        if self.txn.is_none() || block < FIRST_DATA_BLOCK || block >= self.data_end() {
            return Err(NxfsError::Invalid);
        }
        self.write_raw(block, b)
    }

    pub fn next_subvol_id(&mut self) -> Result<u64> {
        let t = self.txn()?;
        let id = t.next_subvol;
        // (Outside of its range it is damaged, or at the end: FORMAT 10.)
        if !crate::format::items::is_subvol(id) {
            return Err(NxfsError::NoSpace);
        }
        t.next_subvol = id + 1;
        Ok(id)
    }

    /// Repair: the number that the next subvolume gets.
    pub(crate) fn set_next_subvol_id(&mut self, next: u64) -> Result<()> {
        self.txn()?.next_subvol = next;
        Ok(())
    }

    /// The id the next subvolume would get (the running transaction's
    /// counter, or the committed one): every existing subvolume id is
    /// below it.
    pub fn peek_next_subvol_id(&self) -> u64 {
        self.txn
            .as_ref()
            .map_or(self.committed.next_subvol_id, |t| t.next_subvol)
    }
}
