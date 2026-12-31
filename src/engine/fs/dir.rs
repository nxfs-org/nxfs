// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// A walk from a folder to the root. How deep folders are nested has no limit, so
/// it finds a circle by itself: each folder is compared with one before it, which
/// is taken anew after 1, 2, 4, 8... steps (Brent).
pub(crate) struct WayUp {
    before: u64,
    steps: u64,
    left: u64,
}

impl WayUp {
    pub(crate) fn from(dir: u64) -> Self {
        WayUp {
            before: dir,
            steps: 1,
            left: 1,
        }
    }

    /// The next folder. `Corrupted`: the walk was there before.
    pub(crate) fn goes_to(&mut self, dir: u64) -> Result<()> {
        if dir == self.before {
            return Err(NxfsError::Corrupted);
        }
        self.left -= 1;
        if self.left == 0 {
            self.steps = self.steps.saturating_mul(2);
            self.left = self.steps;
            self.before = dir;
        }
        Ok(())
    }
}

/// What is listed goes to programs, which trust it. (Repair looks at the items
/// itself.)
fn fit_to_list(ino: u64, name: &[u8]) -> Result<()> {
    if ino < ROOT_INO || valid_name(name).is_err() {
        return Err(NxfsError::Corrupted);
    }
    Ok(())
}

impl<D: BlockDevice> Volume<D> {
    pub(super) fn name_hash(&self, name: &[u8]) -> Result<u64> {
        Ok(siphash24(&self.store.dir_hash_key_for_selected()?, name) & self.hash_mask)
    }

    /// Narrow the name-hash mask (test builds: forces collision chains).
    #[cfg(any(test, feature = "test-internals"))]
    pub fn set_hash_mask_for_tests(&mut self, mask: u64) {
        self.hash_mask = mask & (u64::MAX >> 1);
    }

    /// Hash of (parent, name) keying INODE_EXTREF items.
    pub(crate) fn extref_hash(&self, parent: u64, name: &[u8]) -> Result<u64> {
        let mut buf = Vec::with_capacity(8 + name.len());
        buf.extend_from_slice(&parent.to_le_bytes());
        buf.extend_from_slice(name);
        Ok(siphash24(&self.store.dir_hash_key_for_selected()?, &buf) & self.hash_mask)
    }

    /// Walk the collision chain of `name` in `dir`, retaining the decoded
    /// item so a following removal does not read it again.
    pub(crate) fn locate_entry_full(
        &mut self,
        dir: u64,
        name: &[u8],
    ) -> Result<Option<LocatedEntry>> {
        let h = self.name_hash(name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(
                dir,
                T_DIR_HASH,
                h.checked_add(j).ok_or(NxfsError::Corrupted)?,
            );
            let Some(v) = self.store.get(SV, &k)? else {
                return Ok(None);
            };
            let (cont, mut list) = decode_hash(&v)?;
            if let Some(pos) = list.iter().position(|e| e.name == name) {
                return Ok(Some(LocatedEntry {
                    key: k,
                    entry: list.remove(pos),
                    cont,
                    list,
                }));
            }
            if !cont.goes_on() {
                return Ok(None);
            }
        }
        Err(NxfsError::Corrupted)
    }

    pub(crate) fn locate_entry(&self, dir: u64, name: &[u8]) -> Result<Option<(Key, HashEntry)>> {
        let h = self.name_hash(name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(
                dir,
                T_DIR_HASH,
                h.checked_add(j).ok_or(NxfsError::Corrupted)?,
            );
            let Some(v) = self.store.get_shared(SV, &k)? else {
                return Ok(None);
            };
            let (cont, list) = decode_hash(&v)?;
            if let Some(e) = list.into_iter().find(|e| e.name == name) {
                return Ok(Some((k, e)));
            }
            if !cont.goes_on() {
                return Ok(None);
            }
        }
        Err(NxfsError::Corrupted)
    }

