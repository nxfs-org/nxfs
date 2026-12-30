// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    pub(crate) fn inode(&self, ino: u64) -> Result<InodeItem> {
        self.store
            .get_with_shared(SV, &Key::new(ino, T_INODE, 0), |v| {
                InodeItem::decode(v.ok_or(NxfsError::NotFound)?)
            })
    }

    /// Inode `r`, for a call that reads or changes what is in it.
    pub(super) fn checked(&self, r: InodeRef) -> Result<InodeItem> {
        self.named(r)?.understood()
    }

    /// Inode `r`, for a call that only looks at the inode.
    fn named(&self, r: InodeRef) -> Result<InodeItem> {
        match self.inode(r.ino) {
            Ok(i) if i.generation == r.generation => Ok(i),
            Ok(_) | Err(NxfsError::NotFound) => Err(NxfsError::Stale),
            Err(e) => Err(e),
        }
    }

    /// Store an inode change (bumps change_seq / last_txn).
    pub(crate) fn put_inode(&mut self, ino: u64, i: &mut InodeItem) -> Result<()> {
        // (`u64::MAX` is no valid value: at the end it stays.)
        i.change_seq = i.change_seq.saturating_add(1).min(u64::MAX - 1);
        i.last_txn = self.store.txn_gen();
        self.store
            .insert_over(SV, Key::new(ino, T_INODE, 0), &i.encode(), INODE_KNOWN)
    }

    pub(super) fn touch_dir(&mut self, ino: u64) -> Result<()> {
        let mut d = self.inode(ino)?;
        d.mtime = self.now;
        d.ctime = self.now;
        self.put_inode(ino, &mut d)
    }

    /// Whether the currently selected subvolume is an unlocked encrypted root.
    pub(crate) fn selected_is_encrypted(&self) -> bool {
        self.store.is_encrypted_tree(self.store.selected())
    }

    #[inline(never)]
    fn alloc_ino_enc(&mut self) -> Result<u64> {
        let key = Key::new(0, T_CRYPT_META, 0);
        let v = self.store.get(SV, &key)?.ok_or(NxfsError::Corrupted)?;
        let mut meta = CryptMetaItem::decode(&v)?;
        let ino = meta.next_ino;
        if ino >= crate::format::END_INODE {
            return Err(NxfsError::NoSpace);
        }
        meta.next_ino = ino + 1;
        self.refuse_used_ino(ino)?;
        self.store.insert(SV, key, &meta.encode_over(v)?)?;
        Ok(ino)
    }

    /// A damaged counter must not overwrite an existing inode, nor give a new
    /// one what is left of an old one: `Corrupted` if any item has number `ino`.
    /// One look at the last item of the subvolume is enough, as long as the
    /// counter only goes up from there.
    pub(super) fn refuse_used_ino(&mut self, ino: u64) -> Result<()> {
        if ino < FIRST_FREE_INO {
            return Err(NxfsError::Corrupted);
        }
        let sv = self.store.selected();
        if let Some(n) = self.ino_floor.get_mut(&sv)
            && *n <= ino
        {
            *n = ino + 1;
            return Ok(());
        }
        let last = self.store.seek_le(SV, &Key::MAX)?;
        if last.is_none_or(|(k, _)| k.objectid < ino) {
            self.ino_floor.insert(sv, ino + 1);
            return Ok(());
        }
        match self.has_items_from(ino, 0, 0)? {
            true => Err(NxfsError::Corrupted),
            false => Ok(()),
        }
    }

    pub(super) fn alloc_ino(&mut self) -> Result<u64> {
        let sv_id = self.store.selected();
        if self.store.is_encrypted_tree(sv_id) {
            return self.alloc_ino_enc();
        }
        let key = Key::new(sv_id, T_SUBVOL, 0);
        let v = self
            .store
            .get(ROOT_TREE, &key)?
            .ok_or(NxfsError::Corrupted)?;
        let mut sv = SubvolItem::decode(&v, sv_id, self.store.later())?;
        if sv.flags & SUBVOL_F_ENCRYPTED != 0 {
            return Err(NxfsError::Locked);
        }
        let ino = sv.next_ino;
        if ino >= crate::format::END_INODE {
            return Err(NxfsError::NoSpace);
        }
        sv.next_ino = ino + 1;
        self.refuse_used_ino(ino)?;
        self.store.insert(ROOT_TREE, key, &sv.encode_over(&v)?)?;
        Ok(ino)
    }

    /// The attributes of `r`: also if a later version has made it and this one cannot
    /// read what is in it. (All other calls say `NotSupported` then.)
    pub fn getattr(&mut self, r: InodeRef) -> Result<InodeItem> {
        self.named(r)
    }

    /// `getattr` through `&self` (shared readers).
    pub fn getattr_shared(&self, r: InodeRef) -> Result<InodeItem> {
        self.named(r)
    }

    /// `getattr_ino` through `&self` (shared readers).
    pub fn getattr_ino_shared(&self, ino: u64) -> Result<InodeItem> {
        self.inode(ino)
    }

    /// Attribute lookup from a bare inode number, without constructing and
    /// then re-checking an `InodeRef`.
    pub fn getattr_ino(&mut self, ino: u64) -> Result<InodeItem> {
        self.inode(ino)
    }

    /// The current reference of inode number `ino` in the selected
    /// subvolume (frontends that receive bare inode numbers; inode numbers
    /// are never reused, so this names one inode).
    pub fn inode_ref(&self, ino: u64) -> Result<InodeRef> {
        let i = self.inode(ino)?;
        Ok(InodeRef {
            ino,
            generation: i.generation,
        })
    }

    /// Owner of inodes created from now on (frontends set the calling
    /// user before create, mkdir, symlink and mknod; default root).
    pub fn set_creator(&mut self, uid: u32, gid: u32) {
        self.creator = (uid, gid);
    }

    /// The next writes come from a client that keeps file times itself and
    /// sends them when they change (a kernel with a write-back cache). It
    /// does not send a time that is equal to the one it got at creation, so
    /// such a write must leave the times of a new file alone. All other
    /// files get the time of the write, until the client sends its own.
    pub fn set_client_keeps_times(&mut self, on: bool) {
        self.client_keeps_times = on;
    }

    /// Run `f`, whose writes, `clone_range`, `fallocate`, truncates and
    /// attribute changes take `strip` from the file they change. The caller
    /// decides what applies (who asks, which file), the engine only does it.
    pub fn with_strip<T>(&mut self, strip: Strip, f: impl FnOnce(&mut Self) -> T) -> T {
        let outer = core::mem::replace(&mut self.strip, strip);
        let res = f(self);
        self.strip = outer;
        res
    }

    /// The times of a file that was just written.
    pub(super) fn stamp_write(&self, i: &mut InodeItem) {
        if self.client_keeps_times && i.mtime == i.crtime {
            return;
        }
        i.mtime = self.now;
        i.ctime = self.now;
    }

    /// The part of the space that ordinary changes always leave free. (They leave
    /// more where deletions could need it.)
    pub fn reserve_blocks(&self) -> u64 {
        self.store.committed.reserve_blocks
    }

    /// A bad block that a call has met since the last time this was asked: `None` when
    /// all of them were given out. Each one comes once. Which file it belongs to, `check`
    /// says.
    pub fn take_fault(&self) -> Option<crate::engine::store::Fault> {
        self.store.take_fault()
    }

    pub fn statfs(&self) -> (u64, u64, u64) {
        let total = self.store.capacity();
        (total, self.store.used_blocks(), self.store.generation())
    }
}
