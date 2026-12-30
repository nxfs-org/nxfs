// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Whether changes are refused: the volume is mounted read-only, or
    /// the selected subvolume is read-only.
    pub fn is_read_only(&self) -> bool {
        self.store.is_read_only() || self.sv_read_only
    }

    /// Whether the volume itself is mounted read-only (as opposed to only
    /// the selected subvolume being read-only).
    pub fn is_volume_read_only(&self) -> bool {
        self.store.is_read_only()
    }

    /// When the newest commit slot's trees did not validate (media damage)
    /// and the volume was mounted read-only from an older slot: the
    /// generation of the skipped newest slot. None for a normal mount.
    pub fn mounted_fallback(&self) -> Option<u64> {
        self.store.fallback_from()
    }

    /// Why the volume is read-only although a writable mount was asked for, or
    /// why `remount` cannot make it writable. `None`: nothing is in the way.
    pub fn why_read_only(&self) -> Option<&WhyReadOnly> {
        self.store.why_read_only()
    }

    /// Change mode / uid / gid / times in one transaction.
    pub fn setattr(
        &mut self,
        r: InodeRef,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<(u64, u32)>,
        mtime: Option<(u64, u32)>,
    ) -> Result<InodeItem> {
        self.setattr_with(
            r,
            &SetAttr {
                mode,
                uid,
                gid,
                atime,
                mtime,
                ctime: None,
            },
        )
    }

    /// `setattr` with every change in one struct (see `SetAttr::ctime`).
    pub fn setattr_with(&mut self, r: InodeRef, a: &SetAttr) -> Result<InodeItem> {
        self.setattr_as(Class::Adding, r, a)
    }

    pub(super) fn setattr_as(
        &mut self,
        class: Class,
        r: InodeRef,
        a: &SetAttr,
    ) -> Result<InodeItem> {
        // A timestamp the decoder would reject is never committed.
        if !a.times_valid() {
            return Err(NxfsError::Invalid);
        }
        let cost = Cost::INODE + self.strip_cost(r.ino)?;
        // (Not as the result of the transaction, which would copy it several times: all of
        // that is on the stack during the commit.)
        let mut item = None;
        self.in_place(class, cost, cost, |v| {
            let i = item.insert(v.checked(r)?);
            if v.store.class() == Class::Freeing && !v.may_strip(r.ino, &cost)? {
                return Err(NxfsError::NoSpace);
            }
            i.ctime = v.now;
            a.apply(i);
            v.strip_in(r.ino, i)?;
            i.ctime = a.ctime.unwrap_or(i.ctime);
            v.put_inode(r.ino, i)
        })?;
        item.ok_or(NxfsError::Invalid)
    }
}
