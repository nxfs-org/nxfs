// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Inode number from FUSE's (FUSE's root is 1; numbers start
/// at 256, so the mapping cannot collide).
pub(super) fn engine_ino(ino: u64) -> u64 {
    if ino == FUSE_ROOT { ROOT_INO } else { ino }
}

pub(super) fn fuse_ino(ino: u64) -> u64 {
    if ino == ROOT_INO { FUSE_ROOT } else { ino }
}

// fuser turns a time before 1970 around as a whole: it takes and gives
// seconds and nanoseconds of the distance to 1970, while the kernel (and
// the volume) count the nanoseconds forward. So (-1 s, 250 ms) is 1.25 s
// before 1970 for it. These two undo that.
pub(super) fn time((s, ns): (u64, u32)) -> SystemTime {
    match s as i64 {
        0.. => super::super::system_time((s, ns)),
        before => UNIX_EPOCH
            .checked_sub(Duration::new(before.unsigned_abs(), ns))
            .unwrap_or_else(|| super::super::system_time((s, 0))),
    }
}

pub(super) fn stamp_specific(t: SystemTime) -> (u64, u32) {
    match UNIX_EPOCH.duration_since(t) {
        Ok(d) if !d.is_zero() => ((d.as_secs() as i64).wrapping_neg() as u64, d.subsec_nanos()),
        _ => super::super::system_stamp(t),
    }
}

pub(super) fn stamp(t: TimeOrNow) -> (u64, u32) {
    let t = match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => return super::super::clock(),
    };
    stamp_specific(t)
}

pub(super) fn kind(mode: u32) -> FileType {
    match mode & S_IFMT {
        S_IFDIR => FileType::Directory,
        S_IFLNK => FileType::Symlink,
        S_IFCHR => FileType::CharDevice,
        S_IFBLK => FileType::BlockDevice,
        S_IFIFO => FileType::NamedPipe,
        S_IFSOCK => FileType::Socket,
        _ => FileType::RegularFile,
    }
}

pub(super) fn attr(ino: u64, i: &InodeItem) -> FileAttr {
    FileAttr {
        ino: fuse_ino(ino),
        size: i.size,
        blocks: i.blocks * 8, // 512-byte units
        atime: time(i.atime),
        mtime: time(i.mtime),
        ctime: time(i.ctime),
        crtime: time(i.crtime),
        kind: kind(i.mode),
        perm: (i.mode & 0o7777) as u16,
        nlink: i.nlink,
        uid: i.uid,
        gid: i.gid,
        rdev: i.rdev as u32,
        blksize: 4096,
        flags: 0,
    }
}

/// Attributes of a regular file that no longer exists.
pub(super) fn gone_attr(ino: u64, mtime: Option<TimeOrNow>) -> FileAttr {
    let t = mtime.map_or(UNIX_EPOCH, |t| time(stamp(t)));
    FileAttr {
        ino,
        mtime: t,
        ctime: t,
        ..negative_attr()
    }
}

/// For a listing: a name whose inode cannot be read. The number is not that
/// of the inode, or the kernel would take these attributes for a file that
/// it knows (and drop its pages); nor 0, which stands for "no attributes"
/// but makes programs skip the name. With no lifetime, the kernel looks
/// the name up before it uses it, and that fails.
pub(super) fn unreadable_attr(ino: u64, ty: u8) -> FileAttr {
    FileAttr {
        ino: 1 << 63 | ino,
        kind: kind(u32::from(ty) << 12),
        nlink: 1,
        ..negative_attr()
    }
}

pub(super) fn negative_attr() -> FileAttr {
    let epoch = UNIX_EPOCH;
    FileAttr {
        ino: 0,
        size: 0,
        blocks: 0,
        atime: epoch,
        mtime: epoch,
        ctime: epoch,
        crtime: epoch,
        kind: FileType::RegularFile,
        perm: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

pub(super) fn e(err: NxfsError) -> i32 {
    err.errno()
}

/// The inode a request names. One that is not there may have been made by a
/// call that was lost: then it is an I/O error, nobody deleted it.
pub(super) fn inode_of<D: BlockDevice>(v: &Volume<D>, ino: u64) -> Result<InodeRef, i32> {
    let ino = engine_ino(ino);
    v.inode_ref(ino).map_err(|err| match err {
        NxfsError::NotFound if v.may_be_lost(ino) => libc::EIO,
        err => e(err),
    })
}

pub(super) fn resolve_lookup<D: BlockDevice>(
    v: &Volume<D>,
    parent: u64,
    name: &[u8],
) -> Result<InodeRef, i32> {
    let p = inode_of(v, parent)?;
    match name {
        // (An NFS-style handle leads here: the file may be deleted, but not
        // reclaimed yet.)
        b"." if !v.is_open(p) && v.getattr_shared(p).map_err(e)?.nlink == 0 => Err(libc::ENOENT),
        b"." => Ok(p),
        b".." => v.parent_of_shared(p).map_err(e),
        _ => v.lookup_shared(p, name).map_err(e),
    }
}
