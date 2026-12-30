// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// What a write finds in its range (`prealloc_blocks_in`).
#[derive(Default)]
pub(super) struct Ready {
    /// Preallocated blocks that it can write in place, and their mappings.
    pub(super) blocks: u64,
    pub(super) mappings: u64,
    /// Other mappings.
    pub(super) others: u64,
}

impl<D: BlockDevice> Volume<D> {
    /// First file block after `fb` that a per-block `extent_at` could map
    /// to another item: that of the next extent item (`u64::MAX` if there is
    /// none).
    pub(super) fn next_extent_block(&self, ino: u64, fb: u64) -> Result<u64> {
        let after = fb
            .checked_mul(BLOCK as u64)
            .and_then(|o| o.checked_add(1))
            .ok_or(NxfsError::FileTooLarge)?;
        let from = Key::new(ino, T_EXTENT_DATA, after);
        let (_, hi) = Key::all_of(ino, T_EXTENT_DATA);
        self.store.first_in_with_shared(SV, &from, &hi, |hit| {
            // (`extent_at` refuses one that starts inside a block.)
            Ok(hit.map_or(u64::MAX, |(k, _)| (k.offset / BLOCK as u64).max(fb + 1)))
        })
    }

    /// The written extent covering file block `fb`: (file block start, extent). `Io`:
    /// what was there is lost.
    pub(crate) fn extent_at(&self, ino: u64, fb: u64) -> Result<Option<(u64, FileExtent)>> {
        // From the last byte of the block: an item that starts inside it is
        // damaged, and must not pass for a hole.
        let last = fb
            .checked_mul(BLOCK as u64)
            .ok_or(NxfsError::FileTooLarge)?
            | (BLOCK as u64 - 1);
        self.store
            .seek_le_with_shared(SV, &Key::new(ino, T_EXTENT_DATA, last), |hit| match hit {
                Some((k, v)) if k.objectid == ino && k.ty == T_EXTENT_DATA => {
                    let e = FileExtent::parse(v)?;
                    let s = extent_block(k)?;
                    let lblocks = e.num_bytes / BLOCK as u64;
                    let end = s.checked_add(lblocks).ok_or(NxfsError::Corrupted)?;
                    if e.kind == EXT_LOST && fb < end {
                        return Err(NxfsError::Io);
                    }
                    if e.kind == EXT_REGULAR && fb < end {
                        self.store.run_end(e.disk_start, e.disk_len)?;
                        Ok(Some((s, e.try_to_owned()?)))
                    } else {
                        Ok(None)
                    }
                }
                _ => Ok(None),
            })
    }

    /// As `extent_at`, but `None` where the data is lost.
    pub(crate) fn good_extent_at(&self, ino: u64, fb: u64) -> Result<Option<(u64, FileExtent)>> {
        let found = self.extent_any_at(ino, fb)?;
        Ok(found.filter(|(_, e)| e.kind == EXT_REGULAR))
    }

    /// The disk block behind the one of file block `fb - 1`, for what comes next.
    pub(super) fn hint_at(&self, ino: u64, fb: u64) -> Result<Option<u64>> {
        let Some(before) = fb.checked_sub(1) else {
            return Ok(None);
        };
        let found = self.good_extent_at(ino, before)?;
        Ok(found.and_then(|(s, e)| e.disk_start.checked_add(fb - s)))
    }

    /// The extent (written, preallocated or lost) covering file block `fb`.
    pub(super) fn extent_any_at(&self, ino: u64, fb: u64) -> Result<Option<(u64, FileExtent)>> {
        // From the last byte of the block: an item that starts inside it is
        // damaged, and must not pass for a hole.
        let last = fb
            .checked_mul(BLOCK as u64)
            .ok_or(NxfsError::FileTooLarge)?
            | (BLOCK as u64 - 1);
        self.store
            .seek_le_with_shared(SV, &Key::new(ino, T_EXTENT_DATA, last), |hit| match hit {
                Some((k, v)) if k.objectid == ino && k.ty == T_EXTENT_DATA => {
                    let e = FileExtent::parse(v)?;
                    let s = extent_block(k)?;
                    if e.kind == EXT_INLINE {
                        return Ok(None);
                    }
                    let e = e.try_to_owned()?;
                    let end = s.checked_add(e.lblocks()).ok_or(NxfsError::Corrupted)?;
                    if fb >= end {
                        return Ok(None);
                    }
                    if e.is_mapped() {
                        self.store.run_end(e.disk_start, e.disk_len)?;
                    }
                    Ok(Some((s, e)))
                }
                _ => Ok(None),
            })
    }

