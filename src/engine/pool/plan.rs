// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Where new chunks go (POOLS 3 and 7).

use super::*;
use crate::format::records_pool::MembersHeadRef;

/// No chunk has fewer logical blocks: a group could not begin to pay for itself.
const MIN_CHUNK: u64 = 1024;

/// What a new chunk is like.
#[derive(Clone, Copy, Debug)]
struct Shape {
    profile: u8,
    flags: u8,
}

/// The parities of a profile, and the fewest and most stripes of a chunk.
fn widths(profile: u8) -> (usize, usize, usize) {
    match (profile_parity(profile), profile_copies(profile)) {
        (Some(p), _) => (p, p + 2, MAX_MEMBERS),
        (None, n) => (0, n.unwrap_or(1), n.unwrap_or(1)),
    }
}

/// Blocks of data in a row of `w` stripes, `p` of them parity. (Copies: one.)
fn data_of_row(w: usize, p: usize) -> u64 {
    if p > 0 { (w - p) as u64 } else { 1 }
}

impl<D: BlockDevice> Pool<D> {
    /// Profiles for data and for metadata.
    pub fn profiles(&self) -> (u8, u8) {
        MembersHeadRef::over(&self.record).map_or((PROFILE_SINGLE, PROFILE_SINGLE), |h| {
            (h.data_profile(), h.metadata_profile())
        })
    }

    /// The chunk for allocation mode `mode` (0 tree nodes, 1 file data, 2 device
    /// tree).
    fn shape(&self, mode: usize) -> Shape {
        let (data, metadata) = self.profiles();
        let (profile, flags) = match mode {
            2 => (metadata, CHUNK_SYSTEM),
            _ if data == metadata => (data, CHUNK_METADATA | CHUNK_DATA),
            1 => (data, CHUNK_DATA),
            _ => (metadata, CHUNK_METADATA),
        };
        Shape { profile, flags }
    }

    /// So many members a new chunk of each kind needs.
    pub(super) fn fewest_members(&self) -> usize {
        let (data, metadata) = self.profiles();
        widths(data).1.max(widths(metadata).1)
    }

    /// Plan a chunk for allocation mode `mode`, without mapping it. Its stripes go to
    /// the members with the most free space, each into the first run that fits. If
    /// no run is long enough for a whole group, it is shorter.
    pub(crate) fn plan_chunk(&self, mode: usize) -> Option<ChunkItem> {
        self.plan(self.shape(mode), self.group)
    }

    /// A system chunk with at most `len` blocks.
    pub(crate) fn plan_system(&self, len: u64) -> Option<ChunkItem> {
        let c = self.plan(self.shape(2), len.min(self.group))?;
        (c.len >= crate::format::records_pool::MIN_SYSTEM_CHUNK).then_some(c)
    }

    /// The chunk that `grow_chunk` would make.
    pub(super) fn plan_new(&self, mode: usize) -> Option<ChunkItem> {
        match mode {
            2 => self.plan_more_system(),
            _ => self.plan_chunk(mode),
        }
    }

    /// Another system chunk, as large as all before together (SPACE 5: there can be
    /// only 8).
    fn plan_more_system(&self) -> Option<ChunkItem> {
        let system = self.chunks.values().filter(|c| c.flags == CHUNK_SYSTEM);
        let (n, len) = system.fold((0, 0), |(n, len), c| (n + 1, len + c.len));
        let least = crate::format::records_pool::MIN_SYSTEM_CHUNK;
        (n < crate::format::records_pool::MAX_SYSTEM_CHUNKS)
            .then(|| self.plan_system(len.max(least)))?
    }

    fn plan(&self, shape: Shape, most: u64) -> Option<ChunkItem> {
        let (p, least, widest) = widths(shape.profile);
        // (not written, free, member, longest run)
        let mut on: Vec<(bool, u64, usize, u64)> = Vec::new();
        for m in 0..self.members.len() {
            let away = !self.can_grow_on(m);
            if away && !self.can_grow_without(m) {
                continue;
            }
            let runs = self.free_runs(m, &[]);
            let free = runs.iter().map(|r| r.1).sum();
            on.push((away, free, m, runs.iter().map(|r| r.1).max().unwrap_or(0)));
        }
        // (Those for the device tree go to the members that have the fewest of them.)
        let system = |m: usize| {
            let on = |c: &&ChunkItem| {
                let seat = self.members[m].seat;
                c.flags == CHUNK_SYSTEM && c.stripes.iter().any(|s| s.0 == seat)
            };
            match shape.flags {
                CHUNK_SYSTEM => self.chunks.values().filter(on).count(),
                _ => 0,
            }
        };
        on.sort_by_cached_key(|&(away, free, m, _)| (away, system(m), core::cmp::Reverse(free), m));
        // The widest one that is as long as a group, or else the longest one.
        let mut best: Option<(u64, Vec<usize>, u64)> = None;
        for w in (least..=widest.min(on.len())).rev() {
            let d = data_of_row(w, p);
            let rows = most / d;
            let mut with_room: Vec<_> = on.iter().filter(|o| o.3 >= rows).collect();
            let rows = if with_room.len() >= w {
                rows
            } else {
                with_room = on.iter().collect();
                with_room.sort_by_key(|o| core::cmp::Reverse(o.3));
                rows.min(with_room[w - 1].3)
            };
            with_room.truncate(w);
            let current = with_room.iter().filter(|o| self.members[o.2].is_online());
            let readable = current.count() as u64 >= d;
            let len = rows * d;
            if readable && len >= MIN_CHUNK && best.as_ref().is_none_or(|b| len > b.0) {
                best = Some((len, with_room.iter().map(|o| o.2).collect(), rows));
            }
            // (A group of whole rows can be some blocks shorter.)
            if best.is_some() && rows == most / d {
                break;
            }
        }
        let (len, members, rows) = best?;
        let mut stripes = Vec::new();
        for m in members {
            let run = self.free_runs(m, &[]).into_iter().find(|r| r.1 >= rows)?;
            stripes.push((self.members[m].seat, run.0));
        }
        stripes.sort_unstable();
        // The lowest free group of the logical space.
        let g = self.group;
        let mut logical = g;
        for c in self.chunks.values() {
            if c.logical >= logical + g {
                break;
            }
            logical = (c.logical + c.len).div_ceil(g) * g;
        }
        (logical + g <= POOL_TOTAL_BLOCKS - TAIL_BLOCKS).then_some(ChunkItem {
            logical,
            len,
            profile: shape.profile,
            flags: shape.flags,
            stripes,
        })
    }

