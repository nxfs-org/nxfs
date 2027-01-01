// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::FormatError;
use crate::format::items::check_item;
use crate::format::items::window::{Checksums, Tags};
use crate::format::node::Tree;

/// Checksum items in memory at a time.
#[cfg(not(test))]
const SUMS_AT_ONCE: usize = 4096;
#[cfg(test)]
const SUMS_AT_ONCE: usize = 3;

impl<D: BlockDevice> Volume<D> {
    /// Volume-wide data pass: data extent
    /// refcounts against the mapping items of all subvolumes,
    /// back-references, extent coverage of every mapped block, checksums.
    /// One window of block groups at a time; per-block facts are window
    /// bitmaps; findings are per run, not per block.
    #[inline(never)]
    pub(super) fn check_data(
        &mut self,
        r: &mut Report,
        agg: &mut DataAgg,
        opts: &super::super::fsck::CheckOptions,
        locked_enc: &BTreeSet<u64>,
        unlocked_enc: &BTreeSet<u64>,
    ) -> Result<()> {
        use super::super::store::BlockBits;
        agg.runs.sort_unstable_by_key(|x| x.start);
        agg.map_starts.sort_unstable();
        let max_len = agg.runs.iter().map(|x| x.len).max().unwrap_or(0);
        let data_end = self.store.data_end();
        let vol = self.store.item_volume();
        let in_region = |a: u64, l: u64| {
            a >= FIRST_DATA_BLOCK && l > 0 && a.checked_add(l).is_some_and(|e| e <= data_end)
        };
        let wins = super::super::fsck::windows(&self.store, opts)?;
        let mut pending: Option<DataExt> = None;
        let mut ms = 0usize; // next mapping start to attribute
        let mut mapped_written_enc: BTreeMap<u64, BlockBits> = BTreeMap::new();
        for w in &wins {
            // Data extents starting in this window (in the data region; the
            // structural pass reports the others).
            let mut exts: Vec<DataExt> = Vec::new();
            for (k, v) in self.store.range(EXTENT_TREE, w.lo, w.hi, usize::MAX)? {
                if k.ty != T_EXTENT || !in_region(k.objectid, k.offset) {
                    continue;
                }
                if let Ok(e) = super::super::store::ExtentItem::decode(&k, &v)
                    && e.flags & super::super::store::EXT_DATA != 0
                    && e.flags & super::super::store::EXT_META == 0
                {
                    exts.push(DataExt {
                        start: k.objectid,
                        len: k.offset,
                        flags: e.flags,
                        generation: e.generation,
                        backref: e.backref,
                        refcount: e.refcount,
                        items: 0,
                    });
                }
            }
            // The data extent covering block `b` (greatest start <= b).
            let cover = |exts: &[DataExt], pending: &Option<DataExt>, b: u64| -> Option<DataExt> {
                let i = exts.partition_point(|x| x.start <= b);
                let e = if i > 0 { Some(exts[i - 1]) } else { *pending };
                e.filter(|x| b < x.start.saturating_add(x.len))
            };
            // Mapping starts of this window: one reference each.
            while ms < agg.map_starts.len() && w.holds(agg.map_starts[ms]) {
                let m = agg.map_starts[ms];
                ms += 1;
                let i = exts.partition_point(|x| x.start <= m);
                let e = if i > 0 {
                    exts.get_mut(i - 1)
                } else {
                    pending.as_mut()
                };
                if let Some(e) = e
                    && m < e.start.saturating_add(e.len)
                {
                    e.items += 1;
                }
            }
            // Runs overlapping this window, clipped to it.
            let lo = w.start.saturating_sub(max_len);
            let first = agg.runs.partition_point(|x| x.start < lo);
            let mut unwritten = BlockBits::default();
            let mut written = BlockBits::default();
            let mut verify = BlockBits::default();
            let mut enc_verify: Vec<(u64, u64, u64, u64)> = Vec::new();
            let mut enc_unwritten: Vec<(u64, u64, u64)> = Vec::new();
            let (ws, we) = (
                if w.first { 0 } else { w.start },
                if w.last { u64::MAX } else { w.end },
            );
            let window_runs: Vec<MapRun> = agg.runs[first..]
                .iter()
                .take_while(|x| x.start < we)
                .filter(|x| x.start.saturating_add(x.len) > ws)
                .copied()
                .collect();
            for x in &window_runs {
                let a = x.start.max(ws);
                let z = x.start.saturating_add(x.len).min(we);
                if x.kind != RUN_PREALLOC {
                    written.insert_run(a, z.saturating_sub(a));
                } else {
                    unwritten.insert_run(a, z.saturating_sub(a));
                    if unlocked_enc.contains(&x.subvol) && z > a {
                        enc_unwritten.push((x.subvol, a, z - a));
                    }
                }
            }
            for x in &window_runs {
                let (a, z) = (x.start.max(ws), x.start.saturating_add(x.len).min(we));
                let mut b = a;
                while b < z {
                    let Some(e) = cover(&exts, &pending, b) else {
                        // Not inside a data extent: up to the next extent.
                        let i = exts.partition_point(|y| y.start <= b);
                        let next = exts.get(i).map_or(z, |y| y.start.min(z));
                        let n = next.max(b + 1) - b;
                        r.bad(if x.kind == RUN_COMPRESSED {
                            format!(
                                "blocks ({b}, {n}): compressed data of inode {} but not allocated (use after free)",
                                x.ino
                            )
                        } else {
                            format!(
                                "blocks ({b}, {n}): referenced by inode {} but not allocated (use after free)",
                                x.ino
                            )
                        });
                        b += n;
                        continue;
                    };
                    let seg_end = z.min(e.start + e.len);
                    let n = seg_end - b;
                    // Its reference counts for the extent where it starts only.
                    if b == x.start && x.len > e.start + e.len - b {
                        r.bad(format!(
                            "inode {}: a mapping of {} blocks at {b} reaches past data extent {}",
                            x.ino, x.len, e.start
                        ));
                    }
                    // Mapping and item must fit (FORMAT 7.2). (That of plain data
                    // may name a creator that is gone.)
                    if e.generation > x.generation {
                        r.bad(format!(
                            "data extent {}: generation {} is later than {} of its mapping in inode {}",
                            e.start, e.generation, x.generation, x.ino
                        ));
                    }
                    let lz4 = x.kind == RUN_COMPRESSED;
                    if lz4 != (e.flags & super::super::store::EXT_LZ4 != 0) {
                        r.bad(format!(
                            "data extent {}: its flag for LZ4 is wrong for its mapping in inode {}",
                            e.start, x.ino
                        ));
                    }
                    let key_owner = unlocked_enc.contains(&x.subvol).then_some(x.subvol);
                    // (Metadata is reported by data_verdict.)
                    if e.backref.data_subvol().is_some() && !e.backref.fits(key_owner) {
                        r.bad(format!(
                            "data extent {}: mapped by subvolume {} but its back-reference is {:?}",
                            e.start, x.subvol, e.backref
                        ));
                    }
                    if e.backref.data_subvol().is_some() {
                        if unlocked_enc.contains(&x.subvol) {
                            if x.kind != RUN_PREALLOC {
                                enc_verify.push((x.subvol, b, n, x.generation));
                                mapped_written_enc
                                    .entry(x.subvol)
                                    .or_default()
                                    .insert_run(b, n);
                            } else {
                                verify.insert_run(b, n);
                            }
                        } else {
                            // The data back-reference records the original creator.
                            // Once an extent is cloned, the creator may be gone
                            // and a remaining mapping may have any inode/offset.
                            verify.insert_run(b, n);
                        }
                    }
                    b = seg_end;
                }
            }
            // Checksums of plain mapped blocks (and prealloc blocks), once each.
            for blk in verify.iter_set() {
                let is_unwritten = unwritten.contains(blk);
                match self.csum_get(blk) {
                    Ok(Some(_)) if is_unwritten => r.bad(format!(
                        "block {blk}: checksum on an unwritten (preallocated) block"
                    )),
                    // Any verified copy (pool mirrors); every copy is
                    // checked by scrub, not here.
                    Ok(Some(c)) => match self.store.read_verified(blk, c) {
                        Ok(_) => {}
                        Err(NxfsError::Corrupted) => {
                            r.bad_data(blk, format!("block {blk}: checksum mismatch"))
                        }
                        Err(e) => r.bad_data(blk, format!("block {blk}: unreadable ({e:?})")),
                    },
                    Ok(None) if is_unwritten && written.contains(blk) => r.bad(format!(
                        "block {blk}: preallocated in one mapping, file data in another"
                    )),
                    Ok(None) if is_unwritten => {}
                    Ok(None) => r.bad(format!("block {blk}: no checksum")),
                    Err(_) => r.bad(format!("block {blk}: covering csum item malformed")),
                }
            }
            // Unlocked encrypted blocks: CRC32C + pinned tag + AEAD authentication.
            if !enc_verify.is_empty() || !enc_unwritten.is_empty() {
                self.check_enc_window_blocks(r, &enc_verify, &enc_unwritten);
            }
            // Blocks that no mapping covers, as far as can be seen, are compared if they
            // have a checksum: data of a locked subvolume or of a later version, or a
            // part of an extent that nobody needs any more.
            for e in &exts {
                let locked = e.backref.data_subvol().filter(|id| locked_enc.contains(id));
                // (Each user that it counts is known: no other one has the rest.)
                let later = e.refcount > e.items && r.has_later_user();
                let unseen = |blk: &u64| !written.contains(*blk) && !unwritten.contains(*blk);
                for blk in (e.start..e.start + e.len).filter(unseen) {
                    let wrong = match self.csum_get(blk) {
                        Ok(Some(c)) => self.store.read_verified(blk, c).err(),
                        Ok(None) => None,
                        Err(_) => {
                            r.bad(format!("block {blk}: covering csum item malformed"));
                            None
                        }
                    };
                    let Some(err) = wrong else { continue };
                    if err != NxfsError::Corrupted {
                        r.bad(format!("block {blk}: unreadable ({err:?})"));
                    } else if locked.is_some() {
                        r.bad(format!("block {blk}: ciphertext checksum mismatch"));
                    } else if later {
                        r.bad(format!(
                            "block {blk}: checksum mismatch, in what may belong to a later version"
                        ));
                    } else {
                        r.wrong_but_unused.get_or_insert((blk, 0)).1 += 1;
                    }
                }
            }
            // The files that the damaged blocks belong to.
            if !r.damaged_data.is_empty() {
                for x in &window_runs {
                    let (a, z) = (x.start.max(ws), x.start.saturating_add(x.len).min(we));
                    let n = r.damaged_data.range(a..z.max(a)).count() as u64;
                    let known = r.damaged_files.contains_key(&(x.subvol, x.ino));
                    if n > 0
                        && (known || r.damaged_files.len() < super::super::fsck::MAX_DAMAGED_FILES)
                    {
                        *r.damaged_files.entry((x.subvol, x.ino)).or_default() += n;
                    }
                }
                r.damaged_data.clear();
            }
            // Checksum items of this part: well formed, and only for allocated
            // data (mapped blocks, or those that an extent keeps).
            // (A few at a time: those of a full window can take a GiB.)
            let mut from = self.store.has_csum_tree()?.then_some(w.lo);
            let mut sums = Vec::new().into_iter();
            loop {
                let Some((k, v)) = sums.next() else {
                    let Some(lo) = from.take() else { break };
                    let some = self.store.range(CSUM_TREE, lo, w.hi, SUMS_AT_ONCE)?;
                    if some.len() == SUMS_AT_ONCE {
                        from = some.last().and_then(|(k, _)| k.next());
                    }
                    sums = some.into_iter();
                    continue;
                };
                if let Err(why @ FormatError::Unsupported { .. }) =
                    check_item(&vol, Tree::Plain(CSUM_TREE), k, &v)
                {
                    r.odd(format!("checksum tree: item {k:?}"), why);
                    continue;
                }
                let item = match Checksums::parse(k, &v) {
                    Ok(item) if k.ty == T_CSUM => item,
                    _ => {
                        r.bad(format!("csum item {k:?}: malformed key or value"));
                        continue;
                    }
                };
                for (blk, _) in item.iter() {
                    let allocated = if w.holds(blk) {
                        cover(&exts, &pending, blk).is_some()
                    } else {
                        self.data_extent_le(blk)?
                            .is_some_and(|(s0, l)| blk < s0.saturating_add(l))
                    };
                    if !allocated && !(r.explained && self.is_of_later(blk)?) {
                        r.bad(format!("csum for unreferenced block {blk}"));
                        break;
                    }
                }
            }
            // Verdicts: every extent but the window's last is complete.
            if let Some(last) = exts.pop() {
                if let Some(p) = pending.take() {
                    data_verdict(r, &p, locked_enc, unlocked_enc);
                }
                for e in &exts {
                    data_verdict(r, e, locked_enc, unlocked_enc);
                }
                pending = Some(last);
            }
        }
        if let Some(p) = pending {
            data_verdict(r, &p, locked_enc, unlocked_enc);
        }
        if !unlocked_enc.is_empty() {
            self.check_enc_tag_trees(r, unlocked_enc, &mapped_written_enc)?;
        }
        Ok(())
    }

