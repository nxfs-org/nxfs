// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Making the copies of a block, or a row of RAID-Z, right: what a rebuild, a scrub and
//! the move of a stripe have in common (`POOLS.md` 8 to 10).

use super::*;
use crate::engine::pool::{Pool, RzPos};
use crate::engine::store::{BackRef as Owner, EXT_META, ExtentItem, RangeSet, next_key};
use crate::format::items::window::Checksums;
use crate::format::node::is_the_copy;

type Block = [u8; BLOCK];

/// An error can go away. So often is a place read before nobody has the block.
const READS: usize = 3;

/// What says that the bytes of a block are the right ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Proof {
    Data(u32),
    Node(u32),
    /// Nothing does: preallocated and never written, or its checksum is lost.
    None,
}

impl Proof {
    fn holds(self, b: &Block) -> bool {
        match self {
            Proof::Data(crc) => crc32c(b) == crc,
            Proof::Node(crc) => is_the_copy(
                b,
                &TreePtr {
                    crc,
                    ..TreePtr::NONE
                },
            ),
            Proof::None => false,
        }
    }
}

/// What is to get a copy of everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Goal {
    /// A member that is being rebuilt.
    Member(usize),
    /// The new place of the stripe of this chunk that is being moved.
    Move(u64),
    /// Nobody: only what is bad is written again.
    Nobody,
}

/// A place of a block, or of a position of a RAID-Z row.
#[derive(Clone, Copy)]
struct Place {
    member: usize,
    at: u64,
    /// What is there counts, also without a proof.
    counts: bool,
    goal: bool,
}

/// What was found and done.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Mended {
    /// Blocks in use that were looked at, and their copies.
    pub blocks: u64,
    pub copies: u64,
    /// Blocks that the goal got.
    pub copied: u64,
    /// Copies that should be right and are not; so many of them were written again.
    pub bad: u64,
    pub healed: u64,
    /// Blocks without a proof whose copies differ, or cannot be read.
    pub unsure: u64,
}

/// A row of RAID-Z while it is computed.
struct Row {
    blocks: Vec<u64>,
    proofs: Vec<Proof>,
    /// Data columns whose right content is known.
    cols: Vec<Option<Block>>,
    /// All positions as the devices have them, parity first, and whether that counts
    /// without a proof.
    stored: Vec<(Option<Block>, bool)>,
}

impl<M: BlockDevice> Volume<Pool<M>> {
    /// The end of the last whole row of RAID-Z before `to`, or of the first one.
    pub(super) fn whole_rows(&self, from: u64, to: u64, end: u64) -> u64 {
        match self.store.dev.rz_geometry(from) {
            Some((start, _, d)) => (start + (to - start).next_multiple_of(d)).min(end),
            None => to,
        }
    }

    /// The checksums of the blocks in `[from, to)`.
    fn crcs_in(&mut self, from: u64, to: u64) -> Result<BTreeMap<u64, u32>> {
        let mut out = BTreeMap::new();
        if !self.store.has_csum_tree()? {
            return Ok(out);
        }
        let first = Key::new(Checksums::start(from), T_CSUM, 0);
        self.store
            .range_visit(CSUM_TREE, first, Key::MAX, usize::MAX, |k, v| {
                if k.objectid >= to {
                    return Ok(false);
                }
                if k.ty == T_CSUM {
                    let item = Checksums::parse(*k, v).map_err(|_| NxfsError::Corrupted)?;
                    let crcs = item.iter().map(|(b, c)| (b, u32::from_le_bytes(c)));
                    out.extend(crcs.filter(|(b, _)| (from..to).contains(b)));
                }
                Ok(true)
            })?;
        Ok(out)
    }

    /// The nodes of subvolumes in `[from, to)`, by their extent items.
    fn nodes_in(&mut self, from: u64, to: u64) -> Result<BTreeMap<u64, u32>> {
        let mut out = BTreeMap::new();
        let mut k = Key::new(from, 0, 0);
        let hi = Key::new(to, 0, 0);
        while let Some((key, v)) = self.store.first_in(EXTENT_TREE, &k, &hi)? {
            if key.ty == T_EXTENT {
                let e = ExtentItem::decode(&key, &v)?;
                if e.flags & EXT_META != 0 && matches!(e.backref, Owner::Meta { .. }) {
                    out.insert(key.objectid, e.crc);
                }
            }
            match next_key(key) {
                Some(n) => k = n,
                None => break,
            }
        }
        Ok(out)
    }

