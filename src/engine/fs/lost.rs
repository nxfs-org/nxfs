// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a repair could not save (REPAIR 5).
//!
//! A damaged leaf can hold the mappings of a file whose inode is in another leaf.
//! Without them the range would be a hole and read as zeros, like good data.
//! `--salvage` therefore puts an extent of kind 3 there: reading it fails, a check
//! names the file, and it can be written over, cut off or deleted.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::node::Expect;
use super::super::sort;
use super::super::store::ExtentItem;
use super::repair::unless_damaged;
use super::*;

/// Keys that cannot be read any more: from the first one up to the second.
pub(super) type LostKeys = (Key, Option<Key>);

/// Part of a file whose mappings were in damaged leaves: file blocks
/// `[from, to)`.
pub(super) struct LostRange {
    pub subvol: u64,
    pub ino: u64,
    pub from: u64,
    pub to: u64,
    /// How many blocks the inode counted there, if that is known; the rest
    /// were holes.
    pub blocks: Option<u64>,
}

/// What a salvage could not read of one subvolume.
pub(super) struct LostPart {
    pub tree: u64,
    keys: Vec<LostKeys>,
    /// Numbers of the inodes that can have been in it: from, to (included).
    /// None that was never given out.
    inodes: Vec<(u64, u64)>,
    /// The subvolume and those it is a snapshot of: they created its data.
    origin: BTreeSet<u64>,
    /// Nothing at all could be read, and that was told.
    all: bool,
}

impl LostPart {
    /// Inode `ino` can have been in it.
    pub fn held(&self, ino: u64) -> bool {
        self.inodes.iter().any(|r| (r.0..=r.1).contains(&ino))
    }

    /// An entry of directory `dir` can have been in it with both of its items:
    /// a name of which one is left is known.
    fn hides_names_in(&self, dir: u64) -> bool {
        let hit = |ty: u8| {
            let (a, b) = (Key::new(dir, ty, 0), Key::new(dir, ty + 1, 0));
            self.keys
                .iter()
                .any(|(low, high)| *low < b && high.is_none_or(|h| h > a))
        };
        hit(T_DIR_HASH) && hit(T_DIR_INDEX)
    }
}

/// Directory, name.
pub(super) type GoneNames = BTreeSet<(u64, Vec<u8>)>;

/// An inode that is missing, and what is known of it.
#[derive(Default)]
pub(super) struct GoneInode {
    /// Those without a line.
    pub names: GoneNames,
    pub told_names: GoneNames,
    /// It was a directory, or something else. Neither: not known.
    pub directory: bool,
    pub file: bool,
    /// It is there, but what it points to is not, and it goes as well.
    pub symlink: bool,
    /// Only names in directories that are left alone tell of it: they stay.
    pub stays: bool,
    /// Data that its items named, if those are not in the lines on leaks.
    pub blocks: u64,
    /// The same, for the line that is made before they go.
    pub had: u64,
    /// There is a line on it.
    pub said: bool,
}

impl GoneInode {
    /// For the user, if nothing tells its name.
    pub fn line_without_name(&self, tree: u64, ino: u64, blocks: u64) -> String {
        let what = match (self.symlink, self.directory) {
            (true, _) => " (a symbolic link that lost its target)",
            (_, true) => " (a directory)",
            _ => "",
        };
        let held = match blocks {
            0 => String::new(),
            n => format!(", with {n} blocks of data"),
        };
        format!("subvolume {tree}: gone: inode {ino}{what}{held}. Its name could not be read")
    }
}

/// Data that nothing refers to any more.
pub(super) struct Leaked {
    /// Who wrote it. (A snapshot, or a clone, can have had it as well.)
    subvol: u64,
    ino: u64,
    blocks: u64,
    /// Its first block.
    at: u64,
    freed: bool,
}

impl Leaked {
    /// The subvolume and the inode that made it.
    pub fn made(&self) -> (u64, u64) {
        (self.subvol, self.ino)
    }

