// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Reading and writing blocks of chunks.

use super::*;

impl<D: BlockDevice> Pool<D> {
    /// Index of the member on seat `seat`. (Opening has checked that every stripe is
    /// on a member, and one that has stripes is not taken out.)
    pub(crate) fn at(&self, seat: u16) -> usize {
        let at = self.members.iter().position(|m| m.seat == seat);
        debug_assert!(at.is_some(), "stripe on no member");
        at.unwrap_or(0)
    }

    pub(super) fn chunk_of(&self, b: u64) -> Option<&ChunkItem> {
        let (_, c) = self.chunks.range(..=b).next_back()?;
        (b < c.logical + c.len).then_some(c)
    }

    /// The device of member `m` if it is read and written.
    pub(super) fn used(&self, m: usize) -> Option<&D> {
        let m = self.members.get(m)?;
        m.dev.as_ref().filter(|_| m.is_written())
    }

    pub(super) fn used_mut(&mut self, m: usize) -> Option<&mut D> {
        let m = self.members.get_mut(m)?;
        let used = m.is_written();
        m.dev.as_mut().filter(|_| used)
    }

    /// Whether nothing new may be put where member `m` has a stripe.
    pub(super) fn blocks_writes(&self, m: usize) -> bool {
        !self.members[m].is_written() && !self.write_degraded && !self.device_tree_only
    }

    pub(super) fn may_lack(&self, m: usize) -> DevResult<()> {
        if self.blocks_writes(m) {
            Err(-5)
        } else {
            Ok(())
        }
    }

    /// Write block `ph` of member `m`, as a part of a write to all that have it: one
    /// that is not written is left out, and one that fails is given up if the others
    /// have everything.
    pub(super) fn put(&mut self, m: usize, ph: u64, buf: &[u8; BLOCK_SIZE]) -> DevResult<()> {
        // (Where the second place is, is asked first: `m` can fail and leave.)
        let copy = self.move_copy(m, ph);
        for (m, ph) in core::iter::once((m, ph)).chain(copy) {
            if let Some(d) = self.used_mut(m)
                && let Err(e) = d.write_block(ph, buf)
            {
                self.fail_member(m, e)?;
            }
        }
        Ok(())
    }

    /// The same, but an error is the caller's.
    pub(super) fn put_one(&mut self, m: usize, ph: u64, buf: &[u8; BLOCK_SIZE]) -> DevResult<()> {
        let copy = self.move_copy(m, ph);
        self.used_mut(m).ok_or(-5)?.write_block(ph, buf)?;
        if let Some((m, ph)) = copy
            && let Some(d) = self.used_mut(m)
        {
            d.write_block(ph, buf)?;
        }
        Ok(())
    }

    /// The new place of block `ph` of member `m`, if it is in a stripe that is being
    /// moved (POOLS 9).
    pub(super) fn move_copy(&self, m: usize, ph: u64) -> Option<(usize, u64)> {
        let (m, at, ..) = self.moved_place(m, ph)?;
        Some((m, at))
    }

    /// Where a new block `b` of a mirror goes.
    pub(super) fn targets(&self, b: u64) -> DevResult<Vec<(usize, u64)>> {
        let c = self.chunk_of(b).ok_or(-5)?;
        let mut out = Vec::new();
        for &(seat, p) in &c.stripes {
            let m = self.at(seat);
            self.may_lack(m)?;
            out.push((m, p + (b - c.logical)));
        }
        // (`put` leaves out who is not written, but not everybody.)
        let any = out.iter().any(|&(m, _)| self.used(m).is_some());
        if any { Ok(out) } else { Err(-5) }
    }

    /// Where the bytes of `b` are: the copies of a mirrored block, or every position
    /// of its RAID-Z row.
    pub(crate) fn holders(&self, b: u64) -> Vec<(usize, u64)> {
        if let Some(z) = self.rz_pos(b) {
            let all = 0..z.p + z.cols_in_row;
            return all.map(|k| self.rz_place(&z, k)).collect();
        }
        self.chunk_of(b).map_or_else(Vec::new, |c| {
            let place = |s: &(u16, u64)| (self.at(s.0), s.1 + (b - c.logical));
            c.stripes.iter().map(place).collect()
        })
    }

    /// The same, but only where it can be read: on current members.
    pub(super) fn readable(&self, b: u64) -> Vec<(usize, u64)> {
        let mut out = match self.rz_pos(b) {
            Some(z) => alloc::vec![self.rz_place(&z, z.p + z.col)],
            None => self.holders(b),
        };
        out.retain(|&(m, _)| self.members[m].is_online());
        out
    }

    /// The device for member `m`, which is not current, that had something once: the one
    /// that it replaces, or its own.
    pub(super) fn old_dev(&self, m: usize) -> Option<&D> {
        let mem = self.members.get(m).filter(|m| !m.is_online())?;
        let own = || mem.dev.as_ref().filter(|_| mem.had_something());
        self.replaced_dev(m).or_else(own)
    }

    pub(super) fn has_old(&self, m: usize) -> bool {
        self.old_dev(m).is_some()
    }

    /// Where a mirrored block may be, too, on members that are behind. Only for a
    /// reader who can prove what it gets.
    fn old_places(&self, b: u64) -> Vec<(usize, u64)> {
        let mut out = self.holders(b);
        out.retain(|&(m, _)| self.has_old(m));
        out
    }

    /// In how many ways block `b` can be read: first those that count, then those
    /// that need a proof (POOLS 8: "any copy with the right CRC is a good copy").
    pub fn copies_of(&self, b: u64) -> usize {
        match self.rz_pos(b) {
            Some(z) => self.rz_alternatives(&z).len() + self.rz_old_alternatives(&z).len(),
            None => self.readable(b).len() + self.old_places(b).len(),
        }
    }

    /// Read it in the way `i`.
    pub fn read_copy(&self, b: u64, i: usize, buf: &mut [u8; BLOCK_SIZE]) -> DevResult<()> {
        if let Some(z) = self.rz_pos(b) {
            let mut alts = self.rz_alternatives(&z);
            if i >= alts.len() {
                alts.extend(self.rz_old_alternatives(&z));
            }
            *buf = self.rz_solve(&z, alts.get(i).ok_or(-5)?)?;
            return Ok(());
        }
        let places = self.readable(b);
        let dev = |m: usize| self.members[m].dev.as_ref();
        let (dev, p) = match i.checked_sub(places.len()) {
            None => (dev(places[i].0), places[i].1),
            Some(i) => {
                let &(m, p) = self.old_places(b).get(i).ok_or(-5)?;
                (self.old_dev(m), p)
            }
        };
        dev.ok_or(-5)?.read_block(p, buf).noted()
    }
}
