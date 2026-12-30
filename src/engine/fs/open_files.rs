// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    pub(super) fn open_item(&mut self, r: InodeRef, i: &InodeItem) -> Result<()> {
        if i.generation != r.generation {
            return Err(NxfsError::Stale);
        }
        let e = self.open.entry(r.ino).or_insert((r.generation, 0));
        if e.0 != r.generation {
            return Err(NxfsError::Stale);
        }
        e.1 = e.1.checked_add(1).ok_or(NxfsError::Invalid)?;
        Ok(())
    }

    pub fn open(&mut self, r: InodeRef) -> Result<()> {
        let i = self.checked(r)?;
        self.open_item(r, &i)
    }

    /// Drop one open handle. The handle's generation must match the one it
    /// was opened with; the last release of an orphaned
    /// inode reclaims it.
    pub fn release(&mut self, r: InodeRef) -> Result<()> {
        let e = self.open.get_mut(&r.ino).ok_or(NxfsError::Invalid)?;
        if e.0 != r.generation {
            return Err(NxfsError::Stale);
        }
        e.1 -= 1;
        if e.1 == 0 {
            self.open.remove(&r.ino);
            if !self.store.is_read_only()
                && !self.changes_lost()
                && self.inode(r.ino).is_ok_and(|i| i.nlink == 0)
                && self.store.mark_has(self.store.selected(), r.ino)?
            {
                self.reclaim_after_commit(r.ino);
            }
        }
        Ok(())
    }
}