    /// Where it is, if its space is given back.
    pub fn freed_at(&self) -> Option<u64> {
        self.freed.then_some(self.at)
    }

    pub fn of(k: &Key, item: &ExtentItem, freed: bool) -> Option<Self> {
        match item.backref {
            BackRef::Data { subvol, ino, .. } => Some(Self {
                subvol,
                ino,
                blocks: k.offset,
                at: k.objectid,
                freed,
            }),
            _ => None,
        }
    }
}

/// A file with lost ranges, before they are marked.
struct LostFile {
    item: InodeItem,
    /// Ranges without a mapping, in file blocks.
    gaps: Vec<(u64, u64)>,
    mapped: u64,
}

/// Whether the extents of `ino` can be among the keys from `low` to `high`.
pub(crate) fn may_hold_extents(ino: u64, low: &Key, high: Option<&Key>) -> bool {
    *low < Key::new(ino, T_EXTENT_DATA + 1, 0)
        && high.is_none_or(|h| *h > Key::new(ino, T_EXTENT_DATA, 0))
}

impl<D: BlockDevice> Volume<D> {
    /// The key ranges of the damaged nodes of `tree`, in order.
    #[inline(never)]
    pub(crate) fn lost_keys(&mut self, tree: u64) -> Result<Vec<LostKeys>> {
        let mut seen = super::super::store::BlockBits::default();
        let mut out: Vec<LostKeys> = Vec::new();
        let mut stop = None;
        self.store.walk_shared_resilient(
            tree,
            &mut seen,
            &mut |_, _, _| Ok(()),
            &mut |exp: Expect, e| match e {
                NxfsError::Corrupted => out.push((exp.low, exp.high)),
                e => stop = Some(e),
            },
        )?;
        sort::sort(&mut out);
        stop.map_or(Ok(out), Err)
    }

    /// Mark the file ranges of subvolume `tree` whose mappings were under
    /// `keys` as lost, in its copy `temp`. Before the copy takes the place of
    /// the tree: a power cut must not leave a range that reads as zeros. Run
    /// again after a cut, it goes on with what is left.
    #[inline(never)]
    pub(super) fn mark_lost_ranges(
        &mut self,
        tree: u64,
        temp: u64,
        keys: &[LostKeys],
        batch: usize,
    ) -> Result<Vec<LostRange>> {
        let mut out = Vec::new();
        // An inode strictly inside a range is lost itself: only the first one
        // can have its item before it.
        let mut inodes: BTreeMap<u64, Vec<&LostKeys>> = BTreeMap::new();
        for k in keys {
            let ino = k.0.objectid;
            if Key::new(ino, T_INODE, 0) < k.0 && may_hold_extents(ino, &k.0, k.1.as_ref()) {
                inodes.entry(ino).or_default().push(k);
            }
        }
        for (ino, keys) in inodes {
            // What is lost, whether it has marks from an earlier run or not: the
            // tree itself has the inode as it was.
            let marks = self.marks_of(tree, temp, ino, &keys)?;
            let Some(f) = self.lost_file(tree, temp, ino, &keys, &marks)? else {
                continue;
            };
            let blocks = f.item.blocks.checked_sub(f.mapped);
            let blocks = blocks.filter(|&b| b > 0 && f.gaps.len() == 1);
            let gaps = f.gaps.clone();
            let todo = match marks.is_empty() {
                true => Some(f),
                false => self.lost_file(temp, temp, ino, &keys, &BTreeSet::new())?,
            };
            if let Some(f) = todo {
                self.mark_file(tree, temp, ino, f, batch)?;
            }
            for (from, to) in gaps {
                let range = LostRange {
                    subvol: tree,
                    ino,
                    from,
                    to,
                    blocks,
                };
                try_push(&mut out, range)?;
            }
        }
        Ok(out)
    }