    /// Blocks of file data that new chunks could still add, about: for reports.
    pub(super) fn data_growth(&self) -> u64 {
        let shape = self.shape(1);
        let (p, least, widest) = widths(shape.profile);
        let there = |m: usize| self.can_grow_on(m) || self.can_grow_without(m);
        // (Without so many that are current, nobody could read a new chunk: `plan`.)
        let online = (0..self.members.len()).filter(|&m| there(m) && self.members[m].is_online());
        if (online.count() as u64) < data_of_row(least, p) {
            return 0;
        }
        let mut free: Vec<u64> = (0..self.members.len())
            .filter(|&m| there(m))
            .map(|m| self.free_runs(m, &[]).iter().map(|r| r.1).sum())
            .collect();
        free.sort_unstable_by(|a, b| b.cmp(a));
        let mut sum = 0u64;
        // As wide as the members with room allow, down to the smallest of these.
        loop {
            free.retain(|&f| f > 0);
            let w = free.len().min(widest);
            if w < least {
                return sum;
            }
            if w == free.len() {
                let rows = free[w - 1];
                let len = rows * data_of_row(w, p);
                if len >= MIN_CHUNK {
                    sum += len;
                }
                free.iter_mut().for_each(|f| *f -= rows);
            } else {
                // Copies on some of the members: so many rows that every one of them
                // is on `w`, and no member has more than all of them.
                let mut rows = free.iter().sum::<u64>() / w as u64;
                loop {
                    let fits = free.iter().map(|&f| f.min(rows)).sum::<u64>() / w as u64;
                    if fits >= rows {
                        break;
                    }
                    rows = fits;
                }
                let len = rows * data_of_row(w, p);
                return if len >= MIN_CHUNK { sum + len } else { sum };
            }
        }
    }

    /// Whether member `m` can take new stripes.
    pub(super) fn can_grow_on(&self, m: usize) -> bool {
        let m = &self.members[m];
        m.is_written() && !m.removing && self.avoid != Some(m.seat)
    }

    /// Whether a chunk that is made while the pool writes degraded may have a stripe on
    /// member `m`, which is not written now: its rebuild fills it.
    fn can_grow_without(&self, m: usize) -> bool {
        let m = &self.members[m];
        self.write_degraded && !m.is_written() && !m.removing && self.avoid != Some(m.seat)
    }

    /// Free runs (start, length) in member `m`'s data window, in order. Used are its
    /// stripes, the new places of stripes that are being moved, and what is in
    /// `extra` (member, start, end).
    pub(super) fn free_runs(&self, m: usize, extra: &[(usize, u64, u64)]) -> Vec<(u64, u64)> {
        let seat = self.members[m].seat;
        let mut used: Vec<(u64, u64)> = self
            .chunks
            .values()
            .flat_map(|c| {
                let sl = c.stripe_len();
                c.stripes
                    .iter()
                    .filter(move |s| s.0 == seat)
                    .map(move |s| (s.1, s.1 + sl))
            })
            .collect();
        for mv in self.moves.iter().filter(|mv| mv.to == seat) {
            if let Some(c) = self.chunks.get(&mv.chunk) {
                used.push((mv.to_phys, mv.to_phys + c.stripe_len()));
            }
        }
        used.extend(extra.iter().filter(|e| e.0 == m).map(|e| (e.1, e.2)));
        used.sort_unstable();
        let end = self.members[m].size.saturating_sub(TAIL_BLOCKS);
        let mut cur = FIRST_DATA_BLOCK;
        let mut runs = Vec::new();
        for (a, b) in used.into_iter().chain(core::iter::once((end, end))) {
            let a = a.min(end);
            if a > cur {
                runs.push((cur, a - cur));
            }
            cur = cur.max(b);
        }
        runs
    }
}
