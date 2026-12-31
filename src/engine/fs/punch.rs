// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Unmap file blocks [s, e): trims and splits extents, frees the
    /// blocks no longer referenced. Returns the number of blocks freed. The caller
    /// has counted what it changes.
    pub(crate) fn punch(&mut self, ino: u64, s: u64, e: u64) -> Result<u64> {
        let mut freed = 0;
        let mut at = s;
        while at < e
            && let Some((fb, x)) = self.next_extent(ino, at, e)?
        {
            at = self.end_of_step(fb, &x, at, s, e)?;
            freed += self.punch_one(ino, fb, &x, s, e, None)?;
        }
        Ok(freed)
    }

    /// Map the file blocks from `fb` on to `new`, in the place of what was there.
    /// Returns as `punch`.
    pub(super) fn map_over(&mut self, ino: u64, fb: u64, new: &FileExtent) -> Result<u64> {
        let end = fb.checked_add(new.lblocks()).ok_or(NxfsError::Corrupted)?;
        // Mostly this is all in one extent: then one step does both.
        if let Some((s, x)) = self.extent_any_at(ino, fb)?
            && self.end_of_step(s, &x, fb, fb, end)? == end
        {
            return self.punch_one(ino, s, &x, fb, end, Some(new));
        }
        let freed = self.punch(ino, fb, end)?;
        let key = Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64);
        self.store.insert(SV, key, &new.encode())?;
        Ok(freed)
    }

    /// Like `punch`, but at most `max_items` extent items, and only as many as there
    /// is room for (`may_free`), with `close` for what the caller changes then.
    /// Returns (blocks freed, done); `done` is false when extents remain.
    /// `NoSpace`: there was not even room for a piece of the first one.
    pub(crate) fn punch_limited(
        &mut self,
        ino: u64,
        s: u64,
        e: u64,
        max_items: usize,
        close: &Cost,
    ) -> Result<(u64, bool)> {
        let mut freed = 0;
        let mut at = s;
        let mut items = 0;
        let mut budget = self.store.commit_budget();
        while at < e
            && let Some((fb, x)) = self.next_extent(ino, at, e)?
        {
            if items == max_items
                || items >= COMMIT_MIN_FREES && self.store.commit_is_full(&mut budget)?
            {
                return Ok((freed, false));
            }
            let end = self.end_of_step(fb, &x, at, s, e)?;
            let key = Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64);
            let step = if end == fb + x.lblocks() {
                self.free_from(&key, &x, s.saturating_sub(fb), close)?
            } else {
                // What stays behind the hole needs a new item.
                let keys = [key, inode_key(ino)];
                match self.may_free(&keys, &(Cost::punched(1) + *close))? {
                    true => Freed::All(self.punch_one(ino, fb, &x, s, e, None)?),
                    false => Freed::Nothing,
                }
            };
            match step {
                Freed::All(n) => freed += n,
                Freed::Part(n) => return Ok((freed + n, false)),
                Freed::Nothing if items == 0 => return Err(NxfsError::NoSpace),
                Freed::Nothing => return Ok((freed, false)),
            }
            items += 1;
            at = end;
        }
        Ok((freed, true))
    }

    /// Where a hole [s, e) ends in the extent `x` at file block `fb`; it goes on at
    /// `at`. Each step must advance: overlapping extents are damage.
    fn end_of_step(&self, fb: u64, x: &FileExtent, at: u64, s: u64, e: u64) -> Result<u64> {
        if x.is_mapped() {
            self.store.run_end(x.disk_start, x.disk_len)?;
        } else if x.kind != EXT_LOST {
            return Err(NxfsError::Corrupted);
        }
        let end = fb.checked_add(x.lblocks()).ok_or(NxfsError::Corrupted)?;
        let end = end.min(e);
        if end <= fb.max(s) || end <= at || end.checked_mul(BLOCK as u64).is_none() {
            return Err(NxfsError::Corrupted);
        }
        Ok(end)
    }

    /// Take [s, e) out of the extent `x` at file block `fb`; `new` comes there. Returns
    /// the number of blocks of the file that this was; lost ones do not count.
    fn punch_one(
        &mut self,
        ino: u64,
        fb: u64,
        x: &FileExtent,
        s: u64,
        e: u64,
        new: Option<&FileExtent>,
    ) -> Result<u64> {
        let n = x.lblocks();
        let (os, oe) = (fb.max(s), (fb + n).min(e));
        let key = |b: u64| Key::new(ino, T_EXTENT_DATA, b * BLOCK as u64);
        // (The item first: see `free_from`. What stays in front keeps its key.)
        let front = match fb < os {
            true => Some((key(fb), x.part(0, os - fb)?.encode())),
            false => None,
        };
        let new = new.map(|new| (key(os), new.encode()));
        let behind = match fb + n > oe {
            true => Some((key(oe), x.part(oe - fb, fb + n - oe)?.encode())),
            false => None,
        };
        let mut items = [(Key::MIN, &[][..]); 3];
        let mut count = 0;
        for (k, v) in [&front, &new, &behind].into_iter().flatten() {
            items[count] = (*k, &v[..]);
            count += 1;
        }
        self.store.replace(SV, &key(fb), &items[..count])?;
        let remaining = i64::from(fb < os) + i64::from(fb + n > oe);
        let mapping = x.mapping();
        if let Some(m) = mapping
            && x.compression == 0
        {
            self.unmap_data(&m, x.disk_start + (os - fb), oe - os, remaining)?;
        } else if let Some(m) = mapping
            && remaining == 0
        {
            self.unmap_all(&m)?;
        } else if let Some(m) = mapping {
            // A compressed extent cannot be split physically: pieces keep
            // referencing it through `extent_offset`; its blocks are
            // freed with the last reference.
            let key_owner = self.store.key_owner();
            self.store.add_data_ref(&m, key_owner, remaining - 1)?;
        }
        Ok(match mapping {
            Some(_) => oe - os,
            None => 0,
        })
    }
}