    /// Where lost extents begin in file `ino` of `temp`, under `keys`: an earlier run
    /// that was cut off made them.
    ///
    /// A gap ends at the next mapping, not where the keys end, so some can be past
    /// those. What subvolume `tree` has there as well was copied, and is older.
    #[inline(never)]
    fn marks_of(
        &mut self,
        tree: u64,
        temp: u64,
        ino: u64,
        keys: &[&LostKeys],
    ) -> Result<BTreeSet<u64>> {
        let (first, end) = (
            Key::new(ino, T_EXTENT_DATA, 0),
            Key::new(ino, T_EXTENT_DATA + 1, 0),
        );
        let mut out = BTreeSet::new();
        let mut past: BTreeSet<u64> = BTreeSet::new();
        for (low, high) in keys {
            let high = high.filter(|h| *h < end);
            let hi = high.map_or(end, |h| {
                let reach = (MAX_EXTENT_BLOCKS + 1) * BLOCK as u64;
                Key::new(ino, T_EXTENT_DATA, h.offset.saturating_add(reach))
            });
            self.store
                .range_visit(temp, first.max(*low), hi, usize::MAX, |k, v| {
                    if let Some(e) = but_no_mem(FileExtent::decode(v))?
                        && e.kind == EXT_LOST
                    {
                        out.insert(k.offset);
                        if high.is_some_and(|h| *k >= h) {
                            past.insert(k.offset);
                        }
                    }
                    Ok(true)
                })?;
        }
        for at in past.intersection(&out.clone()) {
            let key = Key::new(ino, T_EXTENT_DATA, *at);
            if let Some(Some(_)) = unless_damaged(self.store.get(tree, &key))? {
                out.remove(at);
            }
        }
        Ok(out)
    }

    /// File `ino` of tree `temp`, with its inode as it is in `source`, if data of
    /// it was mapped under `keys`. Mappings at `marks` do not count.
    #[inline(never)]
    fn lost_file(
        &mut self,
        source: u64,
        temp: u64,
        ino: u64,
        keys: &[&LostKeys],
        marks: &BTreeSet<u64>,
    ) -> Result<Option<LostFile>> {
        let bs = BLOCK as u64;
        let key = Key::new(ino, T_INODE, 0);
        let Some(mut raw) = self.store.get(temp, &key)? else {
            return Ok(None);
        };
        // (Its leaf can be damaged since it was copied.)
        if source != temp
            && let Some(Some(v)) = unless_damaged(self.store.get(source, &key))?
        {
            // (Its type can have been corrected.)
            let kind = InodeItem::decode(&raw).map(|i| file_type(i.mode));
            raw = v;
            if let Ok(kind) = kind {
                super::repair::set_kind(&mut raw, kind)?;
            }
        }
        // (One that does not decode is left alone, and cannot be opened.)
        let Ok(item) = InodeItem::decode(&raw) else {
            return Ok(None);
        };
        if item.mode & S_IFMT != S_IFREG || item.size == 0 {
            return Ok(None);
        }
        let eof = item.size.div_ceil(bs);
        let (first, end) = (
            Key::new(ino, T_EXTENT_DATA, 0),
            Key::new(ino, T_EXTENT_DATA + 1, 0),
        );
        // What is still mapped, as file blocks. An item that does not decode
        // makes reads fail up to the next one.
        let mut mapped = 0u64;
        let mut maps: Vec<(u64, u64)> = Vec::new();
        let mut open = false;
        self.store
            .range_visit(temp, first, end, usize::MAX, |k, v| {
                if marks.contains(&k.offset) {
                    return Ok(true);
                }
                let s = k.offset / bs;
                if open && let Some(m) = maps.last_mut() {
                    m.1 = s;
                }
                let len = match but_no_mem(FileExtent::decode(v))? {
                    Some(e) => {
                        mapped = mapped.saturating_add(e.blocks());
                        open = false;
                        e.lblocks().max(1)
                    }
                    None => {
                        open = true;
                        u64::MAX
                    }
                };
                maps.push((s, s.saturating_add(len)));
                Ok(true)
            })?;
        // Inline data is not counted in `blocks`.
        let inline = item.blocks == 0
            && maps.is_empty()
            && item.size <= MAX_INLINE as u64
            && keys.iter().any(|k| k.0 <= first);
        if item.blocks == mapped && !inline {
            return Ok(None); // only holes were there
        }
        let mut gaps: Vec<(u64, u64)> = Vec::new();
        for (low, high) in keys {
            let mut at = if *low <= first { 0 } else { low.offset / bs };
            let mut to = eof;
            if let Some(h) = high
                && *h < end
            {
                // A mapping that starts before `h` can reach past it, but not
                // into the next one.
                let past = h.offset.div_ceil(bs);
                to = to.min(past.saturating_add(MAX_EXTENT_BLOCKS));
                if let Some(m) = maps.iter().find(|m| m.0 >= past) {
                    to = to.min(m.0);
                }
            }
            at = at.max(gaps.last().map_or(0, |g| g.1));
            for &(s, e) in &maps {
                if s >= to {
                    break;
                }
                if at < s {
                    gaps.push((at, s));
                }
                at = at.max(e);
            }
            if at < to {
                gaps.push((at, to));
            }
        }
        Ok(Some(LostFile { item, gaps, mapped }))
    }

