// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Preallocation (docs/v1/NAMESPACE.md 2): `fallocate` and
//! `seek_data` / `seek_hole`.
//!
//! Preallocated extents (`EXT_PREALLOC`) reserve blocks that read as zeros
//! and carry no checksums. Writing into them converts in place (see
//! `write_inner`). They may extend past EOF (KEEP_SIZE); such extents are
//! never tail: preallocating past EOF first finishes any pending truncate
//! tail, so a marker and post-shrink preallocation never coexist
//! (FORMAT 7.5, NAMESPACE 2).

use super::*;

/// Do not change the file size.
pub const FALLOC_KEEP_SIZE: u32 = 0x01;
/// Deallocate the range (requires KEEP_SIZE).
pub const FALLOC_PUNCH_HOLE: u32 = 0x02;
/// Make the range read as zeros, keeping it allocated.
pub const FALLOC_ZERO_RANGE: u32 = 0x10;

impl<D: BlockDevice> Volume<D> {
    /// Preallocate holes in file blocks [b0, b1) as unwritten extents, as many as
    /// there is room for beside `close`, which the caller still changes. Returns
    /// the block up to which it is done.
    fn prealloc_holes(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        b0: u64,
        b1: u64,
        close: &Cost,
    ) -> Result<u64> {
        let mut made = false;
        let mut cursor = b0;
        while cursor < b1 {
            if let Some((s, e)) = self.extent_any_at(ino, cursor)? {
                // A damaged extent that ends at or before the cursor would
                // loop forever.
                let end = s.checked_add(e.lblocks()).ok_or(NxfsError::Corrupted)?;
                if end <= cursor {
                    return Err(NxfsError::Corrupted);
                }
                cursor = end;
                continue;
            }
            // Hole up to the next extent (or b1).
            let next = self
                .first_extent(ino, cursor, |k, _| Ok(k.offset / BLOCK as u64))?
                .map_or(b1, |next| next.min(b1));
            // An extent item at the cursor that `extent_any_at` did not
            // return is damaged: no progress is possible.
            if next <= cursor {
                return Err(NxfsError::Corrupted);
            }
            while cursor < next {
                let mut want = (next - cursor).min(MAX_EXTENT_BLOCKS);
                let class = self.store.class();
                while want > 0 && !self.store.may(class, &(*close + Cost::preallocated(want))) {
                    want /= 2;
                }
                if want == 0 {
                    return match made {
                        true => Ok(cursor),
                        false => Err(NxfsError::NoSpace),
                    };
                }
                made = true;
                let backref = self.store.data_backref(ino, cursor * BLOCK as u64);
                let (ds, n) = self.store.alloc_data(want, None, backref)?;
                // Unwritten blocks have no checksums and no tags: drop leftovers.
                let sv = self.store.selected();
                self.store.clear_proofs(sv, ds, n)?;
                let e = FileExtent::unwritten(ds, n, self.store.txn_gen());
                self.store.insert(
                    SV,
                    Key::new(ino, T_EXTENT_DATA, cursor * BLOCK as u64),
                    &e.encode(),
                )?;
                i.blocks = i.blocks.checked_add(n).ok_or(NxfsError::Corrupted)?;
                cursor += n;
            }
        }
        Ok(cursor.max(b1))
    }

    /// Zero bytes [lo, hi) of the file that lie inside [0, size) and inside
    /// one block, through the normal write path.
    pub(crate) fn zero_partial(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        lo: u64,
        hi: u64,
    ) -> Result<()> {
        let hi = hi.min(i.size);
        if lo >= hi {
            return Ok(());
        }
        // A hole and preallocated space are zeros already: writing them would take
        // a block, also from the reserve that a punch may use.
        // (Where data is lost, the write fails, or replaces all of it.)
        let there = self.extent_any_at(ino, lo / BLOCK as u64)?;
        if there.is_none_or(|(_, e)| !e.is_data()) {
            return Ok(());
        }
        let size = i.size;
        let zeros = alloc::vec![0u8; (hi - lo) as usize];
        self.write_inner(ino, i, lo, &zeros)?;
        i.size = size;
        Ok(())
    }