    #[inline(never)]
    fn check_enc_window_blocks(
        &self,
        r: &mut Report,
        enc_verify: &[(u64, u64, u64, u64)],
        enc_unwritten: &[(u64, u64, u64)],
    ) {
        // (`check_with` says that memory was short.)
        let Ok(mut buf) = try_boxed_zero_block() else {
            return;
        };
        for &(subvol, start, len, write_gen) in enc_verify {
            for blk in start..start + len {
                let c = match self.csum_get(blk) {
                    Ok(Some(c)) => c,
                    Ok(None) => {
                        r.bad(format!("block {blk}: encrypted block has no checksum"));
                        continue;
                    }
                    Err(_) => {
                        r.bad(format!("block {blk}: covering csum item malformed"));
                        continue;
                    }
                };
                let tag = match self.store.tag_get_shared(subvol, blk) {
                    Ok(Some(t)) => t,
                    Ok(None) => {
                        r.bad(format!(
                            "block {blk}: encrypted block in subvolume {subvol} has no tag"
                        ));
                        continue;
                    }
                    Err(_) => {
                        r.bad(format!(
                            "block {blk}: tag item in subvolume {subvol} malformed"
                        ));
                        continue;
                    }
                };
                match self
                    .store
                    .read_verified_encrypted_into(subvol, blk, c, write_gen, &tag, &mut buf)
                {
                    Ok(()) => buf.as_mut_slice().zeroize(),
                    Err(NxfsError::Corrupted) => r.bad_data(
                        blk,
                        format!("block {blk}: encrypted data authentication or checksum mismatch"),
                    ),
                    Err(err) => r.bad_data(blk, format!("block {blk}: unreadable ({err:?})")),
                }
            }
        }
        for &(subvol, start, len) in enc_unwritten {
            for blk in start..start + len {
                match self.store.tag_get_shared(subvol, blk) {
                    Ok(Some(_)) => r.bad(format!(
                        "block {blk}: tag on an unwritten (preallocated) block in subvolume {subvol}"
                    )),
                    Ok(None) => {}
                    Err(_) => r.bad(format!(
                        "block {blk}: covering tag item in subvolume {subvol} malformed"
                    )),
                }
            }
        }
    }

