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
        self.write_call(r, off, data.len() as u64, promised, |v, mut i| {
            let times = (i.mtime, i.ctime);
            if let Some(old) = v.inline_write_data(r.ino, &i, end)? {
                v.write_inline(r.ino, &mut i, off, data, old)?;
            } else {
                v.write_inner(r.ino, &mut i, off, data)?;
            }
            (i.mtime, i.ctime) = times;
            a.apply(&mut i);
            v.strip_in(r.ino, &mut i)?;
            i.ctime = a.ctime.unwrap_or(i.ctime);
            v.put_inode(r.ino, &mut i)?;
            Ok(i)
        })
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