    /// Put a lost extent into each gap of `f`.
    #[inline(never)]
    fn mark_file(
        &mut self,
        tree: u64,
        temp: u64,
        ino: u64,
        mut f: LostFile,
        batch: usize,
    ) -> Result<()> {
        // Until all is marked, the count stays as wrong as it is: it is what
        // tells the next run that something is missing.
        let last = f.gaps.len().div_ceil(batch.max(1)).saturating_sub(1);
        let old = self.store.selected();
        self.store.select_for_read(tree);
        let mut r = Ok(());
        for (i, gaps) in f.gaps.chunks(batch.max(1)).enumerate() {
            if i == last {
                f.item.blocks = f.mapped;
            }
            // (A leaf has room for 40 of them or more, and is at least half full.)
            r = self.salvage_step(gaps.len() as u64 / 20 + 8, 0, &mut |v| {
                for &(from, to) in gaps {
                    let e = FileExtent::lost(to - from, v.store.txn_gen());
                    let k = Key::new(ino, T_EXTENT_DATA, from * BLOCK as u64);
                    v.store.insert(temp, k, &e.encode())?;
                }
                let k = Key::new(ino, T_INODE, 0);
                let item = f.item.encode();
                v.store.insert_over(temp, k, &item, INODE_KNOWN)
            });
            if r.is_err() {
                break;
            }
        }
        self.store.select_for_read(old);
        r
    }

    /// One line for the user on a lost range.
    pub(super) fn describe_lost(&mut self, l: &LostRange) -> String {
        let bs = BLOCK as u64;
        let what = self.name_of(l.subvol, l.ino);
        let held = match l.blocks {
            Some(b) if b < l.to - l.from => {
                format!(" ({b} blocks of data, and holes)")
            }
            _ => String::new(),
        };
        format!(
            "{what}: bytes {}..{}{held}: reading them now fails",
            l.from * bs,
            l.to * bs
        )
    }

    /// The deleted inodes with a mark, as far as they can be read: subvolume,
    /// inode.
    pub(super) fn deleted_inodes(&mut self) -> Result<BTreeSet<(u64, u64)>> {
        let mut out = BTreeSet::new();
        for (id, flags) in self.sound_subvols()? {
            if flags & SUBVOL_DELETING != 0 {
                continue;
            }
            let mut from = Some(0);
            while let Some(ino) = from
                && let Some(Some(ino)) = but_no_mem(self.store.next_mark(id, ino))?
            {
                let inode = self.store.get(id, &Key::new(ino, T_INODE, 0));
                if let Some(Some(v)) = but_no_mem(inode)?
                    && InodeItem::decode(&v).is_ok_and(|i| i.nlink == 0)
                {
                    out.insert((id, ino));
                }
                from = ino.checked_add(1);
            }
        }
        Ok(out)
    }

