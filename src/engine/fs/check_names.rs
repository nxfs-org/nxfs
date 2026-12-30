// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::check_item;
use crate::format::node::Tree;
use crate::format::registry::{Class, item_class};
use crate::format::{END_INODE, FormatError};

/// The first field of an inode item that is outside its range although nothing
/// is hidden by it.
fn odd_inode_field(item: &[u8], generation: u64, later: bool) -> Option<&'static str> {
    let vol = crate::format::items::Volume {
        generation,
        end_block: 0,
        group_blocks: 0,
        later,
    };
    let field = inode_item::InodeRef::parse(item).ok()?.odd_field(&vol)?;
    Some(field.trim_start_matches("inode: "))
}

impl<D: BlockDevice> Volume<D> {
    pub(crate) fn check_namespace(
        &mut self,
        r: &mut Report,
        agg: &mut DataAgg,
        mappings_only: bool,
    ) -> Result<()> {
        if !mappings_only {
            return self.check_names_in(r, agg, false);
        }
        // A subvolume being deleted is partly dropped, and nobody knows what is right in one
        // that needs a later version: only its mappings count (for refcounts); its
        // namespace findings are not reported.
        let mut scratch = Report::default();
        scratch.explained = r.explained;
        let done = self.check_names_in(&mut scratch, agg, true);
        // (An extent that such an item maps is no leak.)
        r.unknown_items = r.unknown_items.saturating_add(scratch.unknown_items);
        r.unknown_user |= scratch.unknown_user;
        done
    }