    /// Everything in use in `[from, to)`, a part of one chunk without half rows, is
    /// made right, and copied to `goal`. `own`: nodes of the volume's own trees.
    pub(super) fn mend_range(
        &mut self,
        goal: Goal,
        (from, to): (u64, u64),
        own: &BTreeMap<u64, u32>,
        done: &mut Mended,
    ) -> Result<()> {
        let nodes = self.nodes_in(from, to)?;
        let crcs = self.crcs_in(from, to)?;
        let bitmaps: BTreeMap<u64, u32> = self.store.valid_bitmaps(from, to)?.into_iter().collect();
        let mut used = self.store.unexplained(from, to, RangeSet::default())?;
        used.extend(bitmaps.keys().map(|&b| (b, 1)));
        used.sort_unstable();
        let mut row_done = None;
        for b in used.into_iter().flat_map(|(s, l)| s..s + l) {
            if let Some(z) = self.store.dev.rz_pos(b) {
                if row_done.replace(z.row) != Some(z.row) {
                    self.mend_row(goal, &z, &crcs, done)?;
                }
                continue;
            }
            let node = nodes.get(&b).or_else(|| own.get(&b));
            let proof = match (node, bitmaps.get(&b).or_else(|| crcs.get(&b))) {
                (Some(&crc), _) => Proof::Node(crc),
                (_, Some(&crc)) => Proof::Data(crc),
                _ => Proof::None,
            };
            self.mend_block(goal, b, proof, done)?;
        }
        Ok(())
    }

    /// The nodes of the volume's own trees, which nothing but their parents proves.
    /// `Corrupted`: one that cannot be read hides those below it. A copy of them would
    /// be taken without a proof, also over the only good one (POOLS 10).
    pub(super) fn own_nodes(&mut self) -> Result<BTreeMap<u64, u32>> {
        let all = self.store.volume_nodes()?;
        if !all.complete {
            return Err(NxfsError::Corrupted);
        }
        Ok(all.nodes.iter().map(|n| (n.block, n.crc)).collect())
    }

    /// Make the bytes at a place right. `false`: it did not work. One that is bad
    /// already is not worse for that, so its member stays.
    fn write_again(&mut self, p: &Place, data: &Block) -> Result<bool> {
        if self.store.is_read_only() {
            return Ok(false);
        }
        let wrote = self.store.dev.write_again(p.member, p.at, data);
        Ok(but_no_mem_dev(wrote)?.is_some())
    }

    /// A scrub looks at the copy `d` of `p`. A flush of its member can have failed before,
    /// and the member has stayed (it cannot be spared, or memory was missing): then a
    /// cache can still show what is not on the disk, so it is written again as it is.
    fn write_back(&mut self, goal: Goal, p: &Place, d: Option<&Block>) -> Result<()> {
        if let Some(d) = d
            && goal == Goal::Nobody
            && p.counts
            && self.store.dev.is_doubtful(p.member)
        {
            self.write_again(p, d)?;
        }
        Ok(())
    }

    /// A goal gets every block, also those that a read shows there already: after a flush
    /// that failed they can be in a cache only, which can be older than this mount.
    fn write_goal(&mut self, p: &Place, data: &Block) -> Result<()> {
        let pool = &mut self.store.dev;
        pool.write_member(p.member, p.at, data)
            .map_err(device_error)
    }

    fn flush_place(&mut self, p: &Place) -> Result<()> {
        self.store.dev.flush_member(p.member).map_err(device_error)
    }

    fn read_place(&self, p: &Place) -> Result<Option<Block>> {
        let mut buf = [0; BLOCK];
        let read = self.store.dev.read_member(p.member, p.at, &mut buf);
        Ok(but_no_mem_dev(read)?.map(|()| buf))
    }