    /// `keys` could not be read in subvolume `tree`, which is rebuilt.
    pub(super) fn lost_part(
        &mut self,
        tree: u64,
        keys: Vec<LostKeys>,
        all: bool,
    ) -> Result<LostPart> {
        let sv = self.subvol_item(tree)?;
        let top = self.store.seek_le(tree, &Key::MAX)?;
        let last = top.map_or(0, |(k, _)| k.objectid);
        let last = last.max(sv.next_ino.saturating_sub(1));
        let mut inodes = Vec::new();
        for (low, high) in &keys {
            let past = u64::from(*low > Key::new(low.objectid, T_INODE, 0));
            let from = low.objectid.saturating_add(past).max(ROOT_INO + 1);
            let to = match high {
                Some(h) if *h > Key::new(h.objectid, T_INODE, 0) => h.objectid,
                Some(h) => h.objectid.saturating_sub(1),
                None => last,
            };
            if from <= to.min(last) {
                inodes.push((from, to.min(last)));
            }
        }
        let mut origin = BTreeSet::from([tree]);
        let mut at = sv.parent;
        while at >= FIRST_SUBVOL && origin.insert(at) {
            match self.subvol_item(at) {
                Ok(sv) => at = sv.parent,
                Err(e @ (NxfsError::Io | NxfsError::NoMem)) => return Err(e),
                Err(_) => break, // deleted since
            }
        }
        Ok(LostPart {
            tree,
            keys,
            inodes,
            origin,
            all,
        })
    }