    #[inline(never)]
    fn check_enc_tag_trees(
        &mut self,
        r: &mut Report,
        unlocked_enc: &BTreeSet<u64>,
        mapped_written_enc: &BTreeMap<u64, super::super::store::BlockBits>,
    ) -> Result<()> {
        for &subvol in unlocked_enc {
            match self.store.tag_tree_root(subvol) {
                Ok(None) => {
                    if mapped_written_enc
                        .get(&subvol)
                        .is_some_and(|m| m.iter_set().next().is_some())
                    {
                        r.bad(format!(
                            "subvolume {subvol}: written data blocks exist without a tag tree"
                        ));
                    }
                }
                Ok(Some(_)) => {
                    let tt = super::super::store::tag_tree_id(subvol);
                    let mapped = mapped_written_enc.get(&subvol);
                    let vol = self.store.item_volume();
                    for (k, v) in self.store.range(tt, Key::MIN, Key::MAX, usize::MAX)? {
                        if let Err(why @ FormatError::Unsupported { .. }) =
                            check_item(&vol, Tree::Tags(subvol), k, &v)
                        {
                            r.odd(format!("subvolume {subvol}: tag item {k:?}"), why);
                            continue;
                        }
                        let item = match Tags::parse(k, &v) {
                            Ok(item) if k.ty == T_CRYPT_TAG => item,
                            _ => {
                                r.bad(format!("subvolume {subvol}: malformed tag item {k:?}"));
                                continue;
                            }
                        };
                        for (blk, _) in item.iter() {
                            // Blocks an extent keeps for its other mappings
                            // keep their tags, as they keep their checksums.
                            // Unwritten blocks were checked with the maps.
                            if !mapped.is_some_and(|m| m.contains(blk))
                                && self.data_owner(blk)? != Some(subvol)
                                && !(r.explained && self.is_of_later(blk)?)
                            {
                                r.bad(format!(
                                    "subvolume {subvol}: tag for unmapped or unwritten block {blk}"
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    r.bad(format!(
                        "subvolume {subvol}: tag tree root malformed ({err:?})"
                    ));
                }
            }
        }
        Ok(())
    }

    /// The subvolume that owns the data extent holding `blk`.
    fn data_owner(&mut self, blk: u64) -> Result<Option<u64>> {
        let Some((start, len)) = self.data_extent_le(blk)? else {
            return Ok(None);
        };
        if blk - start >= len {
            return Ok(None);
        }
        let k = Key::new(start, T_EXTENT, len);
        let item = self
            .store
            .get(EXTENT_TREE, &k)?
            .ok_or(NxfsError::Corrupted)?;
        Ok(super::super::store::ExtentItem::decode(&k, &item)?
            .backref
            .data_subvol())
    }

    /// Whether `blk` is in an extent of a kind that only a later version knows.
    fn is_of_later(&mut self, blk: u64) -> Result<bool> {
        let last = Key::new(blk, T_EXTENT, u64::MAX);
        let vol = self.store.item_volume();
        Ok(self
            .store
            .seek_le(EXTENT_TREE, &last)?
            .is_some_and(|(k, v)| {
                let r = check_item(&vol, Tree::Plain(EXTENT_TREE), k, &v);
                k.ty == T_EXTENT
                    && blk - k.objectid < k.offset
                    && matches!(r, Err(FormatError::Unsupported { .. }))
            }))
    }

    /// Test helper: data extents (start -> (len, backref)) and their stored
    /// refcounts, read from the extent tree (the check no longer keeps
    /// these maps: REPAIR 2).
    #[cfg(test)]
    pub(crate) fn extent_maps(&mut self) -> ExtentMaps {
        let mut m = ExtentMaps::default();
        for (k, v) in self
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
            .unwrap()
        {
            if k.ty == T_EXTENT
                && let Ok(e) = super::super::store::ExtentItem::decode(&k, &v)
                && e.flags & super::super::store::EXT_DATA != 0
                && e.flags & super::super::store::EXT_META == 0
            {
                m.data_extents.insert(k.objectid, (k.offset, e.backref));
                m.data_refcounts.insert(k.objectid, e.refcount);
            }
        }
        m
    }

    /// The data extent with the greatest start <= `b` (any length), from
    /// the extent tree: (start, len).
    fn data_extent_le(&mut self, b: u64) -> Result<Option<(u64, u64)>> {
        let mut k = Key::new(b, T_EXTENT, u64::MAX);
        loop {
            let Some((fk, fv)) = self.store.seek_le(EXTENT_TREE, &k)? else {
                return Ok(None);
            };
            let data_end = self.store.data_end();
            if fk.ty == T_EXTENT
                && fk.objectid >= FIRST_DATA_BLOCK
                && fk.offset > 0
                && fk
                    .objectid
                    .checked_add(fk.offset)
                    .is_some_and(|e| e <= data_end)
                && let Ok(e) = super::super::store::ExtentItem::decode(&fk, &fv)
                && e.flags & super::super::store::EXT_DATA != 0
                && e.flags & super::super::store::EXT_META == 0
            {
                return Ok(Some((fk.objectid, fk.offset)));
            }
            match super::super::store::prev_key(fk) {
                Some(p) if p < k => k = p,
                _ => return Ok(None),
            }
        }
    }
}