    pub(super) fn find_entry_ino(&self, dir: u64, name: &[u8]) -> Result<Option<u64>> {
        let h = self.name_hash(name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(
                dir,
                T_DIR_HASH,
                h.checked_add(j).ok_or(NxfsError::Corrupted)?,
            );
            let step = self.store.get_with_shared(SV, &k, |v| match v {
                Some(v) => scan_hash_ino(v, name).map(Some),
                None => Ok(None),
            })?;
            let Some((cont, found)) = step else {
                return Ok(None);
            };
            if let Some(ino) = found {
                return Ok(Some(ino));
            }
            if !cont.goes_on() {
                return Ok(None);
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// Take the directory's next DIR_INDEX value (NAMESPACE.md §3: a
    /// monotonically increasing per-directory counter, never reused).
    fn take_index(&mut self, dir: u64) -> Result<u64> {
        let mut d = self.inode(dir)?;
        let index = Self::take_index_item(&mut d)?;
        self.put_inode(dir, &mut d)?;
        Ok(index)
    }

    pub(super) fn take_index_item(d: &mut InodeItem) -> Result<u64> {
        let index = d.next_index;
        if index < FIRST_INDEX {
            return Err(NxfsError::Corrupted);
        }
        d.next_index = index.checked_add(1).ok_or(NxfsError::NoSpace)?;
        Ok(index)
    }

    pub(crate) fn add_entry_to_inode(
        &mut self,
        d: &mut InodeItem,
        dir: u64,
        name: &[u8],
        ino: u64,
        ty: u8,
    ) -> Result<u64> {
        if self.locate_entry(dir, name)?.is_some() {
            return Err(NxfsError::Exist);
        }
        let index = Self::take_index_item(d)?;
        self.add_entry_at_index(dir, name, ino, ty, index, false)?;
        Ok(index)
    }

    pub(super) fn add_entry(&mut self, dir: u64, name: &[u8], ino: u64, ty: u8) -> Result<u64> {
        if self.locate_entry(dir, name)?.is_some() {
            return Err(NxfsError::Exist);
        }
        let index = self.take_index(dir)?;
        self.add_entry_at_index(dir, name, ino, ty, index, false)?;
        Ok(index)
    }

    pub(crate) fn insert_hash_entry(&mut self, dir: u64, entry: HashEntry) -> Result<()> {
        // First item of the chain from the name's hash with room; a full
        // item is marked continued and the next key is tried.
        let h = self.name_hash(&entry.name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(dir, T_DIR_HASH, h.checked_add(j).ok_or(NxfsError::NoSpace)?);
            let (cont, mut list) = match self.store.get(SV, &k)? {
                Some(v) => decode_hash(&v)?,
                None => (Chain::default(), Vec::new()),
            };
            list.push(entry.clone());
            let enc = encode_hash(cont, &list);
            if enc.len() <= super::super::node::MAX_ITEM {
                return self.store.insert(SV, k, &enc);
            }
            list.pop();
            if !cont.goes_on() {
                self.store
                    .insert(SV, k, &encode_hash(cont.going_on(), &list))?;
            }
        }
        Err(NxfsError::NoSpace)
    }

    /// `replace`: the entry takes the index item of its old name. Any other one
    /// is new: a damaged counter must not overwrite the entry of another file.
    pub(super) fn add_entry_at_index(
        &mut self,
        dir: u64,
        name: &[u8],
        ino: u64,
        ty: u8,
        index: u64,
        replace: bool,
    ) -> Result<()> {
        if index < FIRST_INDEX {
            return Err(NxfsError::Corrupted);
        }
        self.insert_hash_entry(
            dir,
            HashEntry {
                ino,
                ty,
                index,
                name: name.to_vec(),
            },
        )?;
        let k = Key::new(dir, T_DIR_INDEX, index);
        let val = encode_index(ino, ty, name);
        if replace {
            return self.store.insert(SV, k, &val);
        }
        self.store.insert_new(SV, k, &val)
    }

    pub(crate) fn remove_located_entry(
        &mut self,
        dir: u64,
        located: LocatedEntry,
    ) -> Result<HashEntry> {
        self.remove_located_entry_keep(dir, located, false)
    }

    /// Remove a located entry. With `keep_index` the DIR_INDEX item is left
    /// for the caller to overwrite at the same index (rename).
    pub(super) fn remove_located_entry_keep(
        &mut self,
        dir: u64,
        located: LocatedEntry,
        keep_index: bool,
    ) -> Result<HashEntry> {
        let LocatedEntry {
            key,
            entry: e,
            cont,
            list,
        } = located;
        if list.is_empty() && !cont.goes_on() {
            self.store.delete_existing(SV, &key)?;
        } else {
            // A continued item stays (possibly empty) so later chain
            // members remain reachable.
            self.store.insert(SV, key, &encode_hash(cont, &list))?;
        }
        if !keep_index {
            self.store
                .delete_existing(SV, &Key::new(dir, T_DIR_INDEX, e.index))?;
        }
        Ok(e)
    }

    /// Same-parent rename of a back reference: one read and one write when
    /// the name lives in the parent's INODE_REF item. The result is the
    /// item `remove_ref` then `add_ref` would produce (old name removed,
    /// new one appended); other cases take that path.
    pub(super) fn rename_ref(
        &mut self,
        ino: u64,
        parent: u64,
        old: &[u8],
        index: u64,
        new: &[u8],
    ) -> Result<()> {
        let k = Key::new(ino, T_INODE_REF, parent);
        if let Some(b) = self.store.get(SV, &k)? {
            let mut v = decode_refs(&b)?;
            if let Some(pos) = v.iter().position(|(_, n)| n == old) {
                v.remove(pos);
                v.push((index, new.to_vec()));
                let enc = encode_refs(&v);
                if enc.len() <= super::super::node::MAX_ITEM {
                    return self.store.insert(SV, k, &enc);
                }
            }
        }
        self.remove_ref(ino, parent, old)?;
        self.add_ref(ino, parent, index, new)
    }

    pub(crate) fn add_ref(&mut self, ino: u64, parent: u64, index: u64, name: &[u8]) -> Result<()> {
        let k = Key::new(ino, T_INODE_REF, parent);
        let mut v = match self.store.get(SV, &k)? {
            Some(b) => decode_refs(&b)?,
            None => Vec::new(),
        };
        v.push((index, name.to_vec()));
        let enc = encode_refs(&v);
        if enc.len() <= super::super::node::MAX_ITEM {
            return self.store.insert(SV, k, &enc);
        }
        // The parent's item is full: an extended ref keyed by (parent, name)
        // (G3), so hard links are bounded by nlink, not by one item.
        let xk = Key::new(ino, T_INODE_EXTREF, self.extref_hash(parent, name)?);
        let mut x = match self.store.get(SV, &xk)? {
            Some(b) => decode_extrefs(&b)?,
            None => Vec::new(),
        };
        x.push((parent, index, name.to_vec()));
        let enc = encode_extrefs(&x);
        if enc.len() > super::super::node::MAX_ITEM {
            return Err(NxfsError::TooManyLinks);
        }
        self.store.insert(SV, xk, &enc)
    }

    pub(crate) fn remove_ref(&mut self, ino: u64, parent: u64, name: &[u8]) -> Result<()> {
        let k = Key::new(ino, T_INODE_REF, parent);
        if let Some(b) = self.store.get(SV, &k)? {
            let mut v = decode_refs(&b)?;
            if let Some(pos) = v.iter().position(|(_, n)| n == name) {
                v.remove(pos);
                if v.is_empty() {
                    self.store.delete_existing(SV, &k)?;
                } else {
                    self.store.insert(SV, k, &encode_refs(&v))?;
                }
                return Ok(());
            }
        }
        let xk = Key::new(ino, T_INODE_EXTREF, self.extref_hash(parent, name)?);
        let mut x = decode_extrefs(&self.store.get(SV, &xk)?.ok_or(NxfsError::Corrupted)?)?;
        let pos = x
            .iter()
            .position(|(p, _, n)| *p == parent && n == name)
            .ok_or(NxfsError::Corrupted)?;
        x.remove(pos);
        if x.is_empty() {
            self.store.delete_existing(SV, &xk)?;
        } else {
            self.store.insert(SV, xk, &encode_extrefs(&x))?;
        }
        Ok(())
    }

    /// Whether directory `anc` is `dir` or one of its ancestors. A circle, which
    /// only damage can make, is an error and not an endless walk.
    pub(super) fn is_ancestor_or_self(&mut self, anc: u64, dir: u64) -> Result<bool> {
        let mut p = dir;
        let mut way = WayUp::from(dir);
        loop {
            if p == anc {
                return Ok(true);
            }
            if p == ROOT_INO {
                return Ok(false);
            }
            p = self.parent_ino(p)?;
            way.goes_to(p)?;
        }
    }

    /// RENAME_EXCHANGE (G4): atomically swap two existing names. Nothing is
    /// deleted, so this is an ordinary change.
    pub(super) fn exchange(
        &mut self,
        sdir: InodeRef,
        sname: &[u8],
        ddir: InodeRef,
        dname: &[u8],
    ) -> Result<()> {
        self.txn(Class::Adding, Cost::EXCHANGE, |v| {
            let mut sd = v.checked(sdir)?;
            let mut dd = if ddir == sdir { sd } else { v.checked(ddir)? };
            for i in [&sd, &dd] {
                if !i.is_dir() {
                    return Err(NxfsError::NotDir);
                }
                if i.nlink == 0 {
                    return Err(NxfsError::NotFound);
                }
            }
            let sl = v
                .locate_entry_full(sdir.ino, sname)?
                .ok_or(NxfsError::NotFound)?;
            let dl = v
                .locate_entry_full(ddir.ino, dname)?
                .ok_or(NxfsError::NotFound)?;
            let same_hash_item = sl.key == dl.key;
            let se_ino = sl.entry.ino;
            let de_ino = dl.entry.ino;
            if se_ino == de_ino {
                return Ok(()); // same inode (or same name): nothing to swap
            }
            let mut a = v.inode(se_ino)?;
            let mut b = v.inode(de_ino)?;
            let a_dir = a.is_dir();
            let b_dir = b.is_dir();
            if sdir.ino != ddir.ino
                && ((a_dir && v.is_ancestor_or_self(se_ino, ddir.ino)?)
                    || (b_dir && v.is_ancestor_or_self(de_ino, sdir.ino)?))
            {
                return Err(NxfsError::Invalid);
            }
            let se = v.remove_located_entry(sdir.ino, sl)?;
            let dl = if same_hash_item {
                v.locate_entry_full(ddir.ino, dname)?
                    .ok_or(NxfsError::Corrupted)?
            } else {
                dl
            };
            let de = v.remove_located_entry(ddir.ino, dl)?;
            v.remove_ref(se.ino, sdir.ino, sname)?;
            v.remove_ref(de.ino, ddir.ino, dname)?;
            if sdir.ino == ddir.ino {
                // Each name keeps its place in the directory: a listing that is
                // under way meets both names exactly once.
                v.add_entry_at_index(sdir.ino, sname, de.ino, de.ty, se.index, false)?;
                v.add_ref(de.ino, sdir.ino, se.index, sname)?;
                v.add_entry_at_index(ddir.ino, dname, se.ino, se.ty, de.index, false)?;
                v.add_ref(se.ino, ddir.ino, de.index, dname)?;
            } else {
                let i1 = v.add_entry_to_inode(&mut sd, sdir.ino, sname, de.ino, de.ty)?;
                v.add_ref(de.ino, sdir.ino, i1, sname)?;
                let i2 = v.add_entry_to_inode(&mut dd, ddir.ino, dname, se.ino, se.ty)?;
                v.add_ref(se.ino, ddir.ino, i2, dname)?;
            }
            if sdir.ino != ddir.ino && a_dir != b_dir {
                // The directory's ".." link moves with it.
                let (from, to) = if a_dir {
                    (sdir.ino, ddir.ino)
                } else {
                    (ddir.ino, sdir.ino)
                };
                if from == sdir.ino {
                    sd.nlink = sd.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
                } else {
                    dd.nlink = dd.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
                }
                if to == sdir.ino {
                    sd.nlink = sd.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
                } else {
                    dd.nlink = dd.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
                }
            }
            a.ctime = v.now;
            b.ctime = v.now;
            v.put_inode(se.ino, &mut a)?;
            v.put_inode(de.ino, &mut b)?;
            sd.mtime = v.now;
            sd.ctime = v.now;
            v.put_inode(sdir.ino, &mut sd)?;
            if ddir.ino != sdir.ino {
                dd.mtime = v.now;
                dd.ctime = v.now;
                v.put_inode(ddir.ino, &mut dd)?;
            }
            Ok(())
        })
    }

    /// Parent inode number of a directory (its single INODE_REF).
    pub(crate) fn parent_ino(&self, dir: u64) -> Result<u64> {
        let (lo, hi) = Key::all_of(dir, T_INODE_REF);
        let found = self.store.first_in_shared(SV, &lo, &hi)?;
        found.map(|(k, _)| k.offset).ok_or(NxfsError::Corrupted)
    }

    /// Parent of a directory, with the root directory as its own parent.
    pub fn parent_of(&mut self, dir: InodeRef) -> Result<InodeRef> {
        self.parent_of_shared(dir)
    }

    /// `parent_of` through `&self` (shared readers).
    pub fn parent_of_shared(&self, dir: InodeRef) -> Result<InodeRef> {
        let item = self.checked(dir)?;
        if !item.is_dir() {
            return Err(NxfsError::NotDir);
        }
        if item.nlink == 0 {
            return Err(NxfsError::NotFound); // removed, but still open
        }
        let ino = if dir.ino == ROOT_INO {
            ROOT_INO
        } else {
            self.parent_ino(dir.ino)?
        };
        self.inode_ref(ino)
    }

    /// Whether inode `ino` has an item from type `ty` and offset `offset` on.
    pub(super) fn has_items_from(&mut self, ino: u64, ty: u8, offset: u64) -> Result<bool> {
        let (lo, hi) = (Key::new(ino, ty, offset), Key::all_of(ino, u8::MAX).1);
        Ok(self.store.first_in(SV, &lo, &hi)?.is_some())
    }

    /// Folder `dir` has no entry, neither by hash nor by index (NAMESPACE 3): with only
    /// one of the two it is damaged, and what the entry leads to is still there.
    #[inline(never)]
    pub(crate) fn dir_is_empty(&mut self, dir: u64) -> Result<bool> {
        let mut at = Key::new(dir, T_DIR_HASH, 0);
        let end = Key::new(dir, T_DIR_INDEX + 1, 0);
        while let Some((k, v)) = self.store.first_in(SV, &at, &end)? {
            // (An empty item can stay, for those behind it that had the same hash.)
            if k.ty == T_DIR_INDEX || !decode_hash(&v)?.1.is_empty() {
                return Ok(false);
            }
            at = match k.offset.checked_add(1) {
                Some(next) => Key::new(dir, T_DIR_HASH, next),
                None => Key::new(dir, T_DIR_INDEX, 0),
            };
        }
        Ok(true)
    }

    pub fn lookup(&mut self, dir: InodeRef, name: &[u8]) -> Result<InodeRef> {
        self.lookup_shared(dir, name)
    }

    /// `lookup` through `&self` (shared readers).
    pub fn lookup_shared(&self, dir: InodeRef, name: &[u8]) -> Result<InodeRef> {
        let d = self.checked(dir)?;
        if !d.is_dir() {
            return Err(NxfsError::NotDir);
        }
        valid_name(name)?;
        let ino = self
            .find_entry_ino(dir.ino, name)?
            .ok_or(NxfsError::NotFound)?;
        let i = self.inode(ino).map_err(|e| {
            if e == NxfsError::NotFound {
                NxfsError::Corrupted
            } else {
                e
            }
        })?;
        Ok(InodeRef {
            ino,
            generation: i.generation,
        })
    }

    /// Entries with index >= `cookie` (cookies 0 and 1 are "." and "..",
    /// which the frontend synthesizes).
    pub fn readdir(&mut self, dir: InodeRef, cookie: u64, limit: usize) -> Result<Vec<DirEntry>> {
        let (out, due) = self.readdir_shared(dir, cookie, limit, self.now)?;
        if due {
            let _ = self.touch_atime(dir, true)?;
        }
        Ok(out)
    }

    /// `readdir` through `&self` (shared readers); also returns whether the
    /// directory's atime is due (`update_atime`).
    pub fn readdir_shared(
        &self,
        dir: InodeRef,
        cookie: u64,
        limit: usize,
        now: (u64, u32),
    ) -> Result<(Vec<DirEntry>, bool)> {
        let d = self.checked(dir)?;
        if !d.is_dir() {
            return Err(NxfsError::NotDir);
        }
        let lo = Key::new(dir.ino, T_DIR_INDEX, cookie.max(FIRST_INDEX));
        let hi = Key::new(dir.ino, T_DIR_INDEX + 1, 0);
        let mut out = Vec::new();
        for (k, v) in self.store.range_shared(SV, lo, hi, limit)? {
            let (ino, ty, name) = decode_index(&v)?;
            fit_to_list(ino, &name)?;
            out.push(DirEntry {
                name,
                ino,
                ty,
                next: k.offset.checked_add(1).ok_or(NxfsError::Corrupted)?,
            });
        }
        Ok((
            out,
            cookie <= FIRST_INDEX && self.atime_due(dir, true, now)?,
        ))
    }

    /// Borrowed directory entries. The visitor returns `false` to stop
    /// early, avoiding the owned batch and name allocations of `readdir`.
    pub fn readdir_visit(
        &mut self,
        dir: InodeRef,
        cookie: u64,
        limit: usize,
        visit: impl FnMut(DirEntryRef<'_>) -> Result<bool>,
    ) -> Result<()> {
        if self.readdir_visit_shared(dir, cookie, limit, self.now, visit)? {
            let _ = self.touch_atime(dir, true)?;
        }
        Ok(())
    }

    /// `readdir_visit` through `&self` (shared readers); returns whether
    /// the directory's atime is due (a listing from the start).
    pub fn readdir_visit_shared(
        &self,
        dir: InodeRef,
        cookie: u64,
        limit: usize,
        now: (u64, u32),
        mut visit: impl FnMut(DirEntryRef<'_>) -> Result<bool>,
    ) -> Result<bool> {
        let d = self.checked(dir)?;
        if !d.is_dir() {
            return Err(NxfsError::NotDir);
        }
        let lo = Key::new(dir.ino, T_DIR_INDEX, cookie.max(FIRST_INDEX));
        let hi = Key::new(dir.ino, T_DIR_INDEX + 1, 0);
        self.store.range_visit_shared(SV, lo, hi, limit, |k, v| {
            let (ino, ty, name) = decode_index_ref(v)?;
            fit_to_list(ino, name)?;
            visit(DirEntryRef {
                name,
                ino,
                ty,
                next: k.offset.checked_add(1).ok_or(NxfsError::Corrupted)?,
            })
        })?;
        Ok(cookie <= FIRST_INDEX && self.atime_due(dir, true, now)?)
    }

    #[inline(never)]
    pub(super) fn write_long_symlink_plain(
        &mut self,
        ino: u64,
        tg: u64,
        target: &[u8],
    ) -> Result<FileExtent> {
        // Longer targets live in one checksummed data block.
        let backref = BackRef::Data {
            subvol: self.store.selected(),
            ino,
            offset: 0,
        };
        let (b, _) = self.store.alloc_data(1, None, backref)?;
        let crc = {
            let blk = io(&mut self.io_block);
            blk.fill(0);
            blk[..target.len()].copy_from_slice(target);
            self.store.write_data(b, blk)?;
            crc32c(blk.as_ref())
        };
        self.csum_insert(b, &[crc])?;
        Ok(FileExtent::written(b, 1, tg))
    }
}