    /// `fallocate(mode, off, len)`:
    /// - 0 or `KEEP_SIZE`: preallocate the holes of the range (reads stay
    ///   zero; later writes there have their blocks, and take what they need for
    ///   nodes from the reserve of accepted work: SPACE 5, class 2); without
    ///   `KEEP_SIZE` the size grows to cover the range.
    /// - `PUNCH_HOLE | KEEP_SIZE`: deallocate whole blocks of the range and
    ///   zero partial edge blocks; the size never changes.
    /// - `ZERO_RANGE` (optionally with `KEEP_SIZE`): the range reads as
    ///   zeros and stays allocated (whole blocks become preallocated).
    ///
    /// The last two free at most `reclaim_items_per_txn` extents in one
    /// transaction, and new space takes several if it is in many pieces. Then a
    /// crash or an error in between leaves a range that is done up to some block,
    /// with its edge blocks zeroed and the size as it was; the call can be
    /// repeated.
    pub fn fallocate(&mut self, r: InodeRef, mode: u32, off: u64, len: u64) -> Result<()> {
        let end = off
            .checked_add(len)
            .filter(|&e| len > 0 && e <= i64::MAX as u64)
            .ok_or(NxfsError::Invalid)?;
        let known = FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE | FALLOC_ZERO_RANGE;
        let punch = mode & FALLOC_PUNCH_HOLE != 0;
        let zero = mode & FALLOC_ZERO_RANGE != 0;
        if mode & !known != 0 || (punch && (zero || mode & FALLOC_KEEP_SIZE == 0)) {
            return Err(NxfsError::NotSupported);
        }
        let mut from = None;
        loop {
            from = self.fallocate_once(r, mode, off, end, from)?;
            if from.is_none() {
                return Ok(());
            }
        }
    }