    /// What the device has at `p` whose seat the member got, if that is here.
    fn read_replaced(&self, p: &Place) -> Result<Option<Block>> {
        let mut buf = [0; BLOCK];
        for _ in 0..READS {
            let Some(read) = self.store.dev.read_replaced(p.member, p.at, &mut buf) else {
                break;
            };
            if but_no_mem_dev(read)?.is_some() {
                return Ok(Some(buf));
            }
        }
        Ok(None)
    }

    /// The places at which `b` is, or the positions of its row, in their order, and
    /// then the new places of those that are being moved (with their positions).
    /// `end`: behind the last block that a place there stands for.
    fn places(&self, goal: Goal, b: u64, end: u64) -> (Vec<Place>, Vec<(usize, Place)>) {
        let pool = &self.store.dev;
        let old = pool.holders(b);
        let mut places = Vec::with_capacity(old.len());
        let mut moved = Vec::new();
        for (k, &(member, at)) in old.iter().enumerate() {
            places.push(Place {
                member,
                at,
                counts: pool.counts(member, end),
                goal: goal == Goal::Member(member),
            });
            if let Some((member, at, chunk, cursor)) = pool.moved_place(member, at) {
                let place = Place {
                    member,
                    at,
                    counts: cursor >= end && pool.counts(member, end),
                    goal: goal == Goal::Move(chunk),
                };
                moved.push((k, place));
            }
        }
        (places, moved)
    }

    /// A mirrored block.
    pub(super) fn mend_block(
        &mut self,
        goal: Goal,
        b: u64,
        proof: Proof,
        done: &mut Mended,
    ) -> Result<()> {
        let (mut places, moved) = self.places(goal, b, b + 1);
        places.extend(moved.into_iter().map(|(_, p)| p));
        done.blocks += 1;
        let mut found = Vec::with_capacity(places.len());
        for p in &places {
            // (Whoever counts, or may have the only good copy.)
            found.push(self.read_place(p)?);
        }
        let fits = |p: &Place, d: &Block| match proof {
            Proof::None => p.counts,
            proof => proof.holds(d),
        };
        let any = |found: &[Option<Block>]| {
            let mut all = places.iter().zip(found);
            all.find_map(|(p, d)| d.filter(|d| fits(p, d)))
        };
        let mut good = any(&found);
        for _ in 1..READS {
            if good.is_some() || found.iter().all(Option::is_some) {
                break;
            }
            for (p, d) in places.iter().zip(&mut found).filter(|(_, d)| d.is_none()) {
                *d = self.read_place(p)?;
            }
            good = any(&found);
        }
        if good.is_none() && proof != Proof::None {
            // (Only now: a device that is being replaced may be a slow one.)
            for p in places.iter().filter(|p| !p.counts) {
                good = self.read_replaced(p)?.filter(|d| proof.holds(d));
                if good.is_some() {
                    break;
                }
            }
        }
        self.store.enough_memory()?;
        let all = || places.iter().zip(&found);
        done.copies += places.iter().filter(|p| p.counts || p.goal).count() as u64;
        // Without a proof the copies must at least be the same. No copy can be shown to be
        // the right one, so they stay as they are.
        let same = proof != Proof::None
            || good.is_some() && all().all(|(p, d)| !p.counts || d.is_none() || *d == good);
        done.unsure += u64::from(!same);
        if good.is_some() {
            self.store.dev.lost.remove(b, 1);
        } else if proof != Proof::None {
            self.store.dev.lost.insert(b, 1);
        }
        for (p, d) in places.iter().zip(&found) {
            let right = d.is_some_and(|d| fits(p, &d));
            if p.goal {
                // Without a good copy it gets what is elsewhere: its proof fails there,
                // too.
                let any = || all().find_map(|(p, d)| d.filter(|_| p.counts));
                let data = good.or_else(any).unwrap_or([0; BLOCK]);
                self.write_goal(p, &data)?;
                done.copied += 1;
            } else if p.counts && !right && same {
                done.bad += 1;
                if let Some(data) = good {
                    done.healed += u64::from(self.write_again(p, &data)?);
                }
            } else {
                self.write_back(goal, p, d.as_ref())?;
            }
        }
        Ok(())
    }

