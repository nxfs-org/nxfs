// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    pub fn link(&mut self, r: InodeRef, dir: InodeRef, name: &[u8]) -> Result<()> {
        self.add_link(r, dir, name, false)
    }

    /// `link` that also gives a name to an open file without one: made by
    /// `create_unnamed`, or deleted. (Only the caller knows which it is.)
    pub fn link_unnamed(&mut self, r: InodeRef, dir: InodeRef, name: &[u8]) -> Result<()> {
        self.add_link(r, dir, name, true)
    }

    fn add_link(&mut self, r: InodeRef, dir: InodeRef, name: &[u8], unnamed: bool) -> Result<()> {
        valid_name(name)?;
        // (The inode, its mark, and the flag for marks.)
        let more = Cost::items(if unnamed { 2 } else { 0 }, 0);
        self.txn(Class::Adding, Cost::LINK + more, |v| {
            let mut i = v.checked(r)?;
            if i.is_dir() {
                return Err(NxfsError::PermissionDenied);
            }
            if i.nlink == 0 {
                if !unnamed || !v.open.contains_key(&r.ino) {
                    return Err(NxfsError::NotFound);
                }
                // From now on the mark means what a truncate has left behind the end. (What
                // is preallocated there came after it: `fallocate` frees a tail first. Only a
                // truncate that had more to free than one step may, all of it preallocated,
                // leaves some of that: it stays with the file, as after KEEP_SIZE.)
                if v.tail_items(r.ino, &i, u64::MAX)? == 0 {
                    v.store.mark_clear(v.store.selected(), r.ino)?;
                }
            }
            let mut d = v.checked(dir)?;
            if !d.is_dir() {
                return Err(NxfsError::NotDir);
            }
            if d.nlink == 0 {
                return Err(NxfsError::NotFound); // removed, still open
            }
            i.nlink = i.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
            let index = v.add_entry_to_inode(&mut d, dir.ino, name, r.ino, file_type(i.mode))?;
            v.add_ref(r.ino, dir.ino, index, name)?;
            i.ctime = v.now;
            v.put_inode(r.ino, &mut i)?;
            d.mtime = v.now;
            d.ctime = v.now;
            v.put_inode(dir.ino, &mut d)
        })
    }

    /// Drop one link of a non-directory `ino` (entry already removed);
    /// returns true when it became an orphan.
    fn drop_link(&mut self, ino: u64, parent: u64, name: &[u8]) -> Result<bool> {
        self.remove_ref(ino, parent, name)?;
        let mut i = self.inode(ino)?;
        self.drop_link_item(ino, &mut i, true)
    }

    /// The items that removing the name `located` changes.
    fn keys_of_name(&self, dir: u64, name: &[u8], located: &LocatedEntry) -> Result<[Key; 6]> {
        let ino = located.entry.ino;
        Ok([
            inode_key(dir),
            located.key,
            Key::new(dir, T_DIR_INDEX, located.entry.index),
            inode_key(ino),
            Key::new(ino, T_INODE_REF, dir),
            Key::new(ino, T_INODE_EXTREF, self.extref_hash(dir, name)?),
        ])
    }

    /// `by_item`: how a deleted file is marked (`may_remove`).
    fn drop_link_item(&mut self, ino: u64, i: &mut InodeItem, by_item: bool) -> Result<bool> {
        i.nlink = i.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
        i.ctime = self.now;
        let orphan = i.nlink == 0;
        if orphan {
            self.mark_removed(ino, by_item)?;
        }
        self.put_inode(ino, i)?;
        Ok(orphan)
    }

    /// Remove an empty directory inode (entry already removed). Returns
    /// true if it became an orphan that `reclaim_after_commit` must reclaim:
    /// an open directory survives until its last release,
    /// and a closed one that still holds other items (extended attributes,
    /// an empty continued hash item) goes the same way, so those items and
    /// an xattr value's blocks are reclaimed with it. A
    /// closed directory holding only its inode item is deleted at once.
    fn drop_dir(&mut self, ino: u64, parent: u64, name: &[u8]) -> Result<bool> {
        if !self.dir_is_empty(ino)? {
            return Err(NxfsError::NotEmp);
        }
        self.remove_ref(ino, parent, name)?;
        let others = self.has_items_from(ino, T_INODE, 1)?;
        let orphan = others || self.open.contains_key(&ino);
        if orphan {
            // nlink 0 plus a durable orphan item: reclaimed on the last
            // release, after the commit (closed), by `reclaim(budget)` or at
            // mount.
            let mut d = self.inode(ino)?;
            d.nlink = 0;
            d.ctime = self.now;
            self.put_inode(ino, &mut d)?;
            self.store.mark_set(self.store.selected(), ino)?;
        } else {
            self.store.delete(SV, &Key::new(ino, T_INODE, 0))?;
        }
        let mut p = self.inode(parent)?;
        p.nlink = p.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
        self.put_inode(parent, &mut p)?;
        Ok(orphan)
    }

    pub fn unlink(&mut self, dir: InodeRef, name: &[u8]) -> Result<()> {
        valid_name(name)?;
        // Unless a snapshot shares its items, removing a name never fails for
        // lack of space. It is one atomic transaction either way.
        let orphan = self.removing(Cost::UNLINK, |v| {
            let mut d = v.checked(dir)?;
            if !d.is_dir() {
                return Err(NxfsError::NotDir);
            }
            let located = v
                .locate_entry_full(dir.ino, name)?
                .ok_or(NxfsError::NotFound)?;
            let ino = located.entry.ino;
            let mut i = v.inode(ino)?;
            if i.is_dir() {
                return Err(NxfsError::IsDir);
            }
            let keys = v.keys_of_name(dir.ino, name, &located)?;
            let by_item = if i.nlink > 1 {
                v.may_remove_all(&keys, &Cost::UNLINK)?
            } else {
                let open = v.open.contains_key(&ino);
                v.may_remove(ino, open, &keys, &Cost::UNLINK)?
            };
            let e = v.remove_located_entry(dir.ino, located)?;
            v.remove_ref(e.ino, dir.ino, name)?;
            let o = v.drop_link_item(e.ino, &mut i, by_item)?;
            d.mtime = v.now;
            d.ctime = v.now;
            v.put_inode(dir.ino, &mut d)?;
            Ok(o.then_some(e.ino))
        })?;
        if let Some(ino) = orphan {
            self.reclaim_after_commit(ino);
        }
        Ok(())
    }

    pub fn rmdir(&mut self, dir: InodeRef, name: &[u8]) -> Result<()> {
        valid_name(name)?;
        let orphan = self.removing(Cost::UNLINK, |v| {
            let mut parent = v.checked(dir)?;
            if !parent.is_dir() {
                return Err(NxfsError::NotDir);
            }
            let located = v
                .locate_entry_full(dir.ino, name)?
                .ok_or(NxfsError::NotFound)?;
            let ino = located.entry.ino;
            let mut child = v.inode(ino)?;
            if !child.is_dir() {
                return Err(NxfsError::NotDir);
            }
            if !v.dir_is_empty(ino)? {
                return Err(NxfsError::NotEmp);
            }
            let keys = v.keys_of_name(dir.ino, name, &located)?;
            let open = v.open.contains_key(&ino);
            // (An empty folder can still have attributes, and empty items of names.)
            let more = v.has_items_from(ino, T_DIR_HASH, 0)?;
            let by_item = if !open && !more {
                v.may_remove_all(&keys, &Cost::UNLINK)?
            } else {
                v.may_remove(ino, open, &keys, &Cost::UNLINK)?
            };
            let e = v.remove_located_entry(dir.ino, located)?;
            v.remove_ref(e.ino, dir.ino, name)?;
            let others = v.has_items_from(e.ino, T_INODE, 1)?;
            let orphan = others || open;
            if orphan {
                child.nlink = 0;
                child.ctime = v.now;
                v.put_inode(e.ino, &mut child)?;
                v.mark_removed(e.ino, by_item)?;
            } else {
                v.store.delete_existing(SV, &Key::new(e.ino, T_INODE, 0))?;
            }
            parent.nlink = parent.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
            parent.mtime = v.now;
            parent.ctime = v.now;
            v.put_inode(dir.ino, &mut parent)?;
            Ok(orphan.then_some(e.ino))
        })?;
        if let Some(ino) = orphan {
            self.reclaim_after_commit(ino);
        }
        Ok(())
    }

    pub fn rename(
        &mut self,
        sdir: InodeRef,
        sname: &[u8],
        ddir: InodeRef,
        dname: &[u8],
        flags: u32,
    ) -> Result<()> {
        self.rename_made(sdir, sname, ddir, dname, flags)
            .map(|_| ())
    }

    /// `rename`, which returns what `RENAME_WHITEOUT` has made in the place of the source.
    pub fn rename_made(
        &mut self,
        sdir: InodeRef,
        sname: &[u8],
        ddir: InodeRef,
        dname: &[u8],
        flags: u32,
    ) -> Result<Option<InodeRef>> {
        valid_name(sname)?;
        valid_name(dname)?;
        if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0
            || flags & RENAME_EXCHANGE != 0 && flags != RENAME_EXCHANGE
        {
            return Err(NxfsError::Invalid);
        }
        if flags & RENAME_EXCHANGE != 0 {
            return self.exchange(sdir, sname, ddir, dname).map(|()| None);
        }
        let whiteout = flags & RENAME_WHITEOUT != 0;
        let (class, cost) = match whiteout {
            true => (Class::Adding, Cost::RENAME + Cost::CREATE),
            false => (Class::Giving, Cost::RENAME),
        };
        let target = self.locate_entry_full(ddir.ino, dname)?;
        let (orphan, made) = self.txn(class, cost, move |v| {
            for d in [sdir, ddir] {
                let i = v.checked(d)?;
                if !i.is_dir() {
                    return Err(NxfsError::NotDir);
                }
                if i.nlink == 0 {
                    return Err(NxfsError::NotFound);
                }
            }
            let source = v
                .locate_entry_full(sdir.ino, sname)?
                .ok_or(NxfsError::NotFound)?;
            let source_ino = source.entry.ino;
            let mut src = v.inode(source_ino)?;
            let same_hash_item = target
                .as_ref()
                .is_some_and(|target| target.key == source.key);
            let de = target;
            // NOREPLACE fails on any existing target, itself included
            // (renameat2: EEXIST).
            if de.is_some() && flags & RENAME_NOREPLACE != 0 {
                return Err(NxfsError::Exist);
            }
            if sdir.ino == ddir.ino && sname == dname {
                return Ok((None, None));
            }
            if src.is_dir()
                && sdir.ino != ddir.ino
                && v.is_ancestor_or_self(source_ino, ddir.ino)?
            {
                return Err(NxfsError::Invalid); // a directory under itself
            }
            let mut orphan = None;
            let mut place = None;
            if let Some(target) = de {
                let de_ino = target.entry.ino;
                if de_ino == source_ino {
                    return Ok((None, None)); // same inode: POSIX no-op
                }
                let dst = v.inode(de_ino)?;
                match (src.is_dir(), dst.is_dir()) {
                    (true, false) => return Err(NxfsError::NotDir),
                    (false, true) => return Err(NxfsError::IsDir),
                    _ => {}
                }
                // The name keeps its place in the directory: a listing that is
                // under way meets it exactly once, before or after the call.
                let de = v.remove_located_entry_keep(ddir.ino, target, true)?;
                place = Some(de.index);
                if dst.is_dir() {
                    if v.drop_dir(de.ino, ddir.ino, dname)? {
                        orphan = Some(de.ino);
                    }
                } else if v.drop_link(de.ino, ddir.ino, dname)? {
                    orphan = Some(de.ino);
                }
            }
            let source = if same_hash_item {
                v.locate_entry_full(sdir.ino, sname)?
                    .ok_or(NxfsError::Corrupted)?
            } else {
                source
            };
            let same_dir = sdir.ino == ddir.ino;
            // Without a target, a rename inside one directory keeps the place of
            // the source: a listing never meets the file again at the end.
            // (A whiteout takes that place, as it has the name.)
            let keep = same_dir && place.is_none() && !whiteout;
            let se = v.remove_located_entry_keep(sdir.ino, source, keep || whiteout)?;
            if keep {
                place = Some(se.index);
            }
            let index = match place {
                Some(index) => {
                    v.add_entry_at_index(ddir.ino, dname, se.ino, se.ty, index, true)?;
                    index
                }
                None => v.add_entry(ddir.ino, dname, se.ino, se.ty)?,
            };
            if same_dir {
                v.rename_ref(se.ino, sdir.ino, sname, index, dname)?;
            } else {
                v.remove_ref(se.ino, sdir.ino, sname)?;
                v.add_ref(se.ino, ddir.ino, index, dname)?;
            }
            src.ctime = v.now;
            v.put_inode(se.ino, &mut src)?;
            let made = match whiteout {
                true => Some(v.add_whiteout(sdir.ino, sname, se.index)?),
                false => None,
            };
            if src.is_dir() && sdir.ino != ddir.ino {
                let mut a = v.inode(sdir.ino)?;
                a.nlink = a.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
                v.put_inode(sdir.ino, &mut a)?;
                let mut b = v.inode(ddir.ino)?;
                b.nlink = b.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
                v.put_inode(ddir.ino, &mut b)?;
            }
            v.touch_dir(sdir.ino)?;
            if ddir.ino != sdir.ino {
                v.touch_dir(ddir.ino)?;
            }
            Ok((orphan, made))
        })?;
        if let Some(ino) = orphan {
            self.reclaim_after_commit(ino);
        }
        Ok(made)
    }

    /// What overlayfs leaves for a name that its lower layer still has: a character
    /// device 0/0, at the place `index` that the name had.
    fn add_whiteout(&mut self, dir: u64, name: &[u8], index: u64) -> Result<InodeRef> {
        let d = self.inode(dir)?;
        let ino = self.alloc_ino()?;
        let generation = self.store.txn_gen();
        let mut i = InodeItem::new(generation, S_IFCHR, 1, self.now);
        i.uid = self.creator.0;
        i.gid = match d.mode & S_ISGID != 0 {
            true => d.gid,
            false => self.creator.1,
        };
        self.add_entry_at_index(dir, name, ino, file_type(S_IFCHR), index, true)?;
        self.add_ref(ino, dir, index, name)?;
        i.change_seq = 0;
        self.put_inode(ino, &mut i)?;
        Ok(InodeRef { ino, generation })
    }
}
