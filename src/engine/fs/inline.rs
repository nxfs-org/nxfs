// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::super::node::{TreeSort, make_room};
use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Whether the volume has the `lz4` incompat feature enabled.
    pub fn has_lz4_feature(&self) -> bool {
        self.store
            .committed
            .incompat
            .has(crate::format::registry::LZ4_FEATURE.bit)
    }

    /// Whether session-wide LZ4 compression for new writes is enabled.
    pub fn compress_enabled(&self) -> bool {
        self.compress
    }

    /// Enable or disable session-wide LZ4 compression for new writes
    /// (`MountOptions::compress`). Turning it on requires the volume's `lz4`
    /// feature and, in an encrypted subvolume, `CRYPT_FLAG_LZ4`.
    pub fn set_compress(&mut self, on: bool) -> Result<()> {
        if on
            && (!self.has_lz4_feature()
                || (self.selected_is_encrypted() && !self.store.allow_lz4_for_selected()))
        {
            return Err(NxfsError::NotSupported);
        }
        self.compress = on;
        Ok(())
    }

    /// New data of this inode is compressed: the inode has the flag or session
    /// compression is enabled (with the volume's `lz4` feature present), the
    /// subvolume is not a basic one (FORMAT 9), and an encrypted one allows it.
    pub(super) fn compress_on(&self, i: &InodeItem) -> bool {
        let wanted = i.flags & INODE_COMPRESS != 0 || (self.compress && self.has_lz4_feature());
        wanted
            && !self.sv_basic
            && (!self.selected_is_encrypted() || self.store.allow_lz4_for_selected())
    }

    /// Enable or disable LZ4 compression of a regular file's future writes
    /// (existing data is not rewritten). The feature `lz4` is set by the commit with
    /// the first compressed extent. `NotSupported` in an encrypted subvolume that
    /// was made without compression. In a basic subvolume the flag is kept, and has its
    /// effect when the subvolume is no longer basic (FORMAT 9).
    pub fn set_compression(&mut self, r: InodeRef, on: bool) -> Result<()> {
        let (set, clear) = if on {
            (INODE_COMPRESS, 0)
        } else {
            (0, INODE_COMPRESS)
        };
        self.set_file_flags(r, set, clear)
    }

    /// Set and clear some of `INODE_COMPRESS` (see `set_compression`), `INODE_IMMUTABLE`
    /// and `INODE_APPEND` (a regular file or a directory), in one step.
    pub fn set_file_flags(&mut self, r: InodeRef, set: u64, clear: u64) -> Result<()> {
        let all = set | clear;
        if set & clear != 0 || all & !(INODE_COMPRESS | INODE_IMMUTABLE | INODE_APPEND) != 0 {
            return Err(NxfsError::Invalid);
        }
        if set & INODE_COMPRESS != 0
            && self.selected_is_encrypted()
            && !self.store.allow_lz4_for_selected()
        {
            return Err(NxfsError::NotSupported);
        }
        self.in_place(Class::Adding, Cost::INODE, Cost::INODE, |v| {
            let mut i = v.checked(r)?;
            match i.mode & S_IFMT {
                S_IFREG => {}
                S_IFDIR if all & INODE_COMPRESS == 0 => {}
                _ => return Err(NxfsError::Invalid),
            }
            if v.store.class() == Class::Freeing
                && !v.may_change_with_last(&[inode_key(r.ino)], &Cost::INODE)?
            {
                return Err(NxfsError::NoSpace);
            }
            i.flags = i.flags & !clear | set;
            i.ctime = v.now;
            v.put_inode(r.ino, &mut i)
        })
    }

    /// Small regular files get their data into the tree in this session. (Every
    /// version reads such files: this is no feature.)
    pub(crate) fn inline_on(&self) -> bool {
        self.inline
    }

    /// Whether a change of file `ino` can meet data inside its items, or put some
    /// there. (What is wrong with the item is for the change to say.)
    pub(crate) fn can_be_inline(&self, ino: u64) -> bool {
        self.inline_on() || !matches!(self.inline_data(ino), Ok(None))
    }

    /// See `MountOptions::inline_data`.
    pub fn set_inline(&mut self, on: bool) {
        self.inline = on;
    }

    /// The item with the inline data of a regular file: its only extent item, at
    /// offset 0 (NAMESPACE 2).
    pub(super) fn inline_data(&self, ino: u64) -> Result<Option<FileExtent>> {
        let key = Key::new(ino, T_EXTENT_DATA, 0);
        self.store.get_with_shared(SV, &key, |v| {
            let e = v.map(FileExtent::decode).transpose()?;
            Ok(e.filter(|e| e.kind == EXT_INLINE))
        })
    }

    /// Store `bytes` as the file's inline data (none when empty), in place of
    /// what it has in `old`.
    fn put_inline(&mut self, ino: u64, bytes: Vec<u8>, old: Option<FileExtent>) -> Result<()> {
        let k = Key::new(ino, T_EXTENT_DATA, 0);
        let mut e = FileExtent::inline(bytes, self.store.txn_gen());
        if let Some(old) = old {
            e.kept = old.kept;
            self.store.delete_existing(SV, &k)?;
        }
        if e.inline.is_empty() {
            return Ok(());
        }
        self.insert_inline(k, e)
    }

    /// Insert an extent item that can have file data in it, and forget it.
    pub(super) fn insert_inline(&mut self, k: Key, e: FileExtent) -> Result<()> {
        let mut item = e.encode();
        drop(e);
        let r = self.store.insert(SV, k, &item);
        self.wipe_secret(&mut item);
        r
    }

    /// Overwrite what is no longer needed, if it is from an encrypted subvolume.
    #[inline]
    pub(super) fn wipe_secret(&self, bytes: &mut Vec<u8>) {
        if self.selected_is_encrypted() {
            bytes.zeroize();
        }
    }

    /// Change the length of inline data; new bytes are zero.
    fn resize_inline(&self, bytes: &mut Vec<u8>, len: usize) {
        if self.selected_is_encrypted() {
            make_room(bytes, len.saturating_sub(bytes.len()), TreeSort::Encrypted);
        }
        bytes.resize(len, 0);
    }

    /// Move a file's inline data into a regular one-block extent, before
    /// any change that works on block mappings (block extents and an inline
    /// item never coexist).
    #[inline(never)]
    pub(crate) fn uninline(&mut self, ino: u64, i: &mut InodeItem) -> Result<()> {
        let Some(FileExtent {
            inline: bytes,
            kept,
            ..
        }) = self.inline_data(ino)?
        else {
            return Ok(());
        };
        if self.selected_is_encrypted() {
            return self.uninline_enc(ino, i, bytes, kept);
        }
        let k = Key::new(ino, T_EXTENT_DATA, 0);
        self.store.delete(SV, &k)?;
        let backref = BackRef::Data {
            subvol: self.store.selected(),
            ino,
            offset: 0,
        };
        let (nb, _) = self.store.alloc_data(1, None, backref)?;
        let crc = {
            let b = io(&mut self.io_block);
            b.fill(0);
            b[..bytes.len()].copy_from_slice(&bytes);
            self.store.write_data(nb, b)?;
            crc32c(b.as_ref())
        };
        self.csum_insert(nb, &[crc])?;
        let e = FileExtent {
            kept,
            ..FileExtent::written(nb, 1, self.store.txn_gen())
        };
        self.store.insert(SV, k, &e.encode())?;
        i.blocks = i.blocks.checked_add(1).ok_or(NxfsError::Corrupted)?;
        Ok(())
    }

    #[inline(never)]
    fn uninline_enc(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        bytes: InlineData,
        kept: KeptExtent,
    ) -> Result<()> {
        let k = Key::new(ino, T_EXTENT_DATA, 0);
        self.store.delete(SV, &k)?;
        let root = self.store.selected();
        let tg = self.store.txn_gen();
        let backref = self.store.data_backref(ino, 0);
        let (nb, _) = self.store.alloc_data(1, None, backref)?;
        let mut b = try_boxed_zero_block()?;
        b[..bytes.len()].copy_from_slice(&bytes);
        drop(bytes);
        let tag = self.store.seal_data_block_for(root, nb, tg, &mut b)?;
        let crc = crc32c(b.as_ref());
        self.store.write_data(nb, &b)?;
        self.csum_insert(nb, &[crc])?;
        self.store.tag_insert(root, nb, &[tag])?;
        let e = FileExtent {
            kept,
            ..FileExtent::written(nb, 1, tg)
        };
        self.store.insert(SV, k, &e.encode())?;
        i.blocks = i.blocks.checked_add(1).ok_or(NxfsError::Corrupted)?;
        Ok(())
    }

    /// A write ending at `end` keeps the whole file inline: it is so already, or
    /// that is wanted, the file stays within `MAX_INLINE` bytes and it has no block
    /// extents (only, possibly, its inline item).
    #[inline(never)]
    pub(crate) fn inline_write_data(
        &mut self,
        ino: u64,
        i: &InodeItem,
        end: u64,
    ) -> Result<Option<Option<FileExtent>>> {
        if i.size.max(end) > MAX_INLINE as u64 {
            return Ok(None);
        }
        let lo = Key::new(ino, T_EXTENT_DATA, 0);
        let hi = Key::new(ino, T_EXTENT_DATA + 1, 0);
        let mut items = self.store.range(SV, lo, hi, 2)?;
        let old = match items.as_slice() {
            [] => (self.inline_on() && !self.has_marked_tail(ino, i)?).then_some(None),
            [(k, v)] if k.offset == 0 => {
                let e = FileExtent::decode(v)?;
                (e.kind == EXT_INLINE && i.size.max(end) <= e.max_inline() as u64)
                    .then_some(Some(e))
            }
            _ => None,
        };
        items.iter_mut().for_each(|(_, v)| self.wipe_secret(v));
        Ok(old)
    }

    /// Write into a file kept inline (`inline_write_data` returned data).
    #[inline(never)]
    pub(crate) fn write_inline(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        off: u64,
        data: &[u8],
        mut old: Option<FileExtent>,
    ) -> Result<()> {
        let end = off + data.len() as u64;
        let size = i.size.max(end);
        let mut b = old.as_mut().map(|e| e.inline.take()).unwrap_or_default();
        self.resize_inline(&mut b, size as usize);
        b[off as usize..end as usize].copy_from_slice(data);
        self.put_inline(ino, b, old)?;
        i.size = size;
        self.stamp_write(i);
        Ok(())
    }

    /// Truncate a file whose data is inline. `false` when it has none (the
    /// caller does the block work); a size past `MAX_INLINE` first moves
    /// the data to a block and also returns `false`.
    pub(crate) fn inline_truncate(
        &mut self,
        ino: u64,
        i: &mut InodeItem,
        size: u64,
    ) -> Result<bool> {
        let Some(mut old) = self.inline_data(ino)? else {
            return Ok(false);
        };
        if size > old.max_inline() as u64 {
            self.uninline(ino, i)?;
            return Ok(false);
        }
        let mut b = old.inline.take();
        self.resize_inline(&mut b, size as usize);
        self.put_inline(ino, b, Some(old))?;
        Ok(true)
    }
}