    /// The first extent item of `ino` from file block `fb` on, for `f`. (It is not
    /// copied: it can be the data of a small file.)
    pub(super) fn first_extent<T>(
        &self,
        ino: u64,
        fb: u64,
        f: impl FnOnce(&Key, &[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        let from = Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64);
        let (_, hi) = Key::all_of(ino, T_EXTENT_DATA);
        self.store
            .first_in_with_shared(SV, &from, &hi, |hit| hit.map(|(k, v)| f(k, v)).transpose())
    }

    /// A write to this extent goes to the blocks that it has: they are preallocated, no
    /// commit reads them, and no snapshot can have them (it is newer than the last
    /// one). Rows of RAID-Z are never written in part (POOLS 9.1), and nothing is
    /// written in place where a member of the pool is missing.
    pub(super) fn written_in_place(&self, e: &FileExtent) -> bool {
        e.kind == EXT_PREALLOC
            && e.generation > self.sv_last_snapshot
            && e.generation <= self.store.txn_gen()
            && self.store.in_place_ok(e.disk_start, e.disk_len)
    }

    /// How many blocks from file block `fb` on are written to new blocks in one run,
    /// `most` at most: up to the next extent that is written in place. Its blocks are
    /// there for this write, and `write_cost` counts on them.
    pub(super) fn new_run(&self, ino: u64, fb: u64, most: u64) -> Result<u64> {
        let end = fb.checked_add(most).ok_or(NxfsError::FileTooLarge)?;
        let mut at = fb + 1;
        while at < end {
            let next = self.first_extent(ino, at, |k, v| {
                let e = FileExtent::parse(v)?.try_to_owned()?;
                Ok((k.offset / BLOCK as u64, self.written_in_place(&e)))
            })?;
            match next {
                Some((next, _)) if next >= end => break,
                Some((next, true)) => return Ok(next - fb),
                Some((next, false)) => at = next + 1,
                None => break,
            }
        }
        Ok(most)
    }

    /// Number of file blocks in [b0, b1) that are preallocated and written in place
    /// (`write_inner`): not those that a snapshot can have too, that are in a chunk
    /// without in-place writes, or that a truncate left behind the end of the file.
    /// In how many mappings they are, and how many mappings of other blocks are in the
    /// range.
    pub(super) fn prealloc_blocks_in(&mut self, ino: u64, b0: u64, b1: u64) -> Result<Ready> {
        let mut ready = Ready::default();
        let mut last = b0;
        let mut fb = b0;
        while fb < b1 {
            match self.extent_any_at(ino, fb)? {
                Some((s, e)) => {
                    let end = (s + e.lblocks()).min(b1);
                    if self.written_in_place(&e) {
                        ready.blocks += end - fb;
                        ready.mappings += 1;
                        last = end;
                    } else {
                        ready.others += 1;
                    }
                    fb = end;
                }
                None => match self.first_extent(ino, fb, |k, _| Ok(k.offset / BLOCK as u64))? {
                    Some(next) => fb = next.max(fb + 1),
                    None => break,
                },
            }
        }
        if ready.blocks > 0 {
            let i = self.inode(ino)?;
            let eof = i.size.div_ceil(BLOCK as u64);
            // (The marker only when it matters: a damaged one must not stop
            // a write inside the file.)
            if last > eof && self.has_marked_tail(ino, &i)? {
                // A truncate has given these blocks up, so nothing is promised of them.
                // The write can meet them all the same, as it frees the tail only up to
                // its start: they cost what other mappings cost.
                let inside = match b0 < eof {
                    true => self.prealloc_blocks_in(ino, b0, eof)?,
                    false => Ready::default(),
                };
                return Ok(Ready {
                    others: ready.others + (ready.mappings - inside.mappings),
                    ..inside
                });
            }
        }
        Ok(ready)
    }
}
