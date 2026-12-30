// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Make the names of a new tree anew from what is left of them. What was done, and
    /// what was lost.
    pub(super) fn rebuild_names(
        &mut self,
        id: u64,
        empty_links: &BTreeSet<u64>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let f = self.read_files()?;
        let mut inodes = f.inodes;
        let mut said = (Vec::new(), Vec::new());
        let items = self.store.range(SV, Key::MIN, Key::MAX, usize::MAX)?;
        self.reconcile_salvaged_dirs(id, &items, &mut inodes, &f.unread, empty_links, &mut said)?;
        Ok(said)
    }

    /// `ino` can be read and is a directory.
    fn is_directory(&mut self, ino: u64) -> Result<bool> {
        Ok(unless_damaged(self.inode(ino))?.is_some_and(|i| i.is_dir()))
    }

    /// `/lost+found` of the selected subvolume (created if missing). If
    /// that name is taken by something that is not a directory, the first
    /// free `lost+found.N` is used instead. `None`: the
    /// root directory cannot be read.
    pub(super) fn lost_and_found(&mut self) -> Result<Option<u64>> {
        if !self.is_directory(ROOT_INO)? {
            return Ok(None);
        }
        let mut name: Vec<u8> = b"lost+found".to_vec();
        for n in 0..=1000u32 {
            if n > 0 {
                name = format!("lost+found.{n}").into_bytes();
            }
            match self.find_entry_ino(ROOT_INO, &name) {
                Ok(Some(ino)) if self.is_directory(ino)? && self.takes_entries(ino)? => {
                    return Ok(Some(ino));
                }
                // Taken, or its place in the directory does not decode.
                Ok(Some(_)) | Err(NxfsError::Corrupted) => continue,
                Ok(None) => break,
                Err(e) => return Err(e),
            }
        }
        if self.find_entry_ino(ROOT_INO, &name)?.is_some() {
            return Err(NxfsError::Exist);
        }
        if !self.takes_entries(ROOT_INO)? {
            return Ok(None);
        }
        let ino = self.alloc_ino()?;
        let tg = self.store.txn_gen();
        let mut i = InodeItem::new(tg, S_IFDIR | 0o700, 2, self.now);
        let index = self.add_entry(ROOT_INO, &name, ino, file_type(S_IFDIR))?;
        self.add_ref(ino, ROOT_INO, index, &name)?;
        i.change_seq = 0;
        self.put_inode(ino, &mut i)?;
        let mut root = self.inode(ROOT_INO)?;
        root.nlink = root.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
        self.put_inode(ROOT_INO, &mut root)?;
        Ok(Some(ino))
    }

    /// Directory `dir` has an index left for a new entry.
    fn takes_entries(&mut self, dir: u64) -> Result<bool> {
        Ok(self.inode(dir)?.next_index < u64::MAX)
    }

    /// Reconcile `DIR_HASH`, `DIR_INDEX`, `INODE_REF`/`INODE_EXTREF`, and
    /// directory `next_index` counters across all surviving directories after
    /// `--salvage`.
    ///
    /// Rebuilds missing directory twins from whichever side survived
    /// (`DIR_INDEX`, `DIR_HASH`, or the child's `INODE_REF`/`INODE_EXTREF`),
    /// drops dangling entries whose target inode is missing, raises each
    /// directory's `next_index` above its highest surviving index, and brings
    /// `INODE_REF`/`INODE_EXTREF` into 1-to-1 agreement with surviving entries.
    ///
    /// An inode whose item does not decode is not missing: entries that name it
    /// stay, and so do the entries in it, if it is a directory.
    #[inline(never)]
    pub(super) fn reconcile_salvaged_dirs(
        &mut self,
        id: u64,
        items: &[(Key, Vec<u8>)],
        inodes: &mut BTreeMap<u64, InodeItem>,
        unread: &BTreeSet<u64>,
        invalid_symlinks: &BTreeSet<u64>,
        (acts, lost): &mut (Vec<String>, Vec<String>),
    ) -> Result<()> {
        // 1. Gather surviving on-disk DIR_INDEX, DIR_HASH and INODE_REF/EXTREF items.
        let mut on_disk_index: BTreeMap<(u64, u64), Option<IndexTarget>> = BTreeMap::new();
        let mut on_disk_hash_keys: BTreeMap<u64, Vec<Key>> = BTreeMap::new();
        let mut on_disk_hash_cont: BTreeMap<(u64, u64), bool> = BTreeMap::new();
        let mut on_disk_hash_entries: Vec<(u64, u64, HashEntry)> = Vec::new();
        let mut hash_malformed_dirs: BTreeSet<u64> = BTreeSet::new();
        let mut ref_candidates: Vec<(u64, u64, u64, Vec<u8>)> = Vec::new();

        {
            let is_valid_dir = |dir: u64| inodes.get(&dir).is_some_and(|i| i.is_dir());
            // Without its type, which the inode item holds, an entry cannot
            // be rebuilt from a ref.
            let live_child = |child: u64| {
                child != ROOT_INO
                    && !invalid_symlinks.contains(&child)
                    && inodes.contains_key(&child)
            };
            for (k, v) in items {
                match k.ty {
                    T_DIR_INDEX if is_valid_dir(k.objectid) => {
                        let entry = but_no_mem(decode_index(v))?;
                        on_disk_index.insert((k.objectid, k.offset), entry);
                    }
                    T_DIR_HASH if is_valid_dir(k.objectid) => {
                        on_disk_hash_keys.entry(k.objectid).or_default().push(*k);
                        match but_no_mem(decode_hash(v))? {
                            Some((cont, list)) => {
                                on_disk_hash_cont.insert((k.objectid, k.offset), cont.goes_on());
                                for e in list {
                                    on_disk_hash_entries.push((k.objectid, k.offset, e));
                                }
                            }
                            None => {
                                hash_malformed_dirs.insert(k.objectid);
                            }
                        }
                    }
                    T_INODE_REF if live_child(k.objectid) => {
                        if let Some(list) = but_no_mem(decode_refs(v))? {
                            for (index, name) in list {
                                ref_candidates.push((k.offset, index, k.objectid, name));
                            }
                        }
                    }
                    T_INODE_EXTREF if live_child(k.objectid) => {
                        if let Some(list) = but_no_mem(decode_extrefs(v))? {
                            for (parent, index, name) in list {
                                ref_candidates.push((parent, index, k.objectid, name));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // 2. Merge surviving evidence into one consistent canonical entry set
        //    (priority: DIR_INDEX -> DIR_HASH -> INODE_REF/INODE_EXTREF).
        let mut canonical: BTreeMap<(u64, u64), (u64, u8, Vec<u8>)> = BTreeMap::new();
        let mut used_names: BTreeSet<(u64, Vec<u8>)> = BTreeSet::new();
        let mut dir_parent: BTreeMap<u64, u64> = BTreeMap::new();
        {
            let is_valid_dir = |dir: u64| inodes.get(&dir).is_some_and(|i| i.is_dir());
            // The type of a child that exists; `ty` is what its entry says.
            let live_child = |child: u64, ty: u8| -> Option<u8> {
                if child == ROOT_INO || invalid_symlinks.contains(&child) {
                    return None;
                }
                let item = inodes.get(&child).map(|i| file_type(i.mode));
                item.or_else(|| unread.contains(&child).then_some(ty))
            };
            let mut try_add = |dir: u64, index: u64, child: u64, ty: u8, name: Vec<u8>| -> bool {
                if !is_valid_dir(dir)
                    || index < FIRST_INDEX
                    || index == u64::MAX
                    || valid_name(&name).is_err()
                {
                    return false;
                }
                let Some(ty) = live_child(child, ty) else {
                    return false;
                };
                if canonical.contains_key(&(dir, index))
                    || used_names.contains(&(dir, name.clone()))
                {
                    return false;
                }
                if ty == file_type(S_IFDIR) {
                    if child == dir || dir_parent.contains_key(&child) {
                        return false;
                    }
                    let mut anc = dir;
                    while let Some(&p) = dir_parent.get(&anc) {
                        if p == child {
                            return false;
                        }
                        anc = p;
                    }
                    dir_parent.insert(child, dir);
                }
                used_names.insert((dir, name.clone()));
                canonical.insert((dir, index), (child, ty, name));
                true
            };

            for (&(dir, index), entry) in &on_disk_index {
                if let Some((child, ty, name)) = entry
                    && !try_add(dir, index, *child, *ty, name.clone())
                    && live_child(*child, *ty).is_none()
                {
                    acts.push(format!(
                        "subvolume {id}: removed dangling entry {name:?} in directory {dir} (inode {child} missing)"
                    ));
                }
            }

            let mut dangling_hash_logged: BTreeSet<(u64, u64, Vec<u8>)> = BTreeSet::new();
            for (dir, _, e) in &on_disk_hash_entries {
                if live_child(e.ino, e.ty).is_none() {
                    if !on_disk_index.contains_key(&(*dir, e.index))
                        && dangling_hash_logged.insert((*dir, e.ino, e.name.clone()))
                    {
                        acts.push(format!(
                            "subvolume {id}: removed dangling entry {:?} in directory {dir} (inode {} missing)",
                            e.name, e.ino
                        ));
                    }
                    continue;
                }
                if try_add(*dir, e.index, e.ino, e.ty, e.name.clone()) {
                    acts.push(format!(
                        "subvolume {id}: rebuilt missing DIR_INDEX entry {:?} (index {}) in directory {dir} from DIR_HASH",
                        e.name, e.index
                    ));
                }
            }

            for (dir, index, child, name) in &ref_candidates {
                if try_add(*dir, *index, *child, 0, name.clone()) {
                    acts.push(format!(
                        "subvolume {id}: rebuilt missing directory entry {name:?} (index {index}) in directory {dir} from inode ref"
                    ));
                }
            }
        }

        // What only a reference or a hash entry still says, and what finds no place: a line
        // for each name. (Step 3 has those of the index, and the caller tells which links
        // had lost their target.)
        let tells = |ino: &u64| inodes.contains_key(ino) && !invalid_symlinks.contains(ino);
        {
            let kept: BTreeSet<(u64, u64, &[u8])> = canonical
                .iter()
                .map(|(&(dir, _), (child, _, name))| (dir, *child, name.as_slice()))
                .collect();
            let index = on_disk_index.iter();
            let mut told: BTreeSet<(u64, u64, &[u8])> = index
                .filter_map(|(&(dir, _), e)| e.as_ref().map(|(c, _, n)| (dir, *c, n.as_slice())))
                .collect();
            let hashes = on_disk_hash_entries
                .iter()
                .filter(|(_, _, e)| tells(&e.ino))
                .map(|(dir, _, e)| (*dir, e.ino, e.name.as_slice()));
            let refs = ref_candidates.iter();
            let refs = refs.map(|(dir, _, child, name)| (*dir, *child, name.as_slice()));
            for of in hashes.chain(refs) {
                let (dir, child, name) = of;
                if unread.contains(&dir) || kept.contains(&of) || !told.insert(of) {
                    continue;
                }
                let name = String::from_utf8_lossy(name);
                let why = match inodes.get(&dir) {
                    None => "that directory is lost",
                    Some(i) if !i.is_dir() => "that is no directory",
                    Some(_) => "another one contradicts it",
                };
                lost.push(format!(
                    "subvolume {id}: the name {name:?} of inode {child} in directory {dir} is gone: {why}"
                ));
            }
        }

        // 3. Reconcile T_DIR_INDEX items with `canonical`.
        for (&(dir, index), entry) in &on_disk_index {
            if !canonical.contains_key(&(dir, index)) {
                self.store.delete(SV, &Key::new(dir, T_DIR_INDEX, index))?;
                match entry {
                    None => acts.push(format!(
                        "subvolume {id}: removed an entry in directory {dir} (index {index}) that cannot be read"
                    )),
                    Some((child, _, name)) if tells(child) => lost.push(format!(
                        "subvolume {id}: the name {name:?} of inode {child} in directory {dir} is gone: another one contradicts it"
                    )),
                    // (Said above.)
                    Some(_) => {}
                }
            }
        }
        for (&(dir, index), (child, ty, name)) in &canonical {
            let matches = on_disk_index.get(&(dir, index)).is_some_and(|opt| {
                opt.as_ref()
                    .is_some_and(|(c, t, n)| c == child && t == ty && n == name)
            });
            if !matches {
                self.store.insert(
                    SV,
                    Key::new(dir, T_DIR_INDEX, index),
                    &encode_index(*child, *ty, name),
                )?;
            }
        }

        // 4. Reconcile T_DIR_HASH items per surviving directory (only rewrite
        //    directories with missing, extra, mismatched, or broken-chain hash items).
        let valid_dirs: Vec<u64> = inodes
            .iter()
            .filter_map(|(&ino, item)| item.is_dir().then_some(ino))
            .collect();
        let mut hash_by_dir: BTreeMap<u64, Vec<(u64, &HashEntry)>> = BTreeMap::new();
        for (dir, off, e) in &on_disk_hash_entries {
            hash_by_dir.entry(*dir).or_default().push((*off, e));
        }
        let mut canon_by_dir: BTreeMap<u64, Vec<CanonEntry<'_>>> = BTreeMap::new();
        for (&(dir, index), (child, ty, name)) in &canonical {
            canon_by_dir
                .entry(dir)
                .or_default()
                .push((index, *child, *ty, name.as_slice()));
        }
        for dir in valid_dirs {
            let existing = hash_by_dir.get(&dir).map_or(&[][..], Vec::as_slice);
            let wanted = canon_by_dir.get(&dir).map_or(&[][..], Vec::as_slice);
            let mut hash_ok = !hash_malformed_dirs.contains(&dir) && existing.len() == wanted.len();
            if hash_ok {
                let mut seen_idx = BTreeSet::new();
                for &(off, e) in existing {
                    let h = self.name_hash(&e.name)?;
                    let on_chain = h <= off
                        && off - h < MAX_HASH_CHAIN
                        && (h..off).all(|x| on_disk_hash_cont.get(&(dir, x)) == Some(&true));
                    let matches = canonical
                        .get(&(dir, e.index))
                        .is_some_and(|(c, t, n)| *c == e.ino && *t == e.ty && *n == e.name);
                    if !on_chain || !matches || !seen_idx.insert(e.index) {
                        hash_ok = false;
                        break;
                    }
                }
            }
            if !hash_ok {
                if let Some(keys) = on_disk_hash_keys.get(&dir) {
                    for k in keys {
                        self.store.delete(SV, k)?;
                    }
                }
                for &(index, child, ty, name) in wanted {
                    self.insert_hash_entry(
                        dir,
                        HashEntry {
                            ino: child,
                            ty,
                            index,
                            name: name.to_vec(),
                        },
                    )?;
                }
                acts.push(format!(
                    "subvolume {id}: rebuilt DIR_HASH items for directory {dir} ({} entries)",
                    wanted.len()
                ));
            }
        }

        // 5. Raise each directory's `next_index` above its highest surviving index
        //    before `/lost+found` relinking allocates any new directory indices.
        let mut max_index: BTreeMap<u64, u64> = BTreeMap::new();
        for &(dir, index) in canonical.keys() {
            max_index
                .entry(dir)
                .and_modify(|m| *m = (*m).max(index))
                .or_insert(index);
        }
        for (&dir, &max_idx) in &max_index {
            let min_next = max_idx.checked_add(1).ok_or(NxfsError::Corrupted)?;
            if let Some(d) = inodes.get_mut(&dir)
                && d.next_index < min_next
            {
                acts.push(format!(
                    "subvolume {id}: directory {dir}: raised next_index {} -> {min_next}",
                    d.next_index
                ));
                d.next_index = min_next;
                self.put_inode(dir, d)?;
            }
        }

        // 6. Bring INODE_REF / INODE_EXTREF into exact 1-to-1 agreement with `canonical`.
        let live: Vec<(u64, u64, u64, Vec<u8>)> = canonical
            .into_iter()
            .map(|((dir, index), (child, _, name))| (dir, index, child, name))
            .collect();
        let live_refs: BTreeSet<(u64, u64, u64, Vec<u8>)> = live
            .iter()
            .map(|(dir, index, child, name)| (*child, *dir, *index, name.clone()))
            .collect();
        let mut present_refs: BTreeSet<(u64, u64, u64, Vec<u8>)> = BTreeSet::new();
        for (key, value) in items {
            if !inodes.contains_key(&key.objectid) {
                continue;
            }
            if key.ty == T_INODE_REF {
                if unread.contains(&key.offset) {
                    continue; // its entries stay as they are
                }
                let Some(refs) = but_no_mem(decode_refs(value))? else {
                    self.store.delete(SV, key)?;
                    continue;
                };
                let orig_len = refs.len();
                let kept: Vec<_> = refs
                    .into_iter()
                    .filter(|(idx, name)| {
                        let tuple = (key.objectid, key.offset, *idx, name.clone());
                        live_refs.contains(&tuple) && present_refs.insert(tuple)
                    })
                    .collect();
                if kept.len() != orig_len {
                    if kept.is_empty() {
                        self.store.delete(SV, key)?;
                    } else {
                        self.store.insert(SV, *key, &encode_refs(&kept))?;
                    }
                }
            } else if key.ty == T_INODE_EXTREF {
                let Some(refs) = but_no_mem(decode_extrefs(value))? else {
                    if unread.is_empty() {
                        self.store.delete(SV, key)?;
                    }
                    continue;
                };
                let orig_len = refs.len();
                let mut kept = Vec::new();
                for (parent, idx, name) in refs {
                    let keep = unread.contains(&parent)
                        || self.extref_hash(parent, &name)? == key.offset && {
                            let tuple = (key.objectid, parent, idx, name.clone());
                            live_refs.contains(&tuple) && present_refs.insert(tuple)
                        };
                    if keep {
                        kept.push((parent, idx, name));
                    }
                }
                if kept.len() != orig_len {
                    if kept.is_empty() {
                        self.store.delete(SV, key)?;
                    } else {
                        self.store.insert(SV, *key, &encode_extrefs(&kept))?;
                    }
                }
            }
        }
        for (dir, index, child, name) in &live {
            if inodes.contains_key(child)
                && !present_refs.contains(&(*child, *dir, *index, name.clone()))
            {
                self.add_ref(*child, *dir, *index, name)?;
                acts.push(format!(
                    "subvolume {id}: recreated missing inode ref for inode {child} in directory {dir}"
                ));
            }
        }
        Ok(())
    }
}
