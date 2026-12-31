// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Calls for a frontend that keeps file data and times in a cache of its own
//! and writes them later (the Linux kernel module's page cache). Only that
//! frontend uses them; `write_at` and `setattr_with` are unchanged.
//!
//! Such a frontend has already told its caller that a change succeeded, so it
//! checks the space before it accepts the change (`cached_room`). Its
//! estimate can still fall short: deletions under a snapshot take blocks
//! without giving any back. A `promised` call covers that: it may use what
//! other work leaves for deletions (`Class::Giving`), as ext4's delayed
//! allocation uses its reserved clusters.

use super::*;

/// So many at most are written together: what is kept to undo it stays small.
const MOST_PIECES: usize = 64;

/// A part of a file: `len` bytes at `off`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Piece {
    pub off: u64,
    pub len: u64,
}

impl Piece {
    /// Its first block and the one behind its last, if it is made of whole blocks.
    fn blocks(self) -> Option<core::ops::Range<u64>> {
        let end = self.off.checked_add(self.len)?;
        let whole = |n: u64| n.is_multiple_of(BLOCK as u64);
        (self.len > 0 && whole(self.off) && whole(end))
            .then_some(self.off / BLOCK as u64..end / BLOCK as u64)
    }
}

impl<D: BlockDevice> Volume<D> {
    /// Write at most `WRITE_TXN_BLOCKS` blocks of `data` at `off` and set the
    /// attributes of `a` in the same transaction: all or nothing. The times
    /// come from `a` alone (`stamp_write` is for clients that send theirs
    /// later). Returns the inode after the write.
    pub fn write_cached(
        &mut self,
        r: InodeRef,
        off: u64,
        data: &[u8],
        a: &SetAttr,
        promised: bool,
    ) -> Result<InodeItem> {
        if !a.times_valid() || data.is_empty() {
            return Err(NxfsError::Invalid);
        }
        let end = off
            .checked_add(data.len() as u64)
            .filter(|&e| e <= i64::MAX as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        let (b0, b1) = (off / BLOCK as u64, end.div_ceil(BLOCK as u64));
        if b1 - b0 > WRITE_TXN_BLOCKS {
            return Err(NxfsError::Invalid);
        }
        // (Not as the result of the transaction, as in `setattr_as`.)
        let mut item = None;
        self.write_call(r, off, data.len() as u64, promised, |v, i| {
            let i = item.insert(i);
            let times = (i.mtime, i.ctime);
            v.write_any(r.ino, i, off, data)?;
            (i.mtime, i.ctime) = times;
            v.finish_cached(r.ino, i, a)
        })?;
        item.ok_or(NxfsError::Invalid)
    }

    /// The attributes that go with a write from the page cache.
    #[inline(never)]
    fn finish_cached(&mut self, ino: u64, i: &mut InodeItem, a: &SetAttr) -> Result<()> {
        a.apply(i);
        self.strip_in(ino, i)?;
        i.ctime = a.ctime.unwrap_or(i.ctime);
        self.put_inode(ino, i)
    }

    /// `write_cached` for several pieces of the file, whose data is in `data` one behind
    /// the other. They are in order and have nothing in common.
    /// Writes the first ones, as many as can be written together, at least one: all of
    /// these or none. Returns the inode and their number.
    pub fn write_cached_pieces(
        &mut self,
        r: InodeRef,
        pieces: &[Piece],
        data: &[u8],
        a: &SetAttr,
        promised: bool,
    ) -> Result<(InodeItem, usize)> {
        let (first, rest) = pieces.split_first().ok_or(NxfsError::Invalid)?;
        if !rest.is_empty()
            && a.times_valid()
            && let Some(done) = self.write_together(r, pieces, data, a, promised)?
        {
            return Ok(done);
        }
        let len = usize::try_from(first.len).map_err(|_| NxfsError::Invalid)?;
        let data = data.get(..len).ok_or(NxfsError::Invalid)?;
        Ok((self.write_cached(r, first.off, data, a, promised)?, 1))
    }

    /// `write_cached_pieces` for more than one piece; `None`: they cannot be written
    /// together.
    #[inline(never)]
    fn write_together(
        &mut self,
        r: InodeRef,
        pieces: &[Piece],
        data: &[u8],
        a: &SetAttr,
        promised: bool,
    ) -> Result<Option<(InodeItem, usize)>> {
        let class = match promised {
            true => Class::Giving,
            false => Class::Adding,
        };
        let (n, bytes, cost) = self.scattered(r, pieces, class)?;
        if n < 2 {
            return Ok(None);
        }
        let data = data.get(..bytes).ok_or(NxfsError::Invalid)?;
        let mut item = None;
        let done = self.txn(class, cost, |v| {
            let i = item.insert(v.writable(r)?);
            v.write_scattered(r.ino, i, &pieces[..n], data)?;
            v.finish_cached(r.ino, i, a)
        });
        match done {
            Ok(()) => Ok(item.map(|i| (i, n))),
            // (The cost was a guess. A group has nothing undone yet, so it has to fail.)
            Err(NxfsError::NoSpace) if !self.grouped => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// How many of `pieces` `write_scattered` can take, from the first one on, their
    /// bytes, and what that costs. Not more than there is room for as it is.
    #[inline(never)]
    fn scattered(
        &mut self,
        r: InodeRef,
        pieces: &[Piece],
        class: Class,
    ) -> Result<(usize, usize, Cost)> {
        let i = self.writable(r)?;
        let (mut n, mut total, mut end) = (0, 0, 0);
        let mut cost = (Cost::INODE + self.strip_cost(r.ino)?).guessed();
        if self.selected_is_encrypted()
            || self.store.has_raidz()
            || self.is_read_only()
            || self.changes_lost()
            || self.inline_data(r.ino)?.is_some()
        {
            return Ok((0, 0, cost));
        }
        self.store.refresh_blocked();
        for piece in pieces.iter().take(MOST_PIECES) {
            // Whole blocks in front of the end of the file that go to new places as
            // they are.
            let Some(at) = piece.blocks() else { break };
            let blocks = at.end - at.start;
            if at.start < end
                || at.end > i.size / BLOCK as u64
                || blocks > 1 && self.compress_on(&i)
                || total + blocks > WRITE_TXN_BLOCKS
            {
                break;
            }
            let there = self.prealloc_blocks_in(r.ino, at.start, at.end)?;
            if there.blocks > 0 {
                break;
            }
            let old = there.others;
            // (One piece for each run. `Cost::punched` would count checksums for the
            // largest extents, which this cannot free: only what it writes over.)
            let with = cost
                + Cost::items(old + 1, 2)
                + Cost::written(blocks, 1)
                + Cost::freed(blocks, old)
                + Cost::cut(old.min(2));
            if !self.store.has_room_with_chunk(class, &with) {
                break;
            }
            (cost, end) = (with, at.end);
            (n, total) = (n + 1, total + blocks);
        }
        Ok((n, total as usize * BLOCK, cost))
    }

    /// Write the `pieces` that `scattered` has chosen: new blocks for all of them, next
    /// to each other as far as possible, then the mappings.
    #[inline(never)]
    fn write_scattered(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        pieces: &[Piece],
        data: &[u8],
    ) -> Result<()> {
        let blocks = data.as_chunks::<BLOCK>().0;
        let subvol = self.store.selected();
        let mut crcs = Vec::new();
        let mut left = pieces.iter().filter_map(|p| p.blocks());
        let mut piece = 0..0;
        let mut done = 0;
        while done < blocks.len() {
            let want = (blocks.len() - done) as u64;
            let (start, len) = self.store.alloc_for_pieces(want)?;
            let part = &blocks[done..done + len as usize];
            crcs.clear();
            crcs.try_reserve_exact(part.len()).map_err(|_| no_mem())?;
            crcs.extend(part.iter().map(|b| crc32c(b)));
            for (k, run) in part.chunks(IO_RUN_BLOCKS as usize).enumerate() {
                let to = start + k as u64 * IO_RUN_BLOCKS;
                self.store.write_data_run(to, run.as_flattened())?;
            }
            self.csum_insert(start, &crcs)?;
            let (mut at, end) = (start, start + len);
            while at < end {
                if piece.is_empty() {
                    piece = left.next().ok_or(NxfsError::Invalid)?;
                }
                let n = (piece.end - piece.start).min(end - at);
                let backref = BackRef::Data {
                    subvol,
                    ino,
                    offset: piece.start * BLOCK as u64,
                };
                self.store.note_data(at, n, backref)?;
                let new = FileExtent::written(at, n, self.store.txn_gen());
                let freed = self.map_over(ino, piece.start, &new)?;
                i.blocks = i
                    .blocks
                    .checked_add(n)
                    .and_then(|b| b.checked_sub(freed))
                    .ok_or(NxfsError::Corrupted)?;
                (piece.start, at) = (piece.start + n, at + n);
            }
            done += len as usize;
        }
        Ok(())
    }

    /// Whether a write of `len` bytes at `off` goes only to blocks that `fallocate` has
    /// reserved. It may then use what deletions need, like a `promised` one, and a
    /// frontend need not refuse it because `cached_room` is used up.
    pub fn write_is_reserved(&mut self, r: InodeRef, off: u64, len: u64) -> Result<bool> {
        self.writable(r)?;
        let end = off.checked_add(len).ok_or(NxfsError::FileTooLarge)?;
        let (b0, b1) = (off / BLOCK as u64, end.div_ceil(BLOCK as u64));
        Ok(self.write_cost(r.ino, b0, b1)?.1)
    }

    /// `setattr_with` for changes the frontend accepted earlier (file times).
    pub fn setattr_promised(&mut self, r: InodeRef, a: &SetAttr) -> Result<InodeItem> {
        self.setattr_as(Class::Giving, r, a)
    }

    /// Blocks that later writes can count on now: what ordinary writes may
    /// use, without what the running batch still needs for its commit and
    /// what the up-front check of one more call asks for, also if that replaces
    /// a part of a mapping. It is a low estimate while a batch is open. It counts blocks: a page that becomes an
    /// extent of its own also takes room in the trees and lets the reserves
    /// grow, so a frontend has to count more than one block for each page
    /// (the kernel module: eight).
    pub fn cached_room(&self) -> u64 {
        if self.is_read_only() || self.changes_lost() {
            return 0;
        }
        self.store.room_for_pages()
    }
}