    /// One transaction of `fallocate`: from the start (`None`) or from file
    /// block `from`. Returns where the next one goes on, if it is not done.
    fn fallocate_once(
        &mut self,
        r: InodeRef,
        mode: u32,
        off: u64,
        end: u64,
        from: Option<u64>,
    ) -> Result<Option<u64>> {
        let punch = mode & FALLOC_PUNCH_HOLE != 0;
        let zero = mode & FALLOC_ZERO_RANGE != 0;
        let keep = mode & FALLOC_KEEP_SIZE != 0;
        let b0 = from.unwrap_or(off / BLOCK as u64);
        let b1 = end.div_ceil(BLOCK as u64);
        // Whole blocks strictly inside the range.
        let w0 = from.unwrap_or(off.div_ceil(BLOCK as u64));
        let w1 = end / BLOCK as u64;
        if !punch {
            self.shorten_tail(r, b1, u64::MAX, 0)?;
        }
        let strip = self.strip_cost(r.ino)?;
        let mut close = Cost::INODE + strip;
        if !punch {
            close = close + Cost::items(1, 0); // the mark of the tail
        }
        if from.is_none() {
            // Blocks at the edges are written, and so is what was inside the inode.
            let edge = |b: u64| u64::from(!b.is_multiple_of(BLOCK as u64));
            if punch || zero {
                close = close + Cost::write(1, 1, 1).times(edge(off) + edge(end));
            }
            if self.can_be_inline(r.ino) {
                close = close + Cost::items(2, 1) + Cost::written(1, 1);
            }
        }
        let (class, cost) = match punch {
            true if close == Cost::INODE => (Class::Freeing, close + Cost::punched(1)),
            true => (Class::Giving, close + Cost::punched(1)),
            false => (Class::Adding, close + Cost::preallocated(b1 - b0)),
        };
        self.txn(class, cost, |v| {
            let mut i = v.checked(r)?;
            if i.is_dir() {
                return Err(NxfsError::IsDir);
            }
            if i.mode & S_IFMT != S_IFREG {
                return Err(NxfsError::Invalid);
            }
            // Ranges work on block mappings: inline data moves to a block.
            v.uninline(r.ino, &mut i)?;
            let e_old = i.size.div_ceil(BLOCK as u64);
            // Preallocating or zeroing at/after EOF finishes a pending tail
            // first (no post-shrink preallocation coexists with a marker).
            if !punch && b1 > e_old {
                v.finish_tail(r.ino, &mut i, b1)?;
            }
            let mut next = None;
            if punch || zero {
                if w0 < w1 {
                    let limit = v.reclaim_items_per_txn;
                    // (With new space in the place of the first piece.)
                    let close = match zero {
                        true => close + Cost::preallocated(1),
                        false => close,
                    };
                    let (freed, done) = v.punch_limited(r.ino, w0, w1, limit, &close)?;
                    i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
                    if !done {
                        let (n, _) = v.next_extent(r.ino, w0, w1)?.ok_or(NxfsError::Corrupted)?;
                        next = Some(n.max(w0));
                    }
                }
                // Partial edge blocks: zero the bytes in the range.
                if from.is_some() {
                    // done in the first transaction
                } else if w0 > w1 {
                    v.zero_partial(r.ino, &mut i, off, end)?; // inside one block
                } else {
                    v.zero_partial(r.ino, &mut i, off, (w0 * BLOCK as u64).min(end))?;
                    v.zero_partial(r.ino, &mut i, (w1 * BLOCK as u64).max(off), end)?;
                }
                if zero {
                    // Every block of the range stays allocated, partial
                    // edge blocks past EOF included: edge
                    // bytes inside the file were just written; holes left
                    // are preallocated.
                    let to = next.unwrap_or(b1);
                    let done = v.prealloc_holes(r.ino, &mut i, b0, to, &close)?;
                    if done < to {
                        next = Some(done);
                    }
                }
            } else {
                next = Some(v.prealloc_holes(r.ino, &mut i, b0, b1, &close)?).filter(|&n| n < b1);
            }
            if next.is_none() && !punch && !keep && end > i.size {
                i.size = end;
            }
            i.ctime = v.now;
            if punch || zero {
                i.mtime = v.now;
            }
            v.strip_in(r.ino, &mut i)?;
            v.put_inode(r.ino, &mut i)?;
            Ok(next)
        })
    }

    /// Start of the first data at or after `off` (preallocated ranges and
    /// holes are not data). `NoSuchOffset` when there is none before EOF.
    pub fn seek_data(&mut self, r: InodeRef, off: u64) -> Result<u64> {
        self.seek_data_shared(r, off)
    }

    /// `seek_data` through `&self` (shared readers).
    pub fn seek_data_shared(&self, r: InodeRef, off: u64) -> Result<u64> {
        let i = self.checked(r)?;
        if off >= i.size {
            return Err(NxfsError::NoSuchOffset);
        }
        if self.inline_data(r.ino)?.is_some() {
            return Ok(off); // inline data covers the whole file
        }
        let mut fb = off / BLOCK as u64;
        loop {
            if let Some((s, e)) = self.extent_any_at(r.ino, fb)? {
                if e.is_data() {
                    let at = off.max(fb * BLOCK as u64);
                    return if at < i.size {
                        Ok(at)
                    } else {
                        Err(NxfsError::NoSuchOffset)
                    };
                }
                fb = s + e.lblocks();
                continue;
            }
            match self.first_extent(r.ino, fb, |k, _| Ok(k.offset / BLOCK as u64))? {
                Some(next) => {
                    if next * BLOCK as u64 >= i.size {
                        return Err(NxfsError::NoSuchOffset);
                    }
                    fb = next.max(fb + 1);
                }
                None => return Err(NxfsError::NoSuchOffset),
            }
        }
    }

