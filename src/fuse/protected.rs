// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Enforcement of `INODE_IMMUTABLE` and `INODE_APPEND` for the FUSE frontend.
//!
//! The Linux FUSE driver does not enforce these flags itself, so mutating
//! handlers check them here under the volume lock before changing anything.
//! Root is not exempt.

use super::*;
use nxfs::engine::fs::{FALLOC_KEEP_SIZE, RENAME_NOREPLACE};

const PROTECTED: u64 = INODE_IMMUTABLE | INODE_APPEND;

/// What a name refers to, and whether it is a directory.
type Entry = (InodeRef, bool);

fn is_specific(t: Option<TimeOrNow>) -> bool {
    matches!(t, Some(TimeOrNow::SpecificTime(_)))
}

/// Refuse opening an immutable file for writing or truncation, or an
/// append-only file for writing without `O_APPEND` or with `O_TRUNC`.
pub(super) fn check_open<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
    flags: i32,
) -> Result<(), i32> {
    let writing = flags & libc::O_ACCMODE != libc::O_RDONLY;
    let trunc = flags & libc::O_TRUNC != 0;
    if !writing && !trunc {
        return Ok(());
    }
    let i = v.getattr_shared(r).map_err(e)?;
    if i.flags & INODE_IMMUTABLE != 0 {
        return Err(libc::EPERM);
    }
    if i.flags & INODE_APPEND != 0 && ((writing && flags & libc::O_APPEND == 0) || trunc) {
        return Err(libc::EPERM);
    }
    Ok(())
}

/// Refuse user `setattr` requests on an immutable inode, and those on an
/// append-only inode that set size, mode, owner, group or a specific time.
pub(super) fn check_setattr<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
    mode: Option<u32>,
    (uid, gid): (Option<u32>, Option<u32>),
    size: Option<u64>,
    (atime, mtime): (Option<TimeOrNow>, Option<TimeOrNow>),
) -> Result<InodeItem, i32> {
    let i = v.getattr_shared(r).map_err(e)?;
    if i.flags & INODE_IMMUTABLE != 0 {
        return Err(libc::EPERM);
    }
    if i.flags & INODE_APPEND != 0
        && (mode.is_some()
            || uid.is_some()
            || gid.is_some()
            || size.is_some()
            || is_specific(atime)
            || is_specific(mtime))
    {
        return Err(libc::EPERM);
    }
    Ok(i)
}

/// Refuse changes to an immutable or append-only inode (xattrs,
/// `copy_file_range` target, adding a hard link).
pub(super) fn check_immutable_or_append<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
) -> Result<(), i32> {
    let i = v.getattr_shared(r).map_err(e)?;
    if i.flags & PROTECTED != 0 {
        return Err(libc::EPERM);
    }
    Ok(())
}

/// Refuse `fallocate` on an immutable file, and any mode other than `0` or
/// `FALLOC_FL_KEEP_SIZE` on an append-only file.
pub(super) fn check_fallocate<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
    mode: i32,
) -> Result<(), i32> {
    let i = v.getattr_shared(r).map_err(e)?;
    if i.flags & INODE_IMMUTABLE != 0 {
        return Err(libc::EPERM);
    }
    if i.flags & INODE_APPEND != 0 && mode != 0 && mode != FALLOC_KEEP_SIZE as i32 {
        return Err(libc::EPERM);
    }
    Ok(())
}

/// Refuse creating new entries in an immutable directory (`INODE_APPEND`
/// allows creation).
pub(super) fn check_create<D: BlockDevice>(v: &Volume<D>, dir: InodeRef) -> Result<(), i32> {
    let d = v.getattr_shared(dir).map_err(e)?;
    if d.is_dir() && d.nlink > 0 && d.flags & INODE_IMMUTABLE != 0 {
        return Err(libc::EPERM);
    }
    Ok(())
}

/// Refuse hard-linking an immutable or append-only inode, or creating a link
/// in an immutable directory.
pub(super) fn check_link<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
    dir: InodeRef,
) -> Result<(), i32> {
    check_create(v, dir)?;
    check_immutable_or_append(v, r)
}

/// Refuse removing `name` when `dir` or the entry itself is immutable or
/// append-only. Missing names fail with `ENOENT` first.
pub(super) fn check_remove<D: BlockDevice>(
    v: &Volume<D>,
    dir: InodeRef,
    name: &[u8],
) -> Result<(), i32> {
    let child = v.lookup_shared(dir, name).map_err(e)?;
    let d = v.getattr_shared(dir).map_err(e)?;
    if d.flags & PROTECTED != 0 {
        return Err(libc::EPERM);
    }
    check_immutable_or_append(v, child)
}

/// Refuse renames and exchanges blocked by `INODE_IMMUTABLE` or
/// `INODE_APPEND`, returning the looked-up `(src, src_is_dir)` and optional
/// `(dst, dst_is_dir)` so `rename_body` needs no second lookup.
pub(super) fn check_rename<D: BlockDevice>(
    v: &Volume<D>,
    sdir: InodeRef,
    sname: &[u8],
    ddir: InodeRef,
    dname: &[u8],
    flags: u32,
) -> Result<(Entry, Option<Entry>), i32> {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0
        || (flags & RENAME_EXCHANGE != 0 && flags != RENAME_EXCHANGE)
    {
        return Err(libc::EINVAL);
    }
    let src = v.lookup_shared(sdir, sname).map_err(e)?;
    let dst = match v.lookup_shared(ddir, dname) {
        Ok(r) => Some(r),
        Err(NxfsError::NotFound) => None,
        Err(err) => return Err(e(err)),
    };
    let exchange = flags & RENAME_EXCHANGE != 0;
    if exchange && dst.is_none() {
        return Err(libc::ENOENT);
    }
    if flags & RENAME_NOREPLACE != 0 && dst.is_some() {
        return Err(libc::EEXIST);
    }
    let sd = v.getattr_shared(sdir).map_err(e)?;
    let dd = if ddir.ino == sdir.ino {
        sd
    } else {
        v.getattr_shared(ddir).map_err(e)?
    };
    if sd.nlink == 0 || dd.nlink == 0 {
        return Err(libc::ENOENT);
    }
    let s = v.getattr_shared(src).map_err(e)?;
    let d = dst.map(|r| v.getattr_shared(r).map_err(e)).transpose()?;
    if sd.flags & PROTECTED != 0 || s.flags & PROTECTED != 0 {
        return Err(libc::EPERM);
    }
    let ddir_mask = if d.is_some() || exchange {
        PROTECTED
    } else {
        INODE_IMMUTABLE
    };
    if dd.flags & ddir_mask != 0 {
        return Err(libc::EPERM);
    }
    if d.is_some_and(|di| di.flags & PROTECTED != 0) {
        return Err(libc::EPERM);
    }
    Ok(((src, s.is_dir()), dst.zip(d).map(|(r, i)| (r, i.is_dir()))))
}
