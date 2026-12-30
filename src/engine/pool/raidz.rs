// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Pool<D> {
    /// RAID-Z position of logical block `b` (None outside raidz chunks).
    pub fn rz_pos(&self, b: u64) -> Option<RzPos> {
        let c = self.chunk_of(b)?;
        let (p, d) = c.raidz()?;
        let off = b - c.logical;
        let row = off / d;
        Some(RzPos {
            chunk: c.logical,
            row,
            col: (off % d) as usize,
            p: p as usize,
            d: d as usize,
            w: c.stripes.len(),
            cols_in_row: (c.len - row * d).min(d) as usize,
        })
    }

    /// (member, physical block) of position `k` of `z`'s row.
    pub(super) fn rz_place(&self, z: &RzPos, k: usize) -> (usize, u64) {
        let c = &self.chunks[&z.chunk];
        let (dev, start) = c.stripes[(z.row as usize + k) % z.w];
        (self.at(dev), start + z.row)
    }

    /// Positions of `z`'s row that cannot be read (their member is not current).
    /// While the row is being written its parity is in memory, a column that
    /// was not written yet counts as zeros (`rz_read`), and one that is
    /// being rebuilt does hold the columns that were.
    fn rz_unavailable(&self, z: &RzPos) -> Vec<usize> {
        let row = self.pending.get(&(z.chunk, z.row));
        (0..z.p + z.cols_in_row)
            .filter(|&k| {
                let mem = &self.members[self.rz_place(z, k).0];
                match row {
                    Some(a) if k < z.p || a.cols & (1 << (k - z.p)) == 0 => false,
                    Some(_) => !mem.is_written(),
                    None => !mem.is_online(),
                }
            })
            .collect()
    }

    /// Erasure sets to try for `z`'s column, in order: none (direct read),
    /// the column itself (rebuilt from P), then for raidz2 the column with
    /// P (rebuilt from Q) and the column with each other data column
    /// (rebuilt from P and Q). Known-unavailable positions are always
    /// erased; sets with more erasures than parity are dropped.
    pub(super) fn rz_alternatives(&self, z: &RzPos) -> Vec<Vec<usize>> {
        Self::rz_sets(z, &self.rz_unavailable(z))
    }

    /// More of them for a reader who can prove what it gets: also with what is on
    /// members that are behind.
    pub(super) fn rz_old_alternatives(&self, z: &RzPos) -> Vec<Vec<usize>> {
        let known = self.rz_unavailable(z);
        let all = 0..z.p + z.cols_in_row;
        let gone = all.filter(|k| known.contains(k) && !self.has_old(self.rz_place(z, *k).0));
        let gone: Vec<usize> = gone.collect();
        if gone == known || self.pending.contains_key(&(z.chunk, z.row)) {
            return Vec::new();
        }
        let mut sets = Self::rz_sets(z, &gone);
        let first = self.rz_alternatives(z);
        sets.retain(|s| !first.contains(s));
        sets
    }

    fn rz_sets(z: &RzPos, known: &[usize]) -> Vec<Vec<usize>> {
        let x = z.p + z.col;
        let mut out: Vec<Vec<usize>> = Vec::new();
        let mut push = |extra: &[usize]| {
            let mut e = known.to_vec();
            for &k in extra {
                if !e.contains(&k) {
                    e.push(k);
                }
            }
            e.sort_unstable();
            if e.len() <= z.p && !out.contains(&e) {
                out.push(e);
            }
        };
        if !known.contains(&x) {
            push(&[]);
        }
        push(&[x]);
        if z.p == 2 {
            push(&[x, 0]);
            for y in z.p..z.p + z.cols_in_row {
                if y != x {
                    push(&[x, y]);
                }
            }
        }
        out
    }

    /// The block at position `k` of `z`'s row: from memory where the row is
    /// being written (see `rz_unavailable`), else from its member.
    fn rz_read(&self, z: &RzPos, k: usize) -> core::result::Result<[u8; BLOCK_SIZE], i32> {
        if let Some(a) = self.pending.get(&(z.chunk, z.row)) {
            if k < z.p {
                return Ok(if k == 0 { *a.p } else { *a.q });
            }
            if a.cols & (1 << (k - z.p)) == 0 {
                return Ok([0u8; BLOCK_SIZE]);
            }
        }
        let (m, ph) = self.rz_place(z, k);
        let mut b = [0u8; BLOCK_SIZE];
        // (Whom the caller does not want is among the erased ones. A row that is being
        // written is on nothing but the members.)
        let old = match self.pending.contains_key(&(z.chunk, z.row)) {
            true => None,
            false => self.old_dev(m),
        };
        let dev = old.or(self.members[m].dev.as_ref()).ok_or(-5)?;
        dev.read_block(ph, &mut b).noted()?;
        Ok(b)
    }

    /// `z`'s data column with the positions in `e` treated as erased.
    pub(super) fn rz_solve(
        &self,
        z: &RzPos,
        e: &[usize],
    ) -> core::result::Result<[u8; BLOCK_SIZE], i32> {
        let x = z.p + z.col;
        if !e.contains(&x) {
            return self.rz_read(z, x);
        }
        let data_lost: Vec<usize> = e.iter().copied().filter(|&k| k >= z.p).collect();
        let p_ok = !e.contains(&0);
        let q_ok = z.p == 2 && !e.contains(&1);
        // Syndromes over the surviving data columns.
        let mut sp = [0u8; BLOCK_SIZE];
        let mut sq = [0u8; BLOCK_SIZE];
        for k in z.p..z.p + z.cols_in_row {
            if data_lost.contains(&k) {
                continue;
            }
            let b = self.rz_read(z, k)?;
            xor_into(&mut sp, &b);
            if q_ok {
                mul_xor_into(&mut sq, &b, qcoef(k - z.p));
            }
        }
        match data_lost.len() {
            1 if p_ok => {
                xor_into(&mut sp, &self.rz_read(z, 0)?);
                Ok(sp)
            }
            1 if q_ok => {
                xor_into(&mut sq, &self.rz_read(z, 1)?);
                let inv = crate::gf256::gf_inv(qcoef(z.col));
                let mut out = [0u8; BLOCK_SIZE];
                for (o, v) in out.iter_mut().zip(sq.iter()) {
                    *o = crate::gf256::gf_mul(*v, inv);
                }
                Ok(out)
            }
            2 if p_ok && q_ok => {
                // D_x ^ D_y = Pxy and g^x D_x ^ g^y D_y = Qxy.
                xor_into(&mut sp, &self.rz_read(z, 0)?);
                xor_into(&mut sq, &self.rz_read(z, 1)?);
                let y = data_lost.iter().copied().find(|&k| k != x).ok_or(-5)?;
                let (gx, gy) = (qcoef(z.col), qcoef(y - z.p));
                let den = gx ^ gy;
                let mut out = [0u8; BLOCK_SIZE];
                for i in 0..BLOCK_SIZE {
                    let num = sq[i] ^ crate::gf256::gf_mul(gy, sp[i]);
                    out[i] = crate::gf256::gf_div(num, den);
                }
                Ok(out)
            }
            _ => Err(-5),
        }
    }

    /// Write `z`'s data column and fold it into the row's parity; a full
    /// row writes its parity at once (POOLS.md 9.1: a row belongs to
    /// one allocation, written in one transaction).
    pub(super) fn rz_write(
        &mut self,
        z: &RzPos,
        buf: &[u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        let (m, ph) = self.rz_place(z, z.p + z.col);
        self.may_lack(m)?;
        let key = (z.chunk, z.row);
        // Written again: its old value leaves the parity. If it cannot be
        // read, the parity would be wrong.
        let old = match self.pending.get(&key) {
            Some(a) if a.cols & (1 << z.col) != 0 => {
                let mut r = Err(-5);
                for e in self.rz_alternatives(z) {
                    r = self.rz_solve(z, &e);
                    if !matches!(r, Err(e) if e != crate::storage::ENOMEM) {
                        break;
                    }
                }
                Some(r?)
            }
            _ => None,
        };
        self.put(m, ph, buf)?;
        let seq = self.pending_seq;
        let acc = self.pending.entry(key).or_insert_with(|| RowAcc {
            p: alloc::boxed::Box::new([0u8; BLOCK_SIZE]),
            q: alloc::boxed::Box::new([0u8; BLOCK_SIZE]),
            cols: 0,
            seq,
        });
        if acc.seq == seq {
            self.pending_seq += 1;
        }
        if let Some(o) = old {
            xor_into(&mut acc.p, &o);
            mul_xor_into(&mut acc.q, &o, qcoef(z.col));
        }
        xor_into(&mut acc.p, buf);
        mul_xor_into(&mut acc.q, buf, qcoef(z.col));
        acc.cols |= 1 << z.col;
        if acc.cols.count_ones() as usize == z.cols_in_row {
            self.rz_finish_row(key)?;
        }
        Ok(())
    }

    /// Complete a pending row: zero-fill unwritten data columns (padding)
    /// and write P (and Q).
    pub(super) fn rz_finish_row(&mut self, key: (u64, u64)) -> core::result::Result<(), i32> {
        let Some(acc) = self.pending.remove(&key) else {
            return Ok(());
        };
        let c = self.chunks.get(&key.0).ok_or(-5)?;
        let (p, d) = c.raidz().ok_or(-5)?;
        let z = RzPos {
            chunk: key.0,
            row: key.1,
            col: 0,
            p: p as usize,
            d: d as usize,
            w: c.stripes.len(),
            cols_in_row: (c.len - key.1 * d).min(d) as usize,
        };
        let zero = [0u8; BLOCK_SIZE];
        for col in 0..z.cols_in_row {
            if acc.cols & (1 << col) == 0 {
                let (m, ph) = self.rz_place(&z, z.p + col);
                self.put(m, ph, &zero)?;
            }
        }
        for (k, par) in [(0usize, &acc.p), (1, &acc.q)].into_iter().take(z.p) {
            let (m, ph) = self.rz_place(&z, k);
            self.may_lack(m)?;
            self.put(m, ph, par)?;
        }
        Ok(())
    }

    /// Parity `k` (0: P, 1: Q) of a row with these data columns.
    pub(crate) fn rz_parity(cols: &[[u8; BLOCK_SIZE]], k: usize) -> [u8; BLOCK_SIZE] {
        let mut out = [0; BLOCK_SIZE];
        for (c, d) in cols.iter().enumerate() {
            mul_xor_into(&mut out, d, if k == 0 { 1 } else { qcoef(c) });
        }
        out
    }

    /// The logical blocks of `z`'s row (its data columns).
    pub fn rz_row_blocks(&self, z: &RzPos) -> Vec<u64> {
        let base = z.chunk + z.row * z.d as u64;
        (0..z.cols_in_row as u64).map(|c| base + c).collect()
    }

    /// Whether member `m` holds a position of `z`'s row.
    pub fn rz_on_member(&self, z: &RzPos, m: usize) -> bool {
        (0..z.p + z.cols_in_row).any(|k| self.rz_place(z, k).0 == m)
    }

    /// RAID-Z geometry of block `b`'s chunk: (chunk start, chunk length,
    /// data blocks per row); None outside raidz chunks.
    pub fn rz_geometry(&self, b: u64) -> Option<(u64, u64, u64)> {
        let c = self.chunk_of(b)?;
        let (_, d) = c.raidz()?;
        Some((c.logical, c.len, d))
    }
}