    /// Lines on the files that are gone and have no name any more, after the
    /// extents were repaired. `gone` are the inodes that are known to be missing
    /// (subvolume, inode): those with names were told. `leaked` is data of files
    /// that nothing else tells of. What may have been lost without any trace is
    /// said as well, but only where names can have been lost: every other file
    /// would still have one.
    #[inline(never)]
    pub(super) fn tell_unnamed(
        &mut self,
        parts: &[LostPart],
        mut gone: BTreeMap<(u64, u64), GoneInode>,
        leaked: &[Leaked],
        deleted: &BTreeSet<(u64, u64)>,
    ) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let subvols: BTreeMap<u64, u32> = self.subvol_entries()?.into_iter().collect();
        let mut data: BTreeMap<(u64, u64), u64> = BTreeMap::new();
        for (&at, g) in gone.iter().filter(|(_, g)| g.blocks > 0) {
            *data.entry(at).or_default() += g.blocks;
        }
        let mut stray: BTreeMap<(u64, u64), u64> = BTreeMap::new();
        // (What such a one had is not lost, or cannot be read.)
        let not_known = SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_F_ENCRYPTED;
        for l in leaked {
            let made = (l.subvol, l.ino);
            let mut known = deleted.contains(&made);
            if gone.contains_key(&made) {
                *data.entry(made).or_default() += l.blocks;
                known = true;
            }
            for p in parts {
                let at = (p.tree, l.ino);
                if at == made && known
                    || !p.held(l.ino)
                    || deleted.contains(&at)
                    || subvols.contains_key(&l.subvol) && !p.origin.contains(&l.subvol)
                    || !subvols.contains_key(&p.tree)
                    || self.has_inode(p.tree, l.ino)?
                {
                    continue;
                }
                known = true;
                *data.entry(at).or_default() += l.blocks;
                if !p.all {
                    gone.entry(at).or_default().file = true;
                }
            }
            // An earlier repair that was cut off can have left it.
            if !known
                && l.freed
                && subvols.get(&l.subvol).is_some_and(|f| f & not_known == 0)
                && !self.has_inode(l.subvol, l.ino)?
            {
                *stray.entry(made).or_default() += l.blocks;
            }
        }
        for (&(tree, ino), g) in gone.iter().filter(|(_, g)| g.names.is_empty() && !g.said) {
            let held = data.get(&(tree, ino)).copied().unwrap_or(0);
            out.push(g.line_without_name(tree, ino, held));
        }
        for ((tree, ino), n) in stray {
            out.push(format!(
                "{n} blocks of data that inode {ino} of subvolume {tree}, or of a snapshot of it, had: nothing refers to them any more, so their space can be given back"
            ));
        }
        for p in parts {
            if p.all || !subvols.contains_key(&p.tree) || !self.names_lost(p, &gone)? {
                continue;
            }
            let rest = self.unaccounted(p, &gone, deleted)?;
            for list in rest.chunks(16) {
                let list: Vec<String> = list
                    .iter()
                    .map(|&(a, b)| match a == b {
                        true => format!("{a}"),
                        false => format!("{a} to {b}"),
                    })
                    .collect();
                out.push(format!(
                    "subvolume {}: what could not be read may have held inodes {}: files and directories with these numbers are gone, unless they had been deleted before, and their names cannot be told",
                    p.tree,
                    list.join(", ")
                ));
            }
        }
        Ok(out)
    }

    pub(super) fn has_inode(&mut self, tree: u64, ino: u64) -> Result<bool> {
        Ok(self.store.get(tree, &Key::new(ino, T_INODE, 0))?.is_some())
    }

    /// A file can have been in `p` together with its names. Follow the
    /// directories up from it: the first one that is known lost the name of
    /// something in it.
    fn names_lost(&mut self, p: &LostPart, gone: &BTreeMap<(u64, u64), GoneInode>) -> Result<bool> {
        if p.hides_names_in(ROOT_INO) {
            return Ok(true);
        }
        let of_tree = gone.range((p.tree, 0)..=(p.tree, u64::MAX));
        for (&(_, ino), g) in of_tree {
            if !g.symlink && (g.directory || !g.file) && p.hides_names_in(ino) {
                return Ok(true);
            }
        }
        // A directory that is left lost entries behind its own item.
        for (low, _) in &p.keys {
            let ino = low.objectid;
            let item = self.store.get(p.tree, &Key::new(ino, T_INODE, 0))?;
            // (One that does not decode can be a directory.)
            if item.is_some_and(|i| InodeItem::decode(&i).map_or(true, |i| i.is_dir()))
                && p.hides_names_in(ino)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The inode numbers of `p` that nothing is known of.
    fn unaccounted(
        &mut self,
        p: &LostPart,
        gone: &BTreeMap<(u64, u64), GoneInode>,
        deleted: &BTreeSet<(u64, u64)>,
    ) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        for &(from, to) in &p.inodes {
            let all = (p.tree, from)..=(p.tree, to);
            let mut known: BTreeSet<u64> = gone.range(all.clone()).map(|(k, _)| k.1).collect();
            known.extend(deleted.range(all).map(|k| k.1));
            let (first, end) = (Key::new(from, 0, 0), Key::new(to, u8::MAX, u64::MAX));
            self.store
                .range_visit(p.tree, first, end, usize::MAX, |k, _| {
                    if k.ty == T_INODE {
                        known.insert(k.objectid);
                    }
                    Ok(true)
                })?;
            let mut at = from;
            for ino in known {
                if at < ino {
                    out.push((at, ino - 1));
                }
                at = ino.saturating_add(1);
            }
            if at <= to {
                out.push((at, to));
            }
        }
        Ok(out)
    }

    /// Path, inode number and subvolume of a file, for a message.
    pub(super) fn name_of(&mut self, subvol: u64, ino: u64) -> String {
        match self.path_of_inode(subvol, ino) {
            Some(p) => format!(
                "{} (inode {ino}, subvolume {subvol})",
                String::from_utf8_lossy(&p)
            ),
            None => format!("inode {ino} of subvolume {subvol}"),
        }
    }
}
