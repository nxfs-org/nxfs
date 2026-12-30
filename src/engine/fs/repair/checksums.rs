// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::window::Window;

/// The mapped blocks, and the free ones.
struct Mappings {
    written: RangeSet,
    /// Preallocated in every mapping.
    unwritten: RangeSet,
    free: RangeSet,
}

/// What does not belong into the checksum tree or a tag tree.
#[derive(Default)]
struct Strays {
    blocks: RangeSet,
    /// Items that cannot be decoded: they hold nothing (FORMAT 7.4).
    items: Vec<Key>,
}

/// Where they are.
struct Place {
    tree: u64,
    /// Blocks whose values one step takes away: they are in two items at most.
    piece: u64,
    /// For the log: of what, and what they are.
    of: String,
    what: &'static str,
}

/// Whether a value of `N` bytes is wrong for a block.
type IsWrong<V, const N: usize> = dyn Fn(&V, u64, [u8; N]) -> Result<bool>;

impl<D: BlockDevice> Volume<D> {
    /// Remove the checksums and tags of blocks without data, and items that cannot be
    /// decoded (REPAIR 3, step 8). `runs` are the blocks that need one.
    #[inline(never)]
    pub(super) fn tidy_checksums(
        &mut self,
        off: &OffLimits,
        runs: &[CsumRun],
        log: &mut RepairLog,
    ) -> Result<()> {
        let sums = self.store.has_csum_tree()?;
        let mut tagged = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            if flags & SUBVOL_F_ENCRYPTED != 0
                && !off.contains(id)
                && !off.deleting.contains(&id)
                && self.store.tag_tree_root(id)?.is_some()
            {
                tagged.push(id);
            }
        }
        if !sums && tagged.is_empty() {
            return Ok(());
        }
        let mut free = RangeSet::default();
        for (s, l) in self.store.free_runs()? {
            free.insert(s, l);
        }
        let maps = self.gather_users(off)?.maps;
        let mut of = Mappings {
            written: RangeSet::default(),
            unwritten: RangeSet::default(),
            free,
        };
        if sums {
            of.note(runs.iter(), maps.iter());
            let wrong = |v: &Self, b, crc| v.store.no_copy_matches(b, u32::from_le_bytes(crc));
            let s = self.strays::<32, 4>(CSUM_TREE, T_CSUM, None, &of, off, &wrong)?;
            let at = Place {
                tree: CSUM_TREE,
                piece: 256,
                of: String::new(),
                what: "checksum",
            };
            self.remove_strays_from(&at, &s, log, |v, b, n| v.csum_clear(b, n))?;
        }
        for id in tagged {
            of.note(
                runs.iter().filter(|r| r.subvol == id),
                maps.iter().filter(|m| m.subvol == id),
            );
            let tree = tag_tree_id(id);
            // (Nothing but the tag says whether a tag is right.)
            let s =
                self.strays::<8, 16>(tree, T_CRYPT_TAG, Some(id), &of, off, &|_, _, _| Ok(false))?;
            let at = Place {
                tree,
                piece: 64,
                of: format!("subvolume {id}: "),
                what: "tag",
            };
            self.remove_strays_from(&at, &s, log, |v, b, n| v.tag_remove_range(id, b, n))?;
        }
        Ok(())
    }

    fn remove_strays_from(
        &mut self,
        at: &Place,
        s: &Strays,
        log: &mut RepairLog,
        clear: impl Fn(&mut Store<D>, u64, u64) -> Result<()>,
    ) -> Result<()> {
        if s.items.is_empty() && s.blocks.is_empty() {
            return Ok(());
        }
        let Place { of, what, .. } = at;
        let cost = Cost {
            csums: 2,
            tags: 2,
            ..Cost::NONE
        };
        let items = self.in_steps(Class::Freeing, &cost, &s.items, |v, k| {
            v.store.delete(at.tree, k).map(|_| ())
        })?;
        let n = s.items.len() - items.len();
        if n > 0 {
            log.actions.push(format!(
                "{of}removed {n} {what} items that cannot be decoded"
            ));
        }
        let mut pieces = Vec::new();
        for (start, len) in s.blocks.iter() {
            for from in (start..start + len).step_by(at.piece as usize) {
                try_push(&mut pieces, (from, at.piece.min(start + len - from)))?;
            }
        }
        let left = self.in_steps(Class::Freeing, &cost, &pieces, |v, &(start, len)| {
            clear(&mut v.store, start, len)
        })?;
        let n = s.blocks.blocks() - left.iter().map(|&i| pieces[i].1).sum::<u64>();
        if n > 0 {
            log.actions.push(format!(
                "{of}removed the {what}s of {n} blocks without data"
            ));
        }
        match items.is_empty() && left.is_empty() {
            true => Ok(()),
            false => Err(NxfsError::NoSpace),
        }
    }

    /// What does not belong into `tree`, which has the checksums (`owner`: `None`) or
    /// the tags of the encrypted subvolume `owner`. `wrong`: nothing that can be read
    /// from this block has this value.
    #[inline(never)]
    fn strays<const M: usize, const N: usize>(
        &mut self,
        tree: u64,
        ty: u8,
        owner: Option<u64>,
        of: &Mappings,
        off: &OffLimits,
        wrong: &IsWrong<Self, N>,
    ) -> Result<Strays> {
        let complete = off.view_complete();
        let mut out = Strays::default();
        // Not mapped, and not free.
        let mut kept: Vec<(u64, [u8; N])> = Vec::new();
        self.store
            .range_visit(tree, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                let item = match Window::<M, N>::parse(*k, v) {
                    Ok(item) if k.ty == ty => item,
                    _ => {
                        if complete {
                            try_push(&mut out.items, *k)?;
                        }
                        return Ok(true);
                    }
                };
                for (b, value) in item.iter() {
                    let is_in = |set: &RangeSet| set.contains_any(b, b.saturating_add(1));
                    if is_in(&of.written) {
                        continue;
                    }
                    if is_in(&of.free) || (complete && is_in(&of.unwritten)) {
                        out.blocks.insert(b, 1);
                    } else if complete {
                        try_push(&mut kept, (b, value))?;
                    }
                }
                Ok(true)
            })?;
        // The data extent looked up last: neighbours share it.
        let mut extent = (0, 0);
        for (b, value) in kept {
            if !(extent.0..extent.1).contains(&b) {
                extent = self.data_extent_of(b, owner)?;
            }
            // In a data extent, but no file maps it: it goes with the extent. (A wrong
            // checksum there only stops scrub and rebuild.)
            if !(extent.0..extent.1).contains(&b) || wrong(self, b, value)? {
                out.blocks.insert(b, 1);
            }
        }
        Ok(out)
    }

    /// The data extent that holds `b`, of the encrypted subvolume `owner` if that is
    /// given: (start, end). One that ends before `b` if there is none.
    fn data_extent_of(&mut self, b: u64, owner: Option<u64>) -> Result<(u64, u64)> {
        let (k, v) = match self.store.extent_containing(b) {
            Ok(x) => x,
            Err(NxfsError::Corrupted) => return Ok((0, 0)),
            Err(e) => return Err(e),
        };
        let fits = match but_no_mem(ExtentItem::decode(&k, &v))? {
            Some(item) => {
                let of = item.backref.data_subvol();
                of.is_some() && (owner.is_none() || of == owner)
            }
            // (It may be one.)
            None => true,
        };
        Ok(match fits {
            true => (k.objectid, k.objectid.saturating_add(k.offset)),
            false => (0, 0),
        })
    }

    /// Checksummed data runs of any subvolume: regular extents, compressed
    /// or not, and the blocks of extent-backed xattr values (one entry per run, never one per block, so memory follows the extents).
    pub(super) fn mapped_regular_blocks(&mut self, off: &OffLimits) -> Result<Vec<CsumRun>> {
        let mut runs: Vec<CsumRun> = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            if off.contains(id) {
                continue;
            }
            let encrypted = flags & SUBVOL_F_ENCRYPTED != 0;
            for (k, v) in self.store.items_left(id)? {
                // Only runs inside the data region: a damaged length must
                // not drive an unbounded loop (fsck reports it).
                if k.ty == T_EXTENT_DATA
                    && let Some(e) = but_no_mem(FileExtent::decode(&v))?
                    && e.kind == EXT_REGULAR
                    && e.disk_len > 0
                    && self.store.run_end(e.disk_start, e.disk_len).is_ok()
                {
                    runs.push(CsumRun {
                        start: e.disk_start,
                        len: e.disk_len,
                        enc: encrypted.then_some((id, e.generation)),
                        subvol: id,
                        ino: k.objectid,
                    });
                }
                if k.ty == T_XATTR
                    && let Some((_, entries)) = but_no_mem(decode_xattrs(&v))?
                {
                    for e in entries {
                        let XValue::Extent {
                            runs: value,
                            generation,
                            ..
                        } = e.value
                        else {
                            continue;
                        };
                        let enc = encrypted.then_some((id, generation));
                        for (start, len) in value {
                            if len > 0 && self.store.run_end(start, len).is_ok() {
                                runs.push(CsumRun {
                                    start,
                                    len,
                                    enc,
                                    subvol: id,
                                    ino: k.objectid,
                                });
                            }
                        }
                    }
                }
            }
        }
        runs.sort_unstable();
        Ok(runs)
    }

    /// Checksums that are missing. Those of the `frozen` subvolumes that get one for
    /// data that could not be read before get a new identity: it may not be what the
    /// other side of a send has.
    #[inline(never)]
    pub(super) fn repair_checksums(
        &mut self,
        opts: RepairOptions,
        runs: &[CsumRun],
        frozen: &BTreeSet<u64>,
        log: &mut RepairLog,
    ) -> Result<()> {
        // The block and its checksum: its tag proves it, or nobody does.
        let mut proved: Vec<(u64, u32)> = Vec::new();
        let mut trusted: Vec<(u64, u32)> = Vec::new();
        // Each block once (snapshots map the same runs): a bitmap.
        let mut seen = super::super::super::store::BlockBits::default();
        let blocks = runs
            .iter()
            .flat_map(|r| (r.start..r.start + r.len).map(|b| (b, r.enc)));
        for (b, enc) in blocks {
            if !seen.insert(b) {
                continue;
            }
            // The tag of an encrypted block is also its IV: without it the
            // data is gone, and a checksum would only hide that.
            let tag = match enc.map(|(sv, _)| self.store.tag_get_shared(sv, b)) {
                None => None,
                Some(Ok(Some(tag))) => Some(tag),
                Some(Ok(None) | Err(NxfsError::Corrupted)) => {
                    log.refused.push(format!(
                        "block {b}: encrypted block without a usable tag (its data cannot be recovered)"
                    ));
                    continue;
                }
                Some(Err(e)) => return Err(e),
            };
            match self.csum_get(b) {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                // (Not removed, as the view is incomplete.)
                Err(NxfsError::Corrupted) => {
                    log.refused
                        .push(format!("block {b}: covering checksum item malformed"));
                    continue;
                }
                Err(e) => return Err(e),
            }
            if let (Some((sv, write_gen)), Some(tag)) = (enc, tag) {
                match self.store.authenticated_crc(sv, b, write_gen, &tag) {
                    Ok(crc) => try_push(&mut proved, (b, crc))?,
                    Err(NxfsError::Corrupted) => log.refused.push(format!(
                        "block {b}: missing checksum, and the data does not match its tag"
                    )),
                    Err(NxfsError::Io) => log.refused.push(format!(
                        "block {b}: missing checksum, and a copy that may be good cannot be read, or is on a pool member that is missing or outdated"
                    )),
                    Err(e) => return Err(e),
                }
            } else if opts.trust_data {
                match self.undisputed_crc(b)? {
                    Ok(crc) => try_push(&mut trusted, (b, crc))?,
                    Err(why) => log
                        .refused
                        .push(format!("block {b}: missing checksum, and {why}")),
                }
            } else {
                log.refused.push(format!(
                    "block {b}: missing checksum (--trust-data computes it from what is there)"
                ));
            }
        }
        let why = "checksum recomputed: its tag proves the data";
        let mut left = self.add_checksums(&proved, why, log)?;
        // The identity goes with the first checksum: from there on the data can be sent.
        // Without room for that one nothing changes.
        trusted.sort_unstable();
        let hit = |r: &CsumRun| {
            let at = trusted.partition_point(|t| t.0 < r.start);
            trusted
                .get(at)
                .is_some_and(|t| t.0 < r.start.saturating_add(r.len))
        };
        let renew: BTreeSet<u64> = runs
            .iter()
            .filter(|r| frozen.contains(&r.subvol) && hit(r))
            .map(|r| r.subvol)
            .collect();
        let ready = match trusted.first() {
            Some(&(b, crc)) if !renew.is_empty() => {
                let r = self.txn_now(Class::Giving, |v| {
                    let mut renewed = Vec::new();
                    for &id in &renew {
                        if v.renew_identity(id)? {
                            try_push(&mut renewed, id)?;
                        }
                    }
                    v.csum_insert(b, &[crc])?;
                    Ok(renewed)
                });
                match r {
                    Ok(renewed) => {
                        for id in renewed {
                            self.say_renewed(id, log);
                        }
                        true
                    }
                    Err(NxfsError::NoSpace) if !self.store.needs_remount() => false,
                    Err(e) => return Err(e),
                }
            }
            _ => true,
        };
        let why = "checksum computed from the data, as --trust-data says: nobody knows whether the data is right";
        left += match ready {
            // (The first one is there already, or is put there.)
            true => {
                let left = self.add_checksums(&trusted, why, log)?;
                if left < trusted.len() {
                    let files: BTreeSet<(u64, u64)> = runs
                        .iter()
                        .filter(|r| hit(r))
                        .map(|r| (r.subvol, r.ino))
                        .collect();
                    for (id, ino) in files {
                        let file = self.name_of(id, ino);
                        log.actions.push(format!(
                            "{file}: such blocks are in it. Look whether it is right"
                        ));
                    }
                }
                left
            }
            false => trusted.len(),
        };
        if left > 0 {
            log.refused.push(format!(
                "{left} blocks have no checksum, and there is no room for one: {NO_ROOM}"
            ));
        }
        Ok(())
    }

    /// Returns how many found no room.
    fn add_checksums(
        &mut self,
        new: &[(u64, u32)],
        why: &str,
        log: &mut RepairLog,
    ) -> Result<usize> {
        let cost = Cost {
            csums: 1,
            new_csums: 1,
            ..Cost::NONE
        };
        let left = self.in_steps(Class::Giving, &cost, new, |v, &(b, crc)| {
            v.csum_insert(b, &[crc])
        })?;
        for (i, (b, _)) in new.iter().enumerate() {
            if left.binary_search(&i).is_err() {
                log.actions.push(format!("block {b}: {why}"));
            }
        }
        Ok(left.len())
    }

    /// The checksum of data block `b`, which has none recorded, if all that can
    /// be said about its content is the same: every copy, and on RAID-Z what the
    /// parity gives. Otherwise why not: a wrong choice would have the next scrub
    /// write the bad copy over the good one.
    #[inline(never)]
    fn undisputed_crc(&mut self, b: u64) -> Result<core::result::Result<u32, &'static str>> {
        if self.store.copies_missing(b) {
            return Ok(Err(
                "a copy, or what it could be compared with, is on a pool member that is missing or outdated: bring the member back or replace it first",
            ));
        }
        let mut found: Option<Box<[u8; BLOCK]>> = None;
        let mut buf = try_boxed_zero_block()?;
        // (Outside the data region there are no copies.)
        self.store.run_end(b, 1)?;
        for i in 0..self.store.dev.copies(b).max(1) {
            if but_no_mem_dev(self.store.dev.read_copy(b, i, &mut buf))?.is_none() {
                return Ok(Err(
                    "a copy cannot be read, so nothing tells whether the copies agree",
                ));
            }
            match &found {
                None => found = Some(buf.clone()),
                Some(f) if **f == *buf => {}
                Some(_) => {
                    return Ok(Err(
                        "its copies differ: none can be shown to be the good one. Restore the file",
                    ));
                }
            }
        }
        Ok(found
            .map(|f| crc32c(f.as_ref()))
            .ok_or("no copy can be read"))
    }
}

impl Mappings {
    fn note<'a>(
        &mut self,
        written: impl Iterator<Item = &'a CsumRun>,
        all: impl Iterator<Item = &'a Mapped>,
    ) {
        self.written = RangeSet::default();
        self.unwritten = RangeSet::default();
        for r in written {
            self.written.insert(r.start, r.len);
        }
        for m in all {
            let (mut b, end) = (m.start, m.start.saturating_add(m.len));
            while b < end {
                let (from, to) = self.written.first_overlap(b, end).unwrap_or((end, end));
                self.unwritten.insert(b, from.max(b) - b);
                b = to.max(b);
            }
        }
    }
}