    /// What is right in the row of `z`, as far as the devices know it.
    fn read_row(&mut self, z: &RzPos, places: &[Place], crcs: &BTreeMap<u64, u32>) -> Result<Row> {
        let blocks = self.store.dev.rz_row_blocks(z);
        let proof = |b| crcs.get(b).map_or(Proof::None, |&crc| Proof::Data(crc));
        let mut row = Row {
            proofs: blocks.iter().map(proof).collect(),
            cols: Vec::new(),
            stored: Vec::new(),
            blocks,
        };
        for p in places {
            row.stored.push((self.read_place(p)?, p.counts));
        }
        row.solve(z);
        for _ in 1..READS {
            let whole = row.stored.iter().all(|s| s.0.is_some());
            if whole || row.cols.iter().all(Option::is_some) {
                break;
            }
            for (p, s) in places.iter().zip(&mut row.stored) {
                if s.0.is_none() {
                    s.0 = self.read_place(p)?;
                }
            }
            row.solve(z);
        }
        if row.lacks_proven() {
            let mut with = row.stored.clone();
            let mut any = false;
            for (p, s) in places.iter().zip(&mut with).filter(|(p, _)| !p.counts) {
                if let Some(d) = self.read_replaced(p)? {
                    s.0 = Some(d);
                    any = true;
                }
            }
            if any {
                core::mem::swap(&mut row.stored, &mut with);
                let had = core::mem::take(&mut row.cols);
                row.solve(z);
                row.stored = with;
                for (c, had) in row.cols.iter_mut().zip(had) {
                    *c = had.or(*c);
                }
            }
        }
        if row.lacks_proven() {
            row.solve_with_zeros(z);
        }
        self.store.enough_memory()?;
        Ok(row)
    }