    fn check_names_in(
        &mut self,
        r: &mut Report,
        agg: &mut DataAgg,
        mappings_only: bool,
    ) -> Result<()> {
        let commit_gen = self.store.generation();
        let data_end = self.store.data_end();
        let items = if mappings_only {
            self.store.items_left(self.store.selected())?
        } else {
            self.store.range(SV, Key::MIN, Key::MAX, usize::MAX)?
        };
        let svv = self
            .store
            .get(ROOT_TREE, &Key::new(self.store.selected(), T_SUBVOL, 0))?
            .ok_or(NxfsError::Corrupted)?;
        let sv_item = SubvolItem::decode(&svv, self.store.selected(), self.store.later())?;
        let encrypted = sv_item.flags & SUBVOL_F_ENCRYPTED != 0;
        let next_ino = if encrypted {
            match items
                .iter()
                .find(|(k, _)| *k == Key::new(0, T_CRYPT_META, 0))
            {
                Some((_, v)) => match CryptMetaItem::decode(v) {
                    Ok(meta) => meta.next_ino,
                    // Not damage: there is no `next_ino` to compare with.
                    Err(NxfsError::NotSupported) => {
                        r.bad(format!(
                            "encrypted subvolume {}: this version does not know its T_CRYPT_META item",
                            self.store.selected()
                        ));
                        u64::MAX
                    }
                    Err(_) => {
                        r.bad(format!(
                            "encrypted subvolume {}: bad T_CRYPT_META item",
                            self.store.selected()
                        ));
                        FIRST_FREE_INO
                    }
                },
                None => {
                    r.bad(format!(
                        "encrypted subvolume {}: missing T_CRYPT_META item",
                        self.store.selected()
                    ));
                    FIRST_FREE_INO
                }
            }
        } else {
            sv_item.next_ino
        };
        if next_ino > END_INODE {
            r.bad(format!(
                "next inode number {next_ino} is no number of an inode"
            ));
        }
        let mut inodes: BTreeMap<u64, InodeItem> = BTreeMap::new();
        // (child ino) -> names pointing at it, as (parent, name, index)
        let mut entries: BTreeMap<u64, Vec<(u64, Vec<u8>, u64)>> = BTreeMap::new();
        let mut refs: BTreeMap<u64, Vec<(u64, Vec<u8>, u64)>> = BTreeMap::new();
        let mut index_items: BTreeMap<(u64, u64), (u64, u8, Vec<u8>)> = BTreeMap::new();
        let mut hash_items: Vec<(u64, u64, HashEntry)> = Vec::new();
        let mut hash_cont: BTreeMap<(u64, u64), bool> = BTreeMap::new();
        let mut xattr_cont: BTreeMap<(u64, u64), bool> = BTreeMap::new();
        let mut xattr_entries: Vec<(u64, u64, XEntry)> = Vec::new();
        let mut extents: Vec<(u64, u64, FileExtent)> = Vec::new();
        let mut subdirs: BTreeMap<u64, u32> = BTreeMap::new();
        let mut marks: BTreeSet<u64> = BTreeSet::new();
        let mut above = 0;
        // Inode and type of items of a later version: what they hold is not counted.
        let mut unknown: BTreeSet<(u64, u8)> = BTreeSet::new();
        // Inodes with a flag of one: only the blocks that they have are counted.
        let mut foreign: BTreeSet<u64> = BTreeSet::new();
        let mut unsaid = Report::default();
        let vol = self.store.item_volume();
        let tree = match encrypted {
            true => Tree::Encrypted(self.store.selected()),
            false => Tree::Plain(self.store.selected()),
        };
        for (k, v) in &items {
            // (That is judged above.)
            if encrypted && *k == Key::new(0, T_CRYPT_META, 0) {
                continue;
            }
            // (The inode item comes first.)
            let is_foreign = foreign.contains(&k.objectid);
            if is_foreign && matches!(k.ty, T_DIR_HASH | T_DIR_INDEX) {
                continue;
            }
            if let Err(why) = check_item(&vol, tree, *k, v) {
                if r.explained && matches!(why, FormatError::Unsupported { .. }) {
                    unknown.insert((k.objectid, k.ty));
                } else if is_foreign && k.ty != T_INODE_REF && k.ty != T_INODE_EXTREF {
                    continue;
                }
                r.odd_user(format!("item {k:?}"), why);
                continue;
            }
            if k.ty == T_PENDING {
                marks.insert(k.offset);
                continue;
            }
            // Of a later version, and allowed.
            if item_class(k.ty) == Some(Class::Compat) {
                continue;
            }
            if k.objectid < ROOT_INO || k.objectid >= next_ino {
                if !(ROOT_INO..=END_INODE).contains(&k.objectid) {
                    r.bad(format!("item {k:?}: no number of an inode"));
                    continue;
                }
                // (It must not hide what else is wrong.)
                above = above.max(k.objectid);
            }
            match k.ty {
                T_INODE => match InodeItem::decode(v) {
                    Ok(i) => {
                        let of = format!("inode {}", k.objectid);
                        match odd_inode_field(v, commit_gen, r.explained) {
                            Some(field) if field.starts_with("flag") => {
                                r.bad(format!("{of}: {field}"));
                            }
                            Some(field) => r.bad(format!("{of}: {field} out of range")),
                            None => {}
                        }
                        let needs = inode_item::InodeRef::understood(i.flags);
                        if let Some(why) = needs.err().filter(|_| r.explained) {
                            foreign.insert(k.objectid);
                            r.odd_user(of, why);
                        }
                        inodes.insert(k.objectid, i);
                    }
                    Err(_) => r.bad(format!("inode {}: bad item", k.objectid)),
                },
                T_INODE_REF => match decode_refs(v) {
                    Ok(list) => {
                        for (idx, n) in list {
                            refs.entry(k.objectid).or_default().push((k.offset, n, idx));
                        }
                    }
                    Err(_) => r.bad(format!("{k:?}: bad inode ref")),
                },
                T_INODE_EXTREF => match decode_extrefs(v) {
                    Ok(list) => {
                        for (parent, idx, n) in list {
                            if self.extref_hash(parent, &n)? != k.offset {
                                r.bad(format!("{k:?}: extref hashes elsewhere"));
                            }
                            refs.entry(k.objectid).or_default().push((parent, n, idx));
                        }
                    }
                    Err(_) => r.bad(format!("{k:?}: bad extended ref")),
                },
                T_DIR_HASH => match decode_hash(v) {
                    Ok((cont, list)) => {
                        hash_cont.insert((k.objectid, k.offset), cont.goes_on());
                        for e in list {
                            hash_items.push((k.objectid, k.offset, e));
                        }
                    }
                    Err(_) => r.bad(format!("{k:?}: bad dir hash item")),
                },
                T_DIR_INDEX => match decode_index(v) {
                    Ok((ino, ty, name)) => {
                        if valid_name(&name).is_err() || k.offset < FIRST_INDEX {
                            r.bad(format!("{k:?}: invalid name or index"));
                        }
                        entries
                            .entry(ino)
                            .or_default()
                            .push((k.objectid, name.clone(), k.offset));
                        index_items.insert((k.objectid, k.offset), (ino, ty, name));
                    }
                    Err(_) => r.bad(format!("{k:?}: bad dir index item")),
                },
                T_EXTENT_DATA => match FileExtent::decode(v) {
                    // A generation from the future would let a write treat
                    // an extent shared with a snapshot as private (in-place
                    // conversion of preallocated blocks).
                    Ok(e) => {
                        if e.generation > self.store.txn_gen() {
                            r.bad(format!(
                                "{k:?}: file extent generation {} is newer than the volume ({})",
                                e.generation,
                                self.store.txn_gen()
                            ));
                        }
                        if e.compression != 0 && sv_item.flags & SUBVOL_BASIC != 0 {
                            r.bad(format!(
                                "{k:?}: compressed data in a basic subvolume, which a small reader may not know"
                            ));
                        }
                        extents.push((k.objectid, k.offset, e));
                    }
                    Err(_) => r.bad(format!("{k:?}: bad file extent")),
                },
                T_XATTR => match decode_xattrs(v) {
                    Ok((cont, list)) => {
                        xattr_cont.insert((k.objectid, k.offset), cont.goes_on());
                        for e in list {
                            xattr_entries.push((k.objectid, k.offset, e));
                        }
                    }
                    Err(_) => r.bad(format!("{k:?}: bad xattr item")),
                },
                _ => r.bad(format!("{k:?}: unexpected item type")),
            }
        }
        if above != 0 {
            r.bad(format!(
                "next inode number {next_ino}, but there are items of inode {above}"
            ));
        }
        // Each name sits on its collision chain: in the item at its hash, or
        // at a later key reached only through continued items (G2).
        for (dir, off, e) in &hash_items {
            let h = self.name_hash(&e.name)?;
            let on_chain = h <= *off
                && off - h < MAX_HASH_CHAIN
                && (h..*off).all(|x| hash_cont.get(&(*dir, x)) == Some(&true));
            if !on_chain {
                r.bad(format!(
                    "dir {dir}: entry {} at hash key {off} is not on its collision chain from {h}",
                    shown(&e.name, e.index, encrypted)
                ));
            }
        }
        // Hash and index items agree one-to-one.
        if hash_items.len() != index_items.len() {
            r.bad(format!(
                "{} hash entries vs {} index entries",
                hash_items.len(),
                index_items.len()
            ));
        }
        find_duplicates(&hash_items, &refs, encrypted, r);
        for (dir, _, e) in &hash_items {
            match index_items.get(&(*dir, e.index)) {
                Some((ino, ty, name)) if *ino == e.ino && *ty == e.ty && *name == e.name => {}
                _ => r.bad(format!(
                    "dir {dir}: hash entry {} has no index twin",
                    shown(&e.name, e.index, encrypted)
                )),
            }
        }
        // What stands in a folder that cannot be understood is known from the other side.
        for (&child, list) in &refs {
            let there = list.iter().filter(|n| foreign.contains(&n.0));
            for name in there {
                entries.entry(child).or_default().push(name.clone());
            }
        }
        // Names are unique within a directory.
        let mut seen_names: BTreeSet<(u64, &[u8])> = BTreeSet::new();
        for ((dir, index), (_, _, name)) in &index_items {
            if !seen_names.insert((*dir, name.as_slice())) {
                r.bad(format!(
                    "dir {dir}: duplicate name {}",
                    shown(name, *index, encrypted)
                ));
            }
        }
        // Unfinished work (FORMAT 7.5). A mark of a file with a name stands for
        // what a truncate has left behind its end.
        let svid = self.store.selected();
        let field = but_no_mem(self.store.pending_ino(svid))?;
        marks.extend(field.filter(|&ino| ino != 0));
        if !marks.is_empty() && sv_item.flags & SUBVOL_WORK == 0 {
            r.bad(format!(
                "subvolume {svid}: {} marks of unfinished work, but its flag is not set: it is not done",
                marks.len()
            ));
        }
        let mut orphans = BTreeSet::new();
        for &ino in &marks {
            let what = match inodes.get(&ino) {
                Some(i) if i.nlink == 0 => {
                    orphans.insert(ino);
                    "orphan inode awaiting reclamation"
                }
                Some(_) => "truncate tail awaiting reclamation",
                None => {
                    r.bad(format!(
                        "subvolume {svid}: mark of unfinished work for missing inode {ino}"
                    ));
                    continue;
                }
            };
            r.pending.push(format!("subvolume {svid}: {what} ({ino})"));
        }
        // Root directory: exists, is a directory, has no parent entry.
        match inodes.get(&ROOT_INO) {
            Some(i) if i.is_dir() => {}
            _ => r.bad("root directory missing or not a directory".into()),
        }
        if entries.contains_key(&ROOT_INO) || refs.contains_key(&ROOT_INO) {
            r.bad("root directory has a parent entry (linked inside the tree)".into());
        }
        for (&child, list) in &entries {
            for (parent, name, idx) in list {
                match inodes.get(parent) {
                    Some(p) if p.is_dir() => {}
                    _ => r.bad(format!(
                        "entry {} in non-directory {parent}",
                        shown(name, *idx, encrypted)
                    )),
                }
                let ok = refs.get(&child).is_some_and(|v| {
                    v.iter()
                        .any(|(p, n, i)| p == parent && n == name && i == idx)
                });
                if !ok {
                    r.bad(format!(
                        "dir {parent}: entry {} -> {child} has no matching inode ref",
                        shown(name, *idx, encrypted)
                    ));
                }
            }
        }
        for (ino, list) in &refs {
            for (parent, name, idx) in list.iter().filter(|n| !foreign.contains(&n.0)) {
                match index_items.get(&(*parent, *idx)) {
                    Some((c, _, n)) if c == ino && n == name => {}
                    _ => r.bad(format!(
                        "inode ref {ino} <- {parent}/{} has no entry",
                        shown(name, *idx, encrypted)
                    )),
                }
            }
        }
        for (ino, list) in &entries {
            if let Some(i) = inodes.get(ino)
                && i.is_dir()
            {
                for (p, _, _) in list {
                    *subdirs.entry(*p).or_default() += 1;
                }
                if list.len() != 1 {
                    r.bad(format!("directory {ino} has {} names", list.len()));
                }
            }
        }
        // The counter for new entries is above every index in use, or a new entry
        // would need the place of an old one.
        let mut last: BTreeMap<u64, u64> = BTreeMap::new();
        let of_hash = hash_items.iter().map(|(dir, _, e)| (*dir, e.index));
        for (dir, index) in index_items.keys().copied().chain(of_hash) {
            let max = last.entry(dir).or_default();
            *max = index.max(*max);
        }
        for (dir, last) in last {
            match inodes.get(&dir) {
                Some(d) if d.is_dir() && last < d.next_index => {}
                Some(d) if d.is_dir() && last == u64::MAX => r.bad(format!(
                    "directory {dir}: an entry has index {last}, and no counter for new entries can be above it: --salvage moves the file to /lost+found"
                )),
                Some(d) if d.is_dir() => r.bad(format!(
                    "directory {dir}: the counter for new entries is {}, but index {last} is in use: new entries may fail until a repair raises it",
                    d.next_index
                )),
                _ => r.bad(format!("directory {dir}: has entries, but is not a directory")),
            }
        }
        for (k, (ino, ty, _)) in &index_items {
            match inodes.get(ino) {
                Some(i) if file_type(i.mode) == *ty => {}
                Some(_) => r.bad(format!("entry {k:?}: type mismatch")),
                None => r.bad(format!("entry {k:?}: dangling (inode {ino} missing)")),
            }
        }
        // Every named inode is reachable from the root: a detached
        // directory cycle passes every local check.
        let mut children: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for ((dir, _), (ino, _, _)) in &index_items {
            children.entry(*dir).or_default().push(*ino);
        }
        for (child, list) in &entries {
            for (dir, _, _) in list.iter().filter(|n| foreign.contains(&n.0)) {
                children.entry(*dir).or_default().push(*child);
            }
        }
        let mut reachable = BTreeSet::new();
        let mut queue = alloc::vec![ROOT_INO];
        while let Some(d) = queue.pop() {
            if !reachable.insert(d) {
                continue;
            }
            if let Some(c) = children.get(&d) {
                queue.extend(c.iter().copied().filter(|x| !reachable.contains(x)));
            }
        }
        for ino in entries.keys() {
            if !reachable.contains(ino) {
                r.bad(format!(
                    "inode {ino}: named but unreachable from the root (detached cycle)"
                ));
            }
        }
        // This subvolume's mapping runs (regular, preallocated, xattr value
        // and compressed); duplicates within the subvolume are found by a
        // sorted sweep below, not a per-block map.
        let mut map_runs: Vec<MapRun> = Vec::new();
        // Extended attributes: on their hash chain, unique per inode, value
        // blocks inside the data region and owned once (NAMESPACE.md 4).
        let mut xattr_count: BTreeMap<u64, u64> = BTreeMap::new();
        let mut xattr_names: BTreeSet<(u64, Vec<u8>)> = BTreeSet::new();
        for (ino, off, e) in &xattr_entries {
            let r = if foreign.contains(ino) {
                &mut unsaid
            } else {
                &mut *r
            };
            if !inodes.contains_key(ino) {
                r.bad(format!(
                    "xattr {} of missing inode {ino}",
                    shown(&e.name, *off, encrypted)
                ));
                continue;
            }
            *xattr_count.entry(*ino).or_default() += 1;
            if !xattr_names.insert((*ino, e.name.clone())) {
                r.bad(format!(
                    "inode {ino}: duplicate xattr {}",
                    shown(&e.name, *off, encrypted)
                ));
            }
            let h = self.xattr_hash(&e.name)?;
            let on_chain = h <= *off
                && off - h < MAX_HASH_CHAIN
                && (h..*off).all(|x| xattr_cont.get(&(*ino, x)) == Some(&true));
            if !on_chain {
                r.bad(format!(
                    "inode {ino}: xattr {} is not on its collision chain",
                    shown(&e.name, *off, encrypted)
                ));
            }
            if !e.is_whole() && inodes.get(ino).is_none_or(|i| i.nlink != 0) {
                r.bad(format!(
                    "inode {ino}: xattr {}: blocks of its value are missing",
                    shown(&e.name, *off, encrypted)
                ));
            }
            if let XValue::Extent {
                generation, runs, ..
            } = &e.value
            {
                if *generation > commit_gen {
                    r.bad(format!(
                        "inode {ino}: xattr {}: generation {generation} is newer than the volume",
                        shown(&e.name, *off, encrypted)
                    ));
                }
                for &(s, n) in runs {
                    let Some(end) = s
                        .checked_add(n)
                        .filter(|&x| s >= FIRST_DATA_BLOCK && x <= data_end)
                    else {
                        r.bad(format!(
                            "inode {ino}: xattr run ({s},{n}) outside the data region"
                        ));
                        continue;
                    };
                    map_runs.push(MapRun {
                        start: s,
                        len: end - s,
                        ino: *ino,
                        kind: RUN_XATTR,
                        subvol: svid,
                        generation: *generation,
                    });
                }
            }
        }
        let mut blocks_of: BTreeMap<u64, u64> = BTreeMap::new();
        let mut last_end: BTreeMap<u64, u64> = BTreeMap::new();
        // Inodes with inline data: that item is their only extent.
        let mut inline_of: BTreeSet<u64> = BTreeSet::new();
        for (ino, off, e) in &extents {
            let r = if foreign.contains(ino) {
                &mut unsaid
            } else {
                &mut *r
            };
            let Some(i) = inodes.get(ino) else {
                r.bad(format!("extent of missing inode {ino}"));
                // (A deletion that is under way takes the inode first.)
                if mappings_only
                    && e.is_mapped()
                    && e.disk_start >= FIRST_DATA_BLOCK
                    && e.disk_start
                        .checked_add(e.disk_len)
                        .is_some_and(|x| x <= data_end)
                {
                    map_runs.push(MapRun {
                        start: e.disk_start,
                        len: e.disk_len,
                        ino: *ino,
                        kind: match (e.compression, e.kind) {
                            (0, EXT_PREALLOC) => RUN_PREALLOC,
                            (0, _) => RUN_PLAIN,
                            _ => RUN_COMPRESSED,
                        },
                        subvol: svid,
                        generation: e.generation,
                    });
                }
                continue;
            };
            if *off % BLOCK as u64 != 0 {
                r.bad(format!("inode {ino}: unaligned extent at {off}"));
                continue;
            }
            if !(1..=commit_gen).contains(&e.generation) {
                r.bad(format!(
                    "inode {ino}: extent at {off}: generation {} not in [1, commit generation {commit_gen}]",
                    e.generation
                ));
            }
            if inline_of.contains(ino) {
                r.bad(format!("inode {ino}: inline data beside other extents"));
            }
            let fb = off / BLOCK as u64;
            if let Some(&le) = last_end.get(ino)
                && fb < le
            {
                r.bad(format!("inode {ino}: overlapping extents at block {fb}"));
            }
            match e.kind {
                EXT_LOST => {
                    let end = fb.saturating_add(e.lblocks());
                    let eof = i.size.div_ceil(BLOCK as u64);
                    last_end.insert(*ino, end);
                    if i.mode & S_IFMT != S_IFREG || end > eof && !marks.contains(ino) {
                        r.bad(format!(
                            "inode {ino}: a lost extent at {off} where no data can be"
                        ));
                    }
                    let n = end.min(eof).saturating_sub(fb);
                    if n > 0 && i.nlink > 0 {
                        let lost = r.damaged_files.entry((svid, *ino)).or_default();
                        *lost = lost.saturating_add(n);
                        r.bad(format!(
                            "subvolume {svid}: inode {ino}: lost data, bytes {off}..{}",
                            off + n * BLOCK as u64
                        ));
                    }
                }
                EXT_REGULAR | EXT_PREALLOC => {
                    let (Some(end), Some(disk_end)) = (
                        fb.checked_add(e.lblocks()),
                        e.disk_start.checked_add(e.disk_len),
                    ) else {
                        r.bad(format!("inode {ino}: extent overflows"));
                        continue;
                    };
                    if e.disk_start < FIRST_DATA_BLOCK || disk_end > data_end {
                        r.bad(format!("inode {ino}: extent outside the data region"));
                        continue;
                    }
                    last_end.insert(*ino, end);
                    let is_long_symlink = i.mode & S_IFMT == S_IFLNK
                        && *off == 0
                        && e.disk_len == 1
                        && i.size > MAX_INLINE as u64
                        && i.size <= MAX_SYMLINK as u64;
                    let prealloc = e.kind == EXT_PREALLOC;
                    if (i.mode & S_IFMT != S_IFREG && !is_long_symlink)
                        || (prealloc && i.mode & S_IFMT != S_IFREG)
                    {
                        r.bad(format!("inode {ino}: data extent on non-file"));
                    }
                    // Written data lies behind the end or reaches over it
                    // only under a mark (NAMESPACE.md 2); preallocated
                    // blocks read as zeros.
                    let eof_block = i.size.div_ceil(BLOCK as u64);
                    if fb >= eof_block {
                        if !marks.contains(ino) && !prealloc {
                            r.bad(format!("inode {ino}: tail extent past EOF without a mark"));
                        }
                    } else if end > eof_block && !prealloc && !marks.contains(ino) {
                        r.bad(format!("inode {ino}: extent straddles EOF"));
                    }
                    *blocks_of.entry(*ino).or_default() += e.blocks();
                    if e.compression != 0 {
                        // Stored blocks of a compressed extent (possibly
                        // shared by several trimmed pieces): owned by this
                        // inode; it must decompress to cover the piece.
                        map_runs.push(MapRun {
                            start: e.disk_start,
                            len: disk_end - e.disk_start,
                            ino: *ino,
                            kind: RUN_COMPRESSED,
                            subvol: svid,
                            generation: e.generation,
                        });
                        let len = self.decompress_extent(e).map(|mut d| {
                            let len = d.len() as u64;
                            self.wipe_secret(&mut d);
                            len
                        });
                        match len {
                            Ok(len) if len >= e.extent_offset + e.num_bytes => {}
                            Ok(_) => r.bad(format!(
                                "inode {ino}: compressed extent shorter than its item"
                            )),
                            Err(err) => r.bad(format!(
                                "inode {ino}: compressed extent at {} unreadable ({err:?})",
                                e.disk_start
                            )),
                        }
                    } else if e.disk_len > 0 {
                        map_runs.push(MapRun {
                            start: e.disk_start,
                            len: e.disk_len,
                            ino: *ino,
                            kind: if prealloc { RUN_PREALLOC } else { RUN_PLAIN },
                            subvol: svid,
                            generation: e.generation,
                        });
                    }
                }
                _ => {
                    // Symlink targets; with `INLINE_DATA` also small regular
                    // files (their whole content, NAMESPACE.md 2).
                    let fmt = i.mode & S_IFMT;
                    let file_ok = fmt == S_IFLNK || fmt == S_IFREG;
                    if !file_ok
                        || *off != 0
                        || i.size != e.num_bytes
                        || e.inline.len() > MAX_INLINE
                        || last_end.contains_key(ino)
                    {
                        r.bad(format!("inode {ino}: inline extent mismatch"));
                    }
                    inline_of.insert(*ino);
                }
            }
        }
        for (ino, i) in &inodes {
            let names = entries.get(ino).map_or(0, |v| v.len()) as u32;
            let want = if i.is_dir() {
                if orphans.contains(ino) {
                    0 // removed while open: nlink 0 until reclaimed
                } else {
                    2 + subdirs.get(ino).copied().unwrap_or(0)
                }
            } else {
                names
            };
            let is_foreign = foreign.contains(ino);
            if i.nlink != want && !(is_foreign && i.is_dir()) {
                r.bad(format!(
                    "inode {ino}: nlink {} but {} links found",
                    i.nlink, want
                ));
            }
            if *ino != ROOT_INO && names == 0 && !orphans.contains(ino) {
                r.leak(format!("inode {ino}: unreachable and not an orphan (leak)"));
            }
            if orphans.contains(ino) && names != 0 {
                r.bad(format!(
                    "inode {ino}: marked as deleted, but has {names} names"
                ));
            }
            if is_foreign {
                continue;
            }
            if i.xattr_count != xattr_count.get(ino).copied().unwrap_or(0)
                && !unknown.contains(&(*ino, T_XATTR))
            {
                r.bad(format!(
                    "inode {ino}: xattr_count {} but {} xattrs found",
                    i.xattr_count,
                    xattr_count.get(ino).copied().unwrap_or(0)
                ));
            }
            if i.blocks != blocks_of.get(ino).copied().unwrap_or(0)
                && !unknown.contains(&(*ino, T_EXTENT_DATA))
            {
                r.bad(format!(
                    "inode {ino}: blocks field {} != mapped blocks",
                    i.blocks
                ));
            }
            // (One that is being reclaimed loses its target first.)
            if i.mode & S_IFMT == S_IFLNK
                && i.nlink > 0
                && !extents.iter().any(|(x, _, _)| x == ino)
                && !unknown.contains(&(*ino, T_EXTENT_DATA))
            {
                r.bad(format!("symlink {ino}: no target"));
            }
        }
        for o in &orphans {
            if *o == ROOT_INO || children.contains_key(o) {
                r.bad(format!(
                    "inode {o}: marked as deleted, but it is the root directory or has entries"
                ));
            }
        }
        // Shared plain mappings are valid: the extent's refcount and the
        // volume-wide data pass below count every mapping item. Compressed
        // pieces already allow several logical mappings of one stored run.
        agg.runs.extend(map_runs);
        Ok(())
    }
}
