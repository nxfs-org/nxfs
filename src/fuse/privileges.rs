// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

pub(super) const S_ISUID: u32 = 0o4000;

pub(super) const S_ISGID: u32 = 0o2000;

pub(super) const S_IXGRP: u32 = 0o0010;

pub(super) const SEC_CAP_XATTR: &[u8] = b"security.capability";

pub(super) const PRIV_CACHE_CAP: usize = 65_536;

/// Linux FUSE ABI 7.33 `FUSE_HANDLE_KILLPRIV_V2` (`1 << 28`): sets `SB_NOSEC`
/// in the kernel so VFS stops issuing `getxattr("security.capability")` before
/// every `write()`. (`fuser` 0.14 `abi-7-31` does not expose this Linux name.)
#[cfg(target_os = "linux")]
pub(super) const FUSE_HANDLE_KILLPRIV_V2: u32 = 1 << 28;

/// Linux FUSE `FOPEN_NOFLUSH` (since 5.18, others ignore it): closing the
/// file is not asked about.
pub(super) const FOPEN_NOFLUSH: u32 = 1 << 5;

/// Linux `XATTR_LIST_MAX`.
pub(super) const XATTR_LIST_MAX: usize = 65_536;

/// Linux FUSE `FUSE_EXPORT_SUPPORT`: keep stable inode/generation
/// lookups available so NFS-style file handles survive a remount.
pub(super) const FUSE_EXPORT_SUPPORT: u32 = 1 << 4;

/// Mode bits a change of owner, size or content clears: as in the Linux
/// VFS, for every file type but directories.
pub(super) fn kill_suid_sgid_mask(mode: u32) -> u32 {
    if mode & S_IFMT == S_IFDIR {
        return 0;
    }
    let mut mask = 0;
    if mode & S_ISUID != 0 {
        mask |= S_ISUID;
    }
    if (mode & (S_ISGID | S_IXGRP)) == (S_ISGID | S_IXGRP) {
        mask |= S_ISGID;
    }
    mask
}

/// Frontend-only negative cache of regular-file inodes known to have neither
/// SUID/SGID-exec bits nor a `security.capability` xattr, so
/// `FUSE_HANDLE_KILLPRIV_V2` avoids B-tree lookups on the write hot path
/// while keeping POSIX privilege stripping intact.
#[derive(Default)]
pub(super) struct PrivCache {
    known_no_suid: HashSet<u64>,
    known_no_cap: HashSet<u64>,
}

impl PrivCache {
    pub(super) fn note_mode(&mut self, engine_ino: u64, mode: u32) {
        if kill_suid_sgid_mask(mode) == 0 {
            if self.known_no_suid.len() >= PRIV_CACHE_CAP {
                self.known_no_suid.clear();
            }
            self.known_no_suid.insert(engine_ino);
        } else {
            self.known_no_suid.remove(&engine_ino);
        }
    }

    pub(super) fn note_inode(&mut self, engine_ino: u64, item: &InodeItem) {
        self.note_mode(engine_ino, item.mode);
        if item.xattr_count == 0 {
            self.note_no_cap(engine_ino);
        }
    }

    pub(super) fn note_no_cap(&mut self, engine_ino: u64) {
        if self.known_no_cap.len() >= PRIV_CACHE_CAP {
            self.known_no_cap.clear();
        }
        self.known_no_cap.insert(engine_ino);
    }

    pub(super) fn note_may_have_cap(&mut self, engine_ino: u64) {
        self.known_no_cap.remove(&engine_ino);
    }

    pub(super) fn is_known_no_suid(&self, engine_ino: u64) -> bool {
        self.known_no_suid.contains(&engine_ino)
    }

    pub(super) fn is_known_no_cap(&self, engine_ino: u64) -> bool {
        self.known_no_cap.contains(&engine_ino)
    }
}

pub(super) fn lock_privs(privs: &Mutex<PrivCache>) -> std::sync::MutexGuard<'_, PrivCache> {
    privs.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether a request for new attributes counts as a `chown`, which takes the
/// set-id bits. `chown(-1, -1)` comes as an `empty` one, a request to change
/// nothing, and the kernel has not checked who sends that: only the `owner`
/// of the file can mean it. (From root it may have another cause: a write to a
/// file with capabilities, which keeps the bits.)
pub(super) fn is_chown(ids: bool, empty: bool, req_uid: u32, owner: u32) -> bool {
    ids || empty && req_uid != 0 && req_uid == owner
}

/// What a change of `r` has to take from the file.
pub(super) fn strip_for<D: BlockDevice>(
    v: &Volume<D>,
    privs: &Mutex<PrivCache>,
    r: InodeRef,
    sec_cap: bool,
    suid_sgid: bool,
) -> Result<Strip, i32> {
    let mut strip = Strip::default();
    if sec_cap && !lock_privs(privs).is_known_no_cap(r.ino) {
        match v.get_xattr_shared(r, SEC_CAP_XATTR) {
            Ok(_) => strip.capability = true,
            Err(NxfsError::NoData) => lock_privs(privs).note_no_cap(r.ino),
            Err(err) => return Err(e(err)),
        }
    }
    if suid_sgid && !lock_privs(privs).is_known_no_suid(r.ino) {
        let i = v.getattr_shared(r).map_err(e)?;
        lock_privs(privs).note_inode(r.ino, &i);
        strip.mode = kill_suid_sgid_mask(i.mode);
    }
    Ok(strip)
}

/// Run `modify`, whose changes of `r` take the file's privileges with
/// them: in one transaction, so a call that fails, or changes nothing,
/// leaves them alone.
pub(super) fn strip_privileges_then<D: BlockDevice, T>(
    v: &mut Volume<D>,
    privs: &Mutex<PrivCache>,
    r: InodeRef,
    strip_sec_cap: bool,
    strip_suid_sgid: bool,
    modify: impl FnOnce(&mut Volume<D>) -> Result<T, i32>,
) -> Result<T, i32> {
    let strip = strip_for(v, privs, r, strip_sec_cap, strip_suid_sgid)?;
    let res = v.with_strip(strip, modify);
    // Also after an error: a long call may have changed a part.
    if strip.mode != 0 {
        CLEARED_SET_ID.set(Some(r.ino));
    }
    res
}

pub(super) fn write_after_privilege_strip<D: BlockDevice>(
    v: &mut Volume<D>,
    privs: &Mutex<PrivCache>,
    r: InodeRef,
    off: u64,
    data: &[u8],
    killpriv: bool,
    kill_suid_sgid: bool,
) -> Result<usize, i32> {
    strip_privileges_then(
        v,
        privs,
        r,
        killpriv && !data.is_empty(),
        killpriv && !data.is_empty() && kill_suid_sgid,
        |v| v.write_at(r, off, data).map_err(e),
    )
}

/// As `write_after_privilege_strip`, for data from the cache of the kernel: all of it, or
/// an error. The program was told long ago that it is written, and after a short write the
/// kernel would drop the rest without a word.
pub(super) fn write_cached_after_privilege_strip<D: BlockDevice>(
    v: &mut Volume<D>,
    privs: &Mutex<PrivCache>,
    r: InodeRef,
    off: u64,
    data: &[u8],
    killpriv: bool,
    kill_suid_sgid: bool,
) -> Result<usize, i32> {
    let mut done = 0;
    loop {
        let (at, rest) = (off.saturating_add(done as u64), &data[done..]);
        let n = write_after_privilege_strip(v, privs, r, at, rest, killpriv, kill_suid_sgid)?;
        done += n;
        if done >= data.len() {
            return Ok(done);
        }
        if n == 0 {
            return Err(libc::EIO);
        }
    }
}