    /// A row of RAID-Z: columns first, then the parity.
    fn mend_row(
        &mut self,
        goal: Goal,
        z: &RzPos,
        crcs: &BTreeMap<u64, u32>,
        done: &mut Mended,
    ) -> Result<()> {
        let end = z.chunk + z.row * z.d as u64 + z.cols_in_row as u64;
        let first = z.chunk + z.row * z.d as u64;
        let (places, moved) = self.places(goal, first, end);
        let wanted = places.iter().any(|p| p.goal) || moved.iter().any(|(_, p)| p.goal);
        if goal != Goal::Nobody && !wanted {
            return Ok(());
        }
        let mut row = self.read_row(z, &places, crcs)?;
        for (p, s) in places.iter().zip(&row.stored) {
            self.write_back(goal, p, s.0.as_ref())?;
        }
        // Goals that have their bytes, also on the disk.
        let mut written = alloc::vec![false; places.len()];
        let n = row.cols.len();
        done.blocks += n as u64;
        done.copies += places.iter().filter(|p| p.counts || p.goal).count() as u64;
        // First what is proven goes back to where it is bad, before anything changes
        // from which it was computed.
        for (c, p) in places[z.p..].iter().enumerate() {
            let old = row.stored[z.p + c].0;
            let Some(d) = row.cols[c].filter(|_| row.proofs[c] != Proof::None) else {
                continue;
            };
            if old == Some(d) && !p.goal {
                continue;
            }
            if p.goal {
                self.write_goal(p, &d)?;
                written[z.p + c] = true;
                done.copied += 1;
            } else if p.counts {
                done.bad += 1;
                if !self.write_again(p, &d)? {
                    continue;
                }
                done.healed += 1;
            } else {
                continue;
            }
            row.stored[z.p + c].0 = Some(d);
            self.flush_place(p)?;
        }
        let proven = row.proofs.iter().any(|p| *p != Proof::None);
        // Whether everything that the parity is to fit is known.
        let all_read = (row.stored.iter().zip(&places)).all(|(s, p)| s.0.is_some() && p.counts);
        let mut known = true;
        // What nobody knows: with a proof it is lost, and stays as it is; without one
        // nothing is lost by zeros, but then the parity has to fit them.
        let mut new_parity = false;
        // (A member that is away can still have what gives a lost one back, together with
        // the parity that is there now.)
        let can_come_back = row.lacks_proven();
        for c in 0..n {
            let (b, p) = (row.blocks[c], &places[z.p + c]);
            if row.cols[c].is_some() {
                self.store.dev.lost.remove(b, 1);
                continue;
            }
            let stored = row.stored[z.p + c].0;
            if row.proofs[c] != Proof::None {
                self.store.dev.lost.insert(b, 1);
                done.bad += u64::from(p.counts);
                known &= all_read;
                row.cols[c] = Some(stored.unwrap_or([0; BLOCK]));
                if !p.goal {
                    continue;
                }
            } else if goal == Goal::Nobody {
                done.unsure += u64::from(proven);
                known = false;
                row.cols[c] = Some([0; BLOCK]);
                continue;
            } else {
                new_parity = !can_come_back;
                known &= !can_come_back;
                row.cols[c] = Some([0; BLOCK]);
                // (It can be read again later, and gives the lost one back then.)
                if can_come_back && !p.goal {
                    continue;
                }
            }
            self.write_goal(p, &row.cols[c].unwrap_or([0; BLOCK]))?;
            self.flush_place(p)?;
            done.copied += u64::from(p.goal);
        }
        let cols: Vec<Block> = row.cols.iter().flatten().copied().collect();
        let at = |k: usize| match k.checked_sub(z.p) {
            Some(c) => cols[c],
            None => Pool::<M>::rz_parity(&cols, k),
        };
        for (k, p) in places.iter().enumerate() {
            let (d, old) = (at(k), row.stored[k].0);
            if old == Some(d) && (written[k] || !p.goal) {
                continue;
            }
            if p.goal || (k < z.p && new_parity) {
                self.write_goal(p, &d)?;
                if new_parity {
                    self.flush_place(p)?;
                }
                done.copied += u64::from(p.goal);
            } else if p.counts && proven && known && (k < z.p || old.is_none()) {
                // (A row without any checksum was never written, and its parity does not
                // fit. A column that cannot be read would be missing in the calculation of
                // the others, also if nobody needs it.)
                done.bad += 1;
                done.healed += u64::from(self.write_again(p, &d)?);
            }
        }
        for (k, p) in &moved {
            let d = at(*k);
            if p.goal {
                self.write_goal(p, &d)?;
                done.copied += 1;
                continue;
            }
            let there = self.read_place(p)?;
            if there == Some(d) || !proven {
                self.write_back(goal, p, there.as_ref())?;
            } else if p.counts && known {
                done.bad += 1;
                done.healed += u64::from(self.write_again(p, &d)?);
            }
        }
        Ok(())
    }
}

impl Row {
    /// Whether a column is not known although it could be recognised.
    fn lacks_proven(&self) -> bool {
        let mut all = self.cols.iter().zip(&self.proofs);
        all.any(|(c, p)| c.is_none() && *p != Proof::None)
    }

    /// A column that no file has was written as zeros, if it was written with the others.
    /// So one that is lost costs nothing, if a proof says so for the column that it helps
    /// to find.
    fn solve_with_zeros(&mut self, z: &RzPos) {
        let mut with = self.stored.clone();
        let mut free = with[z.p..].iter_mut().zip(&self.proofs);
        free.by_ref()
            .filter(|(_, proof)| **proof == Proof::None)
            .for_each(|(s, _)| s.0 = Some([0; BLOCK]));
        core::mem::swap(&mut self.stored, &mut with);
        let had = core::mem::take(&mut self.cols);
        self.solve(z);
        self.stored = with;
        for ((c, had), proof) in self.cols.iter_mut().zip(had).zip(&self.proofs) {
            // (The zeros themselves are proven by nothing.)
            *c = had.or(c.filter(|_| *proof != Proof::None));
        }
    }

