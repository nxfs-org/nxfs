// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    #[inline(never)]
    fn write_long_symlink_enc(&mut self, ino: u64, tg: u64, target: &[u8]) -> Result<FileExtent> {
        let root = self.store.selected();
        let backref = self.store.data_backref(ino, 0);
        let (b, _) = self.store.alloc_data(1, None, backref)?;
        let (tag, crc) = {
            let blk = io(&mut self.io_block);
            blk.fill(0);
            blk[..target.len()].copy_from_slice(target);
            let res = (|| -> Result<([u8; TAG_LEN], u32)> {
                let tag = self.store.seal_data_block_for(root, b, tg, blk)?;
                let crc = crc32c(blk.as_ref());
                self.store.write_data(b, blk)?;
                Ok((tag, crc))
            })();
            blk.zeroize();
            res?
        };
        self.csum_insert(b, &[crc])?;
        self.store.tag_insert(root, b, &[tag])?;
        Ok(FileExtent::written(b, 1, tg))
    }

    /// `name`: `None` for a file without one (`create_unnamed`).
    fn make_node(
        &mut self,
        dir: InodeRef,
        name: Option<&[u8]>,
        mode: u32,
        target: Option<&[u8]>,
        rdev: u64,
    ) -> Result<(InodeRef, InodeItem)> {
        if let Some(name) = name {
            valid_name(name)?;
        }
        let mut cost = Cost::CREATE;
        if let Some(target) = target {
            cost = cost + Cost::items(1, 1);
            if target.len() > MAX_INLINE {
                cost = cost + Cost::written(1, 1);
            }
        }
        self.txn(Class::Adding, cost, |v| {
            let mut d = v.checked(dir)?;
            if !d.is_dir() {
                return Err(NxfsError::NotDir);
            }
            if d.nlink == 0 {
                return Err(NxfsError::NotFound);
            }
            let ino = v.alloc_ino()?;
            let tg = v.store.txn_gen();
            let is_dir = mode & S_IFMT == S_IFDIR;
            let inherit_sgid = d.mode & S_ISGID != 0;
            // Unix S_ISGID directory inheritance: child inodes take the parent's GID,
            // and child directories inherit S_ISGID without copying other special bits.
            let node_mode = if is_dir && inherit_sgid {
                mode | S_ISGID
            } else {
                mode
            };
            let mut i = InodeItem::new(tg, node_mode, if is_dir { 2 } else { 1 }, v.now);
            i.uid = v.creator.0;
            i.gid = if inherit_sgid { d.gid } else { v.creator.1 };
            i.rdev = rdev;
            let made = InodeRef {
                ino,
                generation: tg,
            };
            let Some(name) = name else {
                i.nlink = 0;
                i.change_seq = 0;
                v.put_inode(ino, &mut i)?;
                v.store.mark_set(v.store.selected(), ino)?;
                return Ok((made, i));
            };
            if v.locate_entry(dir.ino, name)?.is_some() {
                return Err(NxfsError::Exist);
            }
            let index = Self::take_index_item(&mut d)?;
            v.add_entry_at_index(dir.ino, name, ino, file_type(node_mode), index, false)?;
            v.add_ref(ino, dir.ino, index, name)?;
            if let Some(t) = target {
                let e = if t.len() <= MAX_INLINE {
                    FileExtent::inline(t.to_vec(), tg)
                } else if v.selected_is_encrypted() {
                    i.blocks = 1;
                    v.write_long_symlink_enc(ino, tg, t)?
                } else {
                    i.blocks = 1;
                    v.write_long_symlink_plain(ino, tg, t)?
                };
                v.insert_inline(Key::new(ino, T_EXTENT_DATA, 0), e)?;
                i.size = t.len() as u64;
            }
            i.change_seq = 0;
            v.put_inode(ino, &mut i)?;
            if is_dir {
                d.nlink = d.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
            }
            d.mtime = v.now;
            d.ctime = v.now;
            v.put_inode(dir.ino, &mut d)?;
            Ok((made, i))
        })
    }

    pub fn create(&mut self, dir: InodeRef, name: &[u8], perm: u32) -> Result<InodeRef> {
        self.make_node(dir, Some(name), S_IFREG | (perm & 0o7777), None, 0)
            .map(|(r, _)| r)
    }

    /// Create a regular file without a name (`O_TMPFILE` of Linux); it takes only its
    /// group from `dir`. It is like a deleted file that is still open: a mount after a
    /// crash deletes it, and so does the last `release`. The caller has to `open` it
    /// before any other call. `link_unnamed` gives it a name.
    pub fn create_unnamed(&mut self, dir: InodeRef, perm: u32) -> Result<InodeRef> {
        self.make_node(dir, None, S_IFREG | (perm & 0o7777), None, 0)
            .map(|(r, _)| r)
    }

    /// Create and open a regular file, returning the attributes already
    /// built by the creating transaction instead of reading them twice.
    pub fn create_open(
        &mut self,
        dir: InodeRef,
        name: &[u8],
        perm: u32,
    ) -> Result<(InodeRef, InodeItem)> {
        let (r, i) = self.make_node(dir, Some(name), S_IFREG | (perm & 0o7777), None, 0)?;
        self.open_item(r, &i)?;
        Ok((r, i))
    }

    pub fn mkdir(&mut self, dir: InodeRef, name: &[u8], perm: u32) -> Result<InodeRef> {
        self.make_node(dir, Some(name), S_IFDIR | (perm & 0o7777), None, 0)
            .map(|(r, _)| r)
    }

    pub fn symlink(&mut self, dir: InodeRef, name: &[u8], target: &[u8]) -> Result<InodeRef> {
        if target.is_empty() || target.len() > MAX_SYMLINK || target.contains(&0) {
            return Err(NxfsError::Invalid);
        }
        self.make_node(dir, Some(name), S_IFLNK | 0o777, Some(target), 0)
            .map(|(r, _)| r)
    }

    /// Create a device node, FIFO or socket (NAMESPACE.md 5): `mode` holds
    /// the file type and permissions; `rdev` (of device
    /// nodes) is in the 32-bit form of Linux (FORMAT 7.7).
    pub fn mknod(&mut self, dir: InodeRef, name: &[u8], mode: u32, rdev: u64) -> Result<InodeRef> {
        let ty = mode & S_IFMT;
        if !matches!(ty, S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK) {
            return Err(NxfsError::Invalid);
        }
        let rdev = match ty {
            S_IFCHR | S_IFBLK if rdev > u64::from(u32::MAX) => return Err(NxfsError::Invalid),
            S_IFCHR | S_IFBLK => rdev,
            _ => 0,
        };
        self.make_node(dir, Some(name), ty | (mode & 0o7777), None, rdev)
            .map(|(r, _)| r)
    }

    pub fn readlink(&mut self, r: InodeRef) -> Result<Vec<u8>> {
        self.readlink_shared(r)
    }

    /// `readlink` through `&self` (shared readers).
    pub fn readlink_shared(&self, r: InodeRef) -> Result<Vec<u8>> {
        let item = self.checked(r)?;
        if item.mode & S_IFMT != S_IFLNK {
            return Err(NxfsError::Invalid);
        }
        if item.size > MAX_SYMLINK as u64 {
            return Err(NxfsError::Corrupted);
        }
        let len = usize::try_from(item.size).map_err(|_| NxfsError::Corrupted)?;
        let mut out = try_vec_zeroed(len)?;
        self.readlink_into(r, &mut out)?;
        Ok(out)
    }

    /// Copy a symlink target into caller storage without materializing a
    /// block-sized temporary on extent-backed links (it borrows the I/O
    /// block). Through `&self`, so shared readers can use it.
    pub fn readlink_into(&self, r: InodeRef, out: &mut [u8]) -> Result<usize> {
        let i = self.checked(r)?;
        if i.mode & S_IFMT != S_IFLNK {
            return Err(NxfsError::Invalid);
        }
        if i.size > MAX_SYMLINK as u64 {
            return Err(NxfsError::Corrupted);
        }
        let len = usize::try_from(i.size).map_err(|_| NxfsError::Corrupted)?;
        if out.len() < len {
            return Err(NxfsError::Invalid);
        }
        let regular_block =
            self.store
                .get_with_shared(SV, &Key::new(r.ino, T_EXTENT_DATA, 0), |v| {
                    let v = v.ok_or(NxfsError::Corrupted)?;
                    let e = FileExtent::parse(v)?;
                    match e.kind {
                        EXT_INLINE if e.inline.len() == len => {
                            out[..len].copy_from_slice(e.inline);
                            Ok(false)
                        }
                        EXT_REGULAR
                            if e.disk_len == 1 && len > MAX_INLINE && len <= MAX_SYMLINK =>
                        {
                            Ok(true)
                        }
                        _ => Err(NxfsError::Corrupted),
                    }
                })?;
        if regular_block {
            let mut blk = self.try_take_io()?;
            let res = self.read_file_block_into(r.ino, 0, &mut blk);
            if res.is_ok() {
                out[..len].copy_from_slice(&blk[..len]);
            }
            if self.selected_is_encrypted() {
                blk.as_mut_slice().zeroize();
            }
            self.put_io(blk);
            res?;
        }
        Ok(len)
    }
}