    /// Start of the first hole at or after `off` (EOF counts as a hole).
    pub fn seek_hole(&mut self, r: InodeRef, off: u64) -> Result<u64> {
        self.seek_hole_shared(r, off)
    }

    /// `seek_hole` through `&self` (shared readers).
    pub fn seek_hole_shared(&self, r: InodeRef, off: u64) -> Result<u64> {
        let i = self.checked(r)?;
        if off >= i.size {
            return Err(NxfsError::NoSuchOffset);
        }
        if self.inline_data(r.ino)?.is_some() {
            return Ok(i.size);
        }
        let mut fb = off / BLOCK as u64;
        loop {
            match self.extent_any_at(r.ino, fb)? {
                Some((s, e)) if e.is_data() => {
                    fb = s + e.lblocks();
                    // (A damaged item can go on behind any end.)
                    if fb.saturating_mul(BLOCK as u64) >= i.size {
                        return Ok(i.size);
                    }
                }
                _ => return Ok(off.max(fb * BLOCK as u64).min(i.size)),
            }
        }
    }

    /// Where the file is on the device, for programs that show it: the first run
    /// that ends behind `off`, preallocated space behind the end of the file too.
    /// `None`: only holes follow. Space that a batch still changes counts as at
    /// the last commit.
    pub fn next_run(&mut self, r: InodeRef, off: u64) -> Result<Option<FileRun>> {
        let i = self.checked(r)?;
        if i.mode & S_IFMT != S_IFREG {
            return Err(NxfsError::Invalid);
        }
        if self.inline_data(r.ino)?.is_some() {
            return Ok((off < i.size).then_some(FileRun {
                start: 0,
                len: i.size,
                device: None,
                unwritten: false,
                compressed: false,
                encrypted: self.selected_is_encrypted(),
                shared: false,
            }));
        }
        let mut fb = off / BLOCK as u64;
        loop {
            let Some((s, e)) = self.extent_any_at(r.ino, fb)? else {
                let next = self.first_extent(r.ino, fb, |k, _| extent_block(k))?;
                match next {
                    Some(next) if next > fb => fb = next,
                    Some(_) => return Err(NxfsError::Corrupted),
                    None => return Ok(None),
                }
                continue;
            };
            let mut end = s + e.lblocks();
            if !e.is_mapped() {
                fb = end; // lost: it has no place
                continue;
            }
            // Behind the end: what a truncate has not freed yet is not the file's.
            let eof = i.size.div_ceil(BLOCK as u64);
            if end > eof {
                let named = self.has_marked_tail(r.ino, &i)?;
                let left = named || (i.nlink == 0 && e.kind != EXT_PREALLOC);
                if left && fb < eof {
                    end = eof;
                } else if named {
                    return Ok(None);
                } else if left {
                    fb = end;
                    continue;
                }
            }
            let compressed = e.compression != 0;
            let (from, skip) = if compressed { (s, 0) } else { (fb, fb - s) };
            let device = e.disk_start + skip;
            let (behind, references) = self.store.references(device)?;
            let mut len = end - from;
            if !compressed {
                len = len.min(behind - device);
            }
            return Ok(Some(FileRun {
                start: from * BLOCK as u64,
                len: len * BLOCK as u64,
                device: Some(device * BLOCK as u64),
                unwritten: e.kind == EXT_PREALLOC,
                compressed,
                encrypted: self.selected_is_encrypted(),
                shared: references > 1 || e.generation <= self.sv_last_snapshot,
            }));
        }
    }
}

/// See `Volume::next_run`. All numbers are bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRun {
    pub start: u64,
    /// Whole blocks, also at the end of the file.
    pub len: u64,
    /// `None`: a small file, whose data is in the tree.
    pub device: Option<u64>,
    /// Preallocated: reads as zeros.
    pub unwritten: bool,
    pub compressed: bool,
    pub encrypted: bool,
    /// Another file has blocks of the same extent, or a snapshot could.
    pub shared: bool,
}