    /// Find all columns that can be known (POOLS 8, "What goes into the calculation").
    fn solve(&mut self, z: &RzPos) {
        let n = self.proofs.len();
        self.cols = (0..n)
            .map(|c| {
                let (d, counts) = self.stored[z.p + c];
                d.filter(|d| match self.proofs[c] {
                    Proof::None => counts,
                    proof => proof.holds(d),
                })
            })
            .collect();
        // Columns with a proof, from any combination: up to `p` of them, and of
        // those that nothing proves, are taken as unknown, and all others as they are
        // stored.
        let missing = |row: &Self, c: usize| row.cols[c].is_none();
        let open: Vec<usize> = (0..n)
            .filter(|&c| missing(self, c) || self.proofs[c] == Proof::None)
            .collect();
        let mut sets: Vec<Vec<usize>> = open.iter().map(|&c| alloc::vec![c]).collect();
        if z.p == 2 {
            for (i, &a) in open.iter().enumerate() {
                sets.extend(open[i + 1..].iter().map(|&b| alloc::vec![a, b]));
            }
        }
        for unknown in &sets {
            let proven = |c: &usize| missing(self, *c) && self.proofs[*c] != Proof::None;
            if !unknown.iter().any(proven) {
                continue;
            }
            let have: Vec<Option<Block>> = (0..n)
                .map(|c| {
                    let as_stored = self.cols[c].or(self.stored[z.p + c].0);
                    as_stored.filter(|_| !unknown.contains(&c))
                })
                .collect();
            for parity in [[true, false], [false, true], [true, true]] {
                let use_of = |k: usize| self.stored.get(k).and_then(|s| s.0).filter(|_| parity[k]);
                let q = if z.p == 2 { use_of(1) } else { None };
                let Some(found) = solve(&have, unknown, use_of(0), q) else {
                    continue;
                };
                for (&c, d) in unknown.iter().zip(found) {
                    if self.cols[c].is_none() && self.proofs[c].holds(&d) {
                        self.cols[c] = Some(d);
                    }
                }
            }
        }
        // What is left has no proof: only from what counts.
        let left: Vec<usize> = (0..n).filter(|&c| missing(self, c)).collect();
        if left.is_empty() || left.iter().any(|&c| self.proofs[c] != Proof::None) {
            return;
        }
        let parity = |k: usize| self.stored.get(k).filter(|s| s.1).and_then(|s| s.0);
        let q = if z.p == 2 { parity(1) } else { None };
        let found = match left.len() {
            1 => solve(&self.cols, &left, parity(0), None)
                .or_else(|| solve(&self.cols, &left, None, q)),
            _ => solve(&self.cols, &left, parity(0), q),
        };
        for (&c, d) in left.iter().zip(found.into_iter().flatten()) {
            self.cols[c] = Some(d);
        }
    }
}

/// The columns `unknown`, one or two of them, from the others and as many parities.
fn solve(
    cols: &[Option<Block>],
    unknown: &[usize],
    p: Option<Block>,
    q: Option<Block>,
) -> Option<Vec<Block>> {
    use crate::gf256::{gf_div, gf_mul, gf_pow2};
    let mut sums = [[0u8; BLOCK]; 2];
    for (c, d) in cols
        .iter()
        .enumerate()
        .filter(|(c, _)| !unknown.contains(c))
    {
        let (d, f) = (d.as_ref()?, gf_pow2(c as u8));
        for i in 0..BLOCK {
            sums[0][i] ^= d[i];
            sums[1][i] ^= gf_mul(d[i], f);
        }
    }
    // What the unknown ones add up to.
    for (sum, parity) in sums.iter_mut().zip([&p, &q]) {
        if let Some(parity) = parity {
            sum.iter_mut().zip(parity).for_each(|(s, b)| *s ^= b);
        }
    }
    let [sp, sq] = sums;
    match (unknown, p, q) {
        (_, Some(_), None) if unknown.len() == 1 => Some(alloc::vec![sp]),
        (&[x], None, Some(_)) => {
            let f = gf_pow2(x as u8);
            Some(alloc::vec![sq.map(|b| gf_div(b, f))])
        }
        (&[x, y], Some(_), Some(_)) => {
            let (fx, fy) = (gf_pow2(x as u8), gf_pow2(y as u8));
            let (mut dx, mut dy) = ([0; BLOCK], [0; BLOCK]);
            for i in 0..BLOCK {
                dx[i] = gf_div(sq[i] ^ gf_mul(fy, sp[i]), fx ^ fy);
                dy[i] = sp[i] ^ dx[i];
            }
            Some(alloc::vec![dx, dy])
        }
        _ => None,
    }
}
