// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Take the reference of a whole mapping away.
    pub(crate) fn unmap_all(&mut self, m: &Mapping) -> Result<()> {
        self.unmap_data(m, m.start, m.len, 0)
    }

    /// Drop the reference of mapping `m` to its blocks [cut, cut + cut_len);
    /// `remaining`
    /// = pieces of the item that stay (FORMAT 7.2).
    /// - Shared extent (refcount > 1): its refcount changes by
    ///   `remaining - 1`; nothing is freed.
    /// - Last reference (refcount 1): this item is the only reference to
    ///   the extent's live run (the part around the mapping that no free in
    ///   this transaction cut off, which becomes its own item at commit).
    ///   Every block of that run outside the surviving pieces is released:
    ///   the cut and bookend space no item maps any more. Raidz frees whole
    ///   rows only (POOLS 3), so a partly released row stays in
    ///   the extent.
    /// - If two pieces survive and nothing between them was freed, they
    ///   still lie in one extent item, which then has two references
    ///   (refcount = mapping items, FORMAT 7.2).
    ///
    /// `Corrupted`, with nothing changed, if the mapping does not fit its extent
    /// item (FORMAT 7.2).
    pub(crate) fn unmap_data(
        &mut self,
        m: &Mapping,
        cut: u64,
        cut_len: u64,
        remaining: i64,
    ) -> Result<()> {
        let key_owner = self.store.key_owner();
        let (rs, len, rc) = self.store.mapped_extent(m, key_owner)?;
        if rc > 1 {
            return self.store.add_ref(m.start, remaining - 1);
        }
        let (re, map_end) = (rs + len, m.end()?);
        let cut_end = cut.checked_add(cut_len).ok_or(NxfsError::Corrupted)?;
        if cut < m.start || cut_end > map_end {
            return Err(NxfsError::Corrupted);
        }
        let mut keep = super::super::store::RangeSet::default();
        keep.insert(m.start, m.len);
        keep.remove(cut, cut_len);
        let mut b = rs;
        while b < re {
            match keep.first_overlap(b, re) {
                Some((a, e)) if a <= b => b = e,
                Some((a, _)) => {
                    self.release_data(b, a - b, (rs, re))?;
                    b = a;
                }
                None => {
                    self.release_data(b, re - b, (rs, re))?;
                    b = re;
                }
            }
        }
        if cut > m.start && cut_end < map_end && !self.store.freed_in_txn(cut, cut_len) {
            debug_assert_eq!(remaining, 2);
            self.store.add_ref(m.start, 1)?;
        }
        Ok(())
    }

    /// Release data blocks; `of`: as for `Store::free_part`.
    pub(super) fn release_data(&mut self, start: u64, len: u64, of: (u64, u64)) -> Result<()> {
        let sv = self.store.selected();
        self.store.clear_proofs(sv, start, len)?;
        self.store.free_part(start, len, of)
    }
}
