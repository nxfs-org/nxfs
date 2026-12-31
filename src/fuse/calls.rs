// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// `FS_IOC_GETFLAGS`, `FS_IOC_SETFLAGS`, `FS_IOC_FSGETXATTR` and `FS_IOC_FSSETXATTR`.
pub(super) const GET_FLAGS: u32 = 0x8008_6601;
pub(super) const SET_FLAGS: u32 = 0x4008_6602;
pub(super) const GET_FSXATTR: u32 = 0x801c_581f;
pub(super) const SET_FSXATTR: u32 = 0x401c_5820;
/// `sizeof(struct fsxattr)`.
pub(super) const FSXATTR_LEN: usize = 28;
/// `FS_COMPR_FL`, `FS_IMMUTABLE_FL` and `FS_APPEND_FL`.
pub(super) const FLAG_COMPRESS: u32 = 4;
pub(super) const FLAG_IMMUTABLE: u32 = 0x10;
pub(super) const FLAG_APPEND: u32 = 0x20;
const FLAGS_SUPPORTED: u32 = FLAG_COMPRESS | FLAG_IMMUTABLE | FLAG_APPEND;
/// `FS_XFLAG_IMMUTABLE` and `FS_XFLAG_APPEND`.
pub(super) const XFLAG_IMMUTABLE: u32 = 0x8;
pub(super) const XFLAG_APPEND: u32 = 0x10;
const XFLAGS_SUPPORTED: u32 = XFLAG_IMMUTABLE | XFLAG_APPEND;

pub(super) fn is_late_times(
    writeback: bool,
    mode: Option<u32>,
    (uid, gid): (Option<u32>, Option<u32>),
    size: Option<u64>,
    (atime, mtime): (Option<TimeOrNow>, Option<TimeOrNow>),
    ctime: Option<SystemTime>,
) -> bool {
    writeback
        && mode.is_none()
        && uid.is_none()
        && gid.is_none()
        && size.is_none()
        && atime.is_none()
        && (mtime.is_some() || ctime.is_some())
}

/// A kernel that keeps the times itself sends "now" for the mtime as a time, the same as
/// the ctime that it sends with it.
pub(super) fn asked_mtime(
    mtime: Option<TimeOrNow>,
    ctime: Option<SystemTime>,
) -> Option<TimeOrNow> {
    match (mtime, ctime) {
        (Some(TimeOrNow::SpecificTime(m)), Some(c)) if m == c => Some(TimeOrNow::Now),
        _ => mtime,
    }
}

fn set_inode_flags<D: BlockDevice>(
    v: &mut Volume<D>,
    ino: u64,
    (uid, fh_flags): (u32, i32),
    mask: u64,
    want: u64,
) -> Result<Vec<u8>, i32> {
    let r = inode_of(v, ino)?;
    let item = v.getattr(r).map_err(e)?;
    let cur = item.flags & mask;
    let set = want & !cur;
    let clear = cur & !want;
    if set == 0 && clear == 0 {
        return Ok(Vec::new());
    }
    let fmt = item.mode & S_IFMT;
    if (set | clear) & INODE_COMPRESS != 0 && fmt != S_IFREG {
        return Err(libc::EOPNOTSUPP);
    }
    if fmt != S_IFREG && fmt != S_IFDIR {
        return Err(libc::EOPNOTSUPP);
    }
    // Linux asks for CAP_LINUX_IMMUTABLE, but before 5.13 it passes this call on unchecked.
    if (set | clear) & (INODE_IMMUTABLE | INODE_APPEND) != 0 && uid != 0 {
        return Err(libc::EPERM);
    }
    v.set_file_flags(r, set, clear).map_err(e)?;
    commit_if_sync(v, fh_flags)?;
    Ok(Vec::new())
}

impl<D: BlockDevice + Send + Sync + 'static> Nxfs<D> {
    pub(super) fn ioctl_body(
        &mut self,
        (ino, fh): (u64, u64),
        uid: u32,
        cmd: u32,
        in_data: &[u8],
        out_size: u32,
    ) -> Result<Vec<u8>, i32> {
        let fh_flags = self.handle_flags(fh).unwrap_or(0);
        let given = in_data.first_chunk::<4>().map(|b| u32::from_ne_bytes(*b));
        let size = out_size as usize;
        match (cmd, given) {
            (GET_FLAGS, _) if size >= 4 => self.with_vol_read(Op::Getattr, |v| {
                let item = inode_of(v, ino).and_then(|r| v.getattr_shared(r).map_err(e))?;
                let mut out = 0u32;
                if item.flags & INODE_COMPRESS != 0 {
                    out |= FLAG_COMPRESS;
                }
                if item.flags & INODE_IMMUTABLE != 0 {
                    out |= FLAG_IMMUTABLE;
                }
                if item.flags & INODE_APPEND != 0 {
                    out |= FLAG_APPEND;
                }
                Ok(out.to_ne_bytes().to_vec())
            }),
            (GET_FSXATTR, _) if size >= FSXATTR_LEN => self.with_vol_read(Op::Getattr, |v| {
                let item = inode_of(v, ino).and_then(|r| v.getattr_shared(r).map_err(e))?;
                let mut xflags = 0u32;
                if item.flags & INODE_IMMUTABLE != 0 {
                    xflags |= XFLAG_IMMUTABLE;
                }
                if item.flags & INODE_APPEND != 0 {
                    xflags |= XFLAG_APPEND;
                }
                let mut buf = vec![0u8; FSXATTR_LEN];
                buf[..4].copy_from_slice(&xflags.to_ne_bytes());
                Ok(buf)
            }),
            (SET_FLAGS, Some(new)) if new & !FLAGS_SUPPORTED == 0 => {
                let mut want = 0u64;
                if new & FLAG_COMPRESS != 0 {
                    want |= INODE_COMPRESS;
                }
                if new & FLAG_IMMUTABLE != 0 {
                    want |= INODE_IMMUTABLE;
                }
                if new & FLAG_APPEND != 0 {
                    want |= INODE_APPEND;
                }
                let mask = INODE_COMPRESS | INODE_IMMUTABLE | INODE_APPEND;
                self.with_vol(Op::Setattr, |v| {
                    set_inode_flags(v, ino, (uid, fh_flags), mask, want)
                })
            }
            (SET_FSXATTR, Some(xflags)) if in_data.len() >= FSXATTR_LEN => {
                if xflags & !XFLAGS_SUPPORTED != 0 || in_data[4..].iter().any(|&b| b != 0) {
                    return Err(libc::EOPNOTSUPP);
                }
                let mut want = 0u64;
                if xflags & XFLAG_IMMUTABLE != 0 {
                    want |= INODE_IMMUTABLE;
                }
                if xflags & XFLAG_APPEND != 0 {
                    want |= INODE_APPEND;
                }
                let mask = INODE_IMMUTABLE | INODE_APPEND;
                self.with_vol(Op::Setattr, |v| {
                    set_inode_flags(v, ino, (uid, fh_flags), mask, want)
                })
            }
            (SET_FLAGS, Some(_)) => Err(libc::EOPNOTSUPP),
            (GET_FLAGS | GET_FSXATTR | SET_FLAGS | SET_FSXATTR, _) => Err(EINVAL),
            _ => Err(libc::ENOTTY),
        }
    }
}

impl<D: BlockDevice + Send + Sync + 'static> Filesystem for Nxfs<D> {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        // Writes already negotiate 1 MiB on Linux 7.0 via fuser's default max_write +
        // FUSE_MAX_PAGES; raise readahead from the 128 KiB default to 1 MiB (accepted
        // down to the kernel's 128 KiB fuse_init_in.max_readahead ceiling).
        if let Err(n) = config.set_max_readahead(1 << 20) {
            let _ = config.set_max_readahead(n);
        }
        // fuser's add_capabilities is all-or-nothing, so request each flag separately.
        let _ = config.add_capabilities(FUSE_ASYNC_READ);
        let _ = config.add_capabilities(FUSE_PARALLEL_DIROPS);
        let _ = config.add_capabilities(FUSE_DO_READDIRPLUS);
        let _ = config.add_capabilities(FUSE_EXPORT_SUPPORT);
        let _ = config.add_capabilities(FUSE_AUTO_INVAL_DATA);
        // POSIX ACLs: the kernel enforces them, and the handlers keep
        // the mode and the ACL xattrs in step (`crate::acl`). The umask
        // comes unapplied, since a default ACL takes its place.
        let acls = config.add_capabilities(FUSE_POSIX_ACL).is_ok();
        self.posix_acl.store(acls, Ordering::Relaxed);
        let _ = config.add_capabilities(FUSE_DONT_MASK);
        if self.writeback && config.add_capabilities(FUSE_WRITEBACK_CACHE).is_ok() {
            super::super::KERNEL_KEEPS_TIMES.store(true, Ordering::Relaxed);
        }
        #[cfg(target_os = "linux")]
        let killpriv_v2 = config.add_capabilities(FUSE_HANDLE_KILLPRIV_V2).is_ok();
        #[cfg(not(target_os = "linux"))]
        let killpriv_v2 = false;
        self.handle_killpriv.store(killpriv_v2, Ordering::Relaxed);
        Ok(())
    }

    fn destroy(&mut self) {
        self.unmounting.store(true, Ordering::Release);
        if let Some(pool) = &self.pool {
            pool.drain();
        }
        // Clean unmount: commit and set the clean flag.
        if !self.stats.is_enabled() {
            take_and_close(&self.vol, &self.unmount_failed);
            return;
        }
        let t0 = Instant::now();
        drop(self.vol.write());
        let t1 = Instant::now();
        take_and_close(&self.vol, &self.unmount_failed);
        let t2 = Instant::now();
        self.stats
            .record(Op::Destroy, t1.duration_since(t0), t2.duration_since(t1), 0);
        self.stats.print_once();
    }

    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        self.lookup_body(parent, name.as_bytes(), reply);
    }

    fn getattr(&mut self, _req: &Request, ino: u64, reply: ReplyAttr) {
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            let res = this.with_vol_read(Op::Getattr, |v| {
                let r = inode_of(v, ino)?;
                let i = v.getattr_shared(r).map_err(e)?;
                lock_privs(&privs).note_inode(r.ino, &i);
                Ok((r, i))
            });
            match res {
                Ok((r, i)) => reply.attr(&this.attr_ttl, &this.attr(r.ino, &i)),
                Err(code) => reply.error(code),
            }
        });
    }

    fn setattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if flags.is_some_and(|f| f != 0) {
            reply.error(libc::ENOTSUP);
            return;
        }
        let req_uid = req.uid();
        let req_atime = atime;
        let req_mtime = mtime;
        // Sent only by a kernel that keeps the times itself
        // (`-o writeback`); no system call lets a user set it.
        let req_ctime = ctime.filter(|_| self.writeback);
        let late_times = is_late_times(
            self.writeback,
            mode,
            (uid, gid),
            size,
            (req_atime, req_mtime),
            req_ctime,
        );
        let killpriv = self.handle_killpriv.load(Ordering::Relaxed);
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            let res = this.with_vol(Op::Setattr, |v| {
                let r = inode_of(v, ino)?;
                // The kernel sends both times that it kept, and with a new mtime also a
                // descriptor, because the file was written. Without one it can be
                // utimensat(2). With the ctime alone it is a chown(2) that changes nothing.
                let (kept, nothing) = match req_mtime {
                    Some(_) if !late_times || req_ctime.is_none() => (false, false),
                    Some(_) if fh.is_some() => (true, false),
                    Some(m) => {
                        let i = v.getattr_shared(r).map_err(e)?;
                        let same = i.mtime == stamp(m);
                        // (Then the ctime of an immutable file does not change either.)
                        (same, same && i.flags & INODE_IMMUTABLE != 0)
                    }
                    None => (false, false),
                };
                let checked = if !kept {
                    let times = (req_atime, asked_mtime(req_mtime, req_ctime));
                    let ids = (uid, gid);
                    Some(protected::check_setattr(v, r, mode, ids, size, times)?)
                } else {
                    None
                };
                let ids = uid.is_some() || gid.is_some();
                let empty = !ids
                    && mode.is_none()
                    && size.is_none()
                    && req_atime.is_none()
                    && req_mtime.is_none();
                let cur = if killpriv && (size.is_some() || ids || empty && req_uid != 0) {
                    match checked {
                        Some(i) => Some(i),
                        None => Some(v.getattr(r).map_err(e)?),
                    }
                } else {
                    None
                };
                let is_chown = cur
                    .as_ref()
                    .is_some_and(|i| is_chown(ids, empty, req_uid, i.uid));
                let regular = (is_chown || size.is_some())
                    && cur.as_ref().is_some_and(|i| i.mode & S_IFMT == S_IFREG);
                let strip = strip_for(v, &privs, r, regular, false)?;
                let mut eff_mode = mode;
                // fuser 0.14 (abi-7-31) does not expose FATTR_KILL_SUIDGID, so under
                // FUSE_HANDLE_KILLPRIV_V2 chown clears SUID/SGID unconditionally and
                // truncate (including open(O_TRUNC), since FUSE_ATOMIC_O_TRUNC is off)
                // strips when req_uid != 0.
                if killpriv
                    && eff_mode.is_none()
                    && (is_chown || (size.is_some() && req_uid != 0))
                    && !lock_privs(&privs).is_known_no_suid(r.ino)
                {
                    let cur = cur.as_ref().expect("strip check loaded attributes");
                    let kill = kill_suid_sgid_mask(cur.mode);
                    if kill != 0 {
                        eff_mode = Some((cur.mode & 0o7777) & !kill);
                    } else {
                        lock_privs(&privs).note_inode(r.ino, cur);
                    }
                }
                // atime is set too. A size change and other
                // attributes commit in one transaction, and a call with no
                // attribute changes nothing.
                let a = SetAttr {
                    mode: eff_mode,
                    uid,
                    gid,
                    atime: req_atime.map(stamp),
                    mtime: req_mtime.map(stamp),
                    ctime: req_ctime.map(stamp_specific),
                };
                // The capabilities and the ACL go or change with the rest.
                let acl = match mode {
                    Some(m) => chmod_acl(v, r, m)?,
                    None => None,
                };
                let change = |v: &mut Volume<D>| match size {
                    Some(sz) => v.truncate_setattr(r, sz, &a),
                    None if nothing || a.is_empty() => v.getattr(r),
                    None => v.setattr_with(r, &a),
                };
                if let (Some(sz), Some(_)) = (size, &acl) {
                    // (In a group it could not be done in steps.)
                    v.before_growing(r, sz).map_err(e)?;
                }
                let i = v
                    .with_strip(strip, |v| match &acl {
                        None => change(v),
                        Some(acl) => {
                            let set = |v: &mut Volume<D>| {
                                v.set_xattr(r, acl::ACCESS, acl, 0)?;
                                change(v)
                            };
                            match v.grouped(Class::Adding, chmod_cost(acl.len(), &strip), set) {
                                // (The ACL keeps its length.)
                                Err(NxfsError::NoSpace) if size.is_none() => {
                                    v.grouped(Class::Freeing, chmod_cost_in_place(&strip), set)
                                }
                                r => r,
                            }
                        }
                    })
                    .map_err(e)?;
                lock_privs(&privs).note_inode(r.ino, &i);
                Ok((r, i))
            });
            match res {
                // The kernel drops the pages past a new size itself.
                Ok((r, i)) => reply.attr(&this.attr_ttl, &this.attr(r.ino, &i)),
                // With `-o writeback` the kernel sends a file's times
                // late, also when the file is already gone (replaced by
                // a rename). There is nothing to keep, and an error
                // would make the `syncfs` that sent them fail.
                Err(libc::ENOENT) if late_times => {
                    reply.attr(&Duration::ZERO, &gone_attr(ino, req_mtime))
                }
                Err(code) => reply.error(code),
            }
        });
    }

    fn readlink(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyData) {
        self.dispatch(move |this| {
            let res = this.with_vol_read(Op::Readlink, |v| {
                let r = inode_of(v, ino)?;
                v.readlink_shared(r).map_err(e)
            });
            match res {
                Ok(t) => reply.data(&t),
                Err(code) => reply.error(code),
            }
        });
    }

    fn mknod(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        let name = name.to_owned();
        let uid = req.uid();
        let gid = req.gid();
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            this.reply_entry(
                Op::Mknod,
                move |v| {
                    let p = inode_of(v, parent)?;
                    protected::check_create(v, p)?;
                    v.set_creator(uid, gid);
                    let na = new_entry_acls(v, p, mode, umask, false)?;
                    let m = na.mode;
                    let r = na.create(v, |v| {
                        if m & S_IFMT == S_IFREG || m & S_IFMT == 0 {
                            v.create(p, name.as_bytes(), m & 0o7777)
                        } else {
                            v.mknod(p, name.as_bytes(), m, u64::from(rdev))
                        }
                    })?;
                    lock_privs(&privs).note_no_cap(r.ino);
                    Ok(r)
                },
                reply,
            );
        });
    }

    fn mkdir(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let name = name.to_owned();
        let uid = req.uid();
        let gid = req.gid();
        self.dispatch(move |this| {
            this.reply_entry(
                Op::Mkdir,
                move |v| {
                    let p = inode_of(v, parent)?;
                    protected::check_create(v, p)?;
                    v.set_creator(uid, gid);
                    let na = new_entry_acls(v, p, mode, umask, true)?;
                    na.create(v, |v| v.mkdir(p, name.as_bytes(), na.mode & 0o7777))
                },
                reply,
            );
        });
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        self.unlink_body(parent, name.as_bytes(), reply);
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        self.dispatch(move |this| {
            let res = this.with_vol(Op::Rmdir, |v| {
                let p = inode_of(v, parent)?;
                protected::check_remove(v, p, name.as_bytes())?;
                v.rmdir(p, name.as_bytes()).map_err(e)
            });
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    fn symlink(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let name = name.to_owned();
        let target = target.as_os_str().to_owned();
        let uid = req.uid();
        let gid = req.gid();
        self.dispatch(move |this| {
            this.reply_entry(
                Op::Symlink,
                move |v| {
                    let p = inode_of(v, parent)?;
                    protected::check_create(v, p)?;
                    v.set_creator(uid, gid);
                    v.symlink(p, name.as_bytes(), target.as_bytes()).map_err(e)
                },
                reply,
            );
        });
    }

    fn rename(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        self.rename_body(
            (parent, name.as_bytes()),
            (newparent, newname.as_bytes()),
            flags,
            (req.uid(), req.gid()),
            reply,
        );
    }

    fn link(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let newname = newname.to_owned();
        self.dispatch(move |this| {
            this.reply_entry(
                Op::Link,
                move |v| {
                    let r = inode_of(v, ino)?;
                    let np = inode_of(v, newparent)?;
                    protected::check_link(v, r, np)?;
                    v.link(r, np, newname.as_bytes()).map_err(e)?;
                    Ok(r)
                },
                reply,
            );
        });
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        self.dispatch(move |this| {
            let res = this.with_vol(Op::Open, |v| {
                let r = inode_of(v, ino)?;
                if flags & libc::O_ACCMODE != libc::O_RDONLY && v.is_read_only() {
                    return Err(libc::EROFS);
                }
                protected::check_open(v, r, flags)?;
                let keep =
                    flags & libc::O_ACCMODE == libc::O_WRONLY || keep_cache_on_open(v, r, false)?;
                v.open(r).map_err(e)?;
                Ok(keep)
            });
            match res {
                Ok(keep) => {
                    let fh = this.next_handle.fetch_add(1, Ordering::Relaxed);
                    this.handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(fh, (engine_ino(ino), flags & !libc::O_CREAT));
                    let mut open = if keep { FOPEN_KEEP_CACHE } else { 0 };
                    if flags & libc::O_ACCMODE == libc::O_RDONLY {
                        // Nothing of it can be lost: spare the `flush`.
                        open |= FOPEN_NOFLUSH;
                    }
                    reply.opened(fh, open)
                }
                Err(code) => reply.error(code),
            }
        });
    }

    // Open directories hold a handle like open files, so a directory
    // removed while open stays readable until released.
    fn opendir(&mut self, _req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        self.dispatch(move |this| {
            let moved = Arc::clone(&this.moved);
            let res = this.with_vol(Op::Opendir, |v| {
                let r = inode_of(v, ino)?;
                let keep = keep_cache_on_open(v, r, true)?;
                v.open(r).map_err(e)?;
                let mut moved = moved.lock().unwrap_or_else(|p| p.into_inner());
                Ok(!moved.take(r.ino) && keep)
            });
            match res {
                // Let the kernel cache listings across opens. Every
                // directory change goes through the kernel (the volume
                // lock makes this daemon the only writer), and the
                // kernel drops the cache on its own create/unlink/
                // rename/link and whenever the directory's mtime or
                // change version moves. A listing that must update the
                // directory's atime starts from an empty cache.
                Ok(true) => reply.opened(0, FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE),
                Ok(false) => reply.opened(0, FOPEN_CACHE_DIR),
                Err(code) => reply.error(code),
            }
        });
    }

    fn releasedir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |this| {
            let res = this.with_vol(Op::Releasedir, |v| {
                let r = inode_of(v, ino)?;
                v.release(r).map_err(e)
            });
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let Ok(off) = u64::try_from(offset) else {
            reply.error(EINVAL);
            return;
        };
        self.dispatch_shared(move |this| {
            let now = super::super::clock();
            let res = this.with_vol_read_bytes(Op::Read, |v| {
                let r = inode_of(v, ino)?;
                let mut buf = vec![0u8; size as usize];
                let (n, due) = v.read_at_shared(r, off, &mut buf, now).map_err(e)?;
                buf.truncate(n);
                Ok(((buf, due.then_some(r)), n as u64))
            });
            let res = match res {
                Ok((buf, Some(r))) => this.update_atime(r, false).map(|()| buf),
                Ok((buf, None)) => Ok(buf),
                Err(code) => Err(code),
            };
            match res {
                Ok(b) => reply.data(&b),
                Err(code) => reply.error(code),
            }
        });
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let Ok(off) = u64::try_from(offset) else {
            reply.error(EINVAL);
            return;
        };
        self.write_body(ino, off, data, write_flags, reply);
    }

    fn copy_file_range(
        &mut self,
        req: &Request<'_>,
        ino_in: u64,
        fh_in: u64,
        offset_in: i64,
        ino_out: u64,
        fh_out: u64,
        offset_out: i64,
        len: u64,
        flags: u32,
        reply: ReplyWrite,
    ) {
        if flags != 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let (Ok(off_in), Ok(off_out)) = (u64::try_from(offset_in), u64::try_from(offset_out))
        else {
            reply.error(libc::EINVAL);
            return;
        };
        let (src_handle, dst_handle) = {
            let handles = self.handles.lock().unwrap_or_else(|p| p.into_inner());
            (handles.get(&fh_in).copied(), handles.get(&fh_out).copied())
        };
        let Some((src_ino, src_flags)) = src_handle else {
            reply.error(libc::EBADF);
            return;
        };
        let Some((dst_ino, dst_flags)) = dst_handle else {
            reply.error(libc::EBADF);
            return;
        };
        if src_ino != engine_ino(ino_in)
            || dst_ino != engine_ino(ino_out)
            || src_flags & libc::O_ACCMODE == libc::O_WRONLY
            || dst_flags & libc::O_ACCMODE == libc::O_RDONLY
        {
            // (Linux refuses `O_APPEND`, which `fcntl` can change.)
            reply.error(libc::EBADF);
            return;
        }
        let req_uid = req.uid();
        let killpriv = self.handle_killpriv.load(Ordering::Relaxed);
        // The answer has 32 bits; the caller asks again for the rest.
        let most = len.min(u64::from(u32::MAX) & !(BLOCK_SIZE as u64 - 1));
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            let res = this.with_vol_bytes(Op::CopyRange, |v| {
                let src = inode_of(v, src_ino)?;
                let dst = inode_of(v, dst_ino)?;
                protected::check_immutable_or_append(v, dst)?;
                let n = strip_privileges_then(
                    v,
                    &privs,
                    dst,
                    killpriv && len != 0,
                    killpriv && len != 0 && req_uid != 0,
                    |v| v.clone_range(src, off_in, dst, off_out, most).map_err(e),
                )?;
                if n != 0 {
                    commit_if_sync(v, dst_flags)?;
                }
                Ok((n, 0))
            });
            this.tell_cleared();
            match res {
                Ok(n) => {
                    // The kernel drops its pages of the range itself.
                    reply.written(u32::try_from(n).unwrap_or(u32::MAX))
                }
                Err(code) => reply.error(code),
            }
        });
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        // Only this inode's outcome is reported. An inode
        // unlinked while open keeps its item until this last release,
        // which then reclaims it.
        self.dispatch(move |this| {
            let handle = this
                .handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&fh);
            lock_failed(&this.failed_writes).released(fh, engine_ino(ino), || {
                this.open_for_writing(engine_ino(ino))
            });
            if handle.is_none_or(|(i, _)| i != engine_ino(ino)) {
                reply.error(libc::EBADF);
                return;
            }
            let res = this.with_vol(Op::Release, |v| {
                let r = inode_of(v, ino)?;
                v.release(r).map_err(e)
            });
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    /// A program closes a file (or a copy of its descriptor): the last
    /// chance to say that what it wrote is lost, for one that does not
    /// `fsync`. Asked on every close, so this waits for nothing.
    fn flush(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        lock_failed(&self.failed_writes).flushed(fh, engine_ino(ino));
        let lost = self.vol.changes_lost() || self.unmount_failed.load(Ordering::Relaxed);
        // Who only read has lost nothing, unless the file was made by the
        // same call.
        let only_read = |f: i32| f & (libc::O_ACCMODE | libc::O_CREAT) == libc::O_RDONLY;
        if lost && !self.handle_flags(fh).is_some_and(only_read) {
            reply.error(libc::EIO);
        } else {
            reply.ok();
        }
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        lock_failed(&self.failed_writes).told(engine_ino(ino));
        self.dispatch(move |this| this.fsync_ino(Op::Fsync, ino, reply));
    }

    fn fsyncdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |this| this.fsync_ino(Op::Fsyncdir, ino, reply));
    }

    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        // Offsets: 1 after ".", 2 after "..", then the engine's cookies
        // (directory indexes, >= 3).
        let Ok(offset) = u64::try_from(offset) else {
            reply.error(EINVAL);
            return;
        };
        self.dispatch(move |this| {
            let enabled = this.stats.is_enabled();
            let (mut wait, mut work) = (Duration::ZERO, Duration::ZERO);
            let res = this.readdir_body(ino, offset, &mut reply, enabled, &mut wait, &mut work);
            if enabled {
                this.stats.record(Op::Readdir, wait, work, 0);
            }
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    fn readdirplus(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let Ok(offset) = u64::try_from(offset) else {
            reply.error(EINVAL);
            return;
        };
        self.dispatch(move |this| {
            let enabled = this.stats.is_enabled();
            let (mut wait, mut work) = (Duration::ZERO, Duration::ZERO);
            let res = this.readdirplus_body(ino, offset, &mut reply, enabled, &mut wait, &mut work);
            if enabled {
                this.stats.record(Op::Readdirplus, wait, work, 0);
            }
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        match self.statfs_body() {
            Ok((total, free, avail)) => reply.statfs(
                total,
                free,
                avail,
                u64::MAX >> 1,
                u64::MAX >> 1,
                4096,
                MAX_NAME as u32,
                4096,
            ),
            Err(code) => reply.error(code),
        }
    }

    fn setxattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        let acls = self.posix_acl.load(Ordering::Relaxed);
        if let Err(code) = settable_xattr(name, acls) {
            reply.error(code);
            return;
        }
        let name = name.to_owned();
        let value = value.to_vec();
        let is_sec_cap = name.as_bytes() == SEC_CAP_XATTR;
        let is_acl = name.as_bytes() == acl::ACCESS || name.as_bytes() == acl::DEFAULT;
        let caller = (req.uid(), req.gid(), req.pid());
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            let res = this.with_vol(Op::Setxattr, |v| {
                let r = inode_of(v, ino)?;
                protected::check_immutable_or_append(v, r)?;
                if is_acl {
                    if let Some(i) = set_acl(v, r, name.as_bytes(), &value, caller)? {
                        lock_privs(&privs).note_inode(r.ino, &i);
                    }
                    return Ok(());
                }
                v.set_xattr(r, name.as_bytes(), &value, flags as u32)
                    .map_err(e)?;
                if is_sec_cap {
                    lock_privs(&privs).note_may_have_cap(r.ino);
                }
                Ok(())
            });
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    fn getxattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        name: &OsStr,
        size: u32,
        reply: ReplyXattr,
    ) {
        let name = name.to_owned();
        self.dispatch(move |this| match this.getxattr_body(ino, name.as_bytes()) {
            Ok(val) if size == 0 => reply.size(val.len() as u32),
            Ok(val) if val.len() > size as usize => reply.error(ERANGE),
            Ok(val) => reply.data(&val),
            Err(code) => reply.error(code),
        });
    }

    fn listxattr(&mut self, req: &Request<'_>, ino: u64, size: u32, reply: ReplyXattr) {
        let admin = req.uid() == 0;
        self.dispatch(move |this| match this.listxattr_body(ino, admin) {
            Ok(buf) if size == 0 => reply.size(buf.len() as u32),
            Ok(buf) if buf.len() > size as usize => reply.error(ERANGE),
            Ok(buf) => reply.data(&buf),
            Err(code) => reply.error(code),
        });
    }

    fn removexattr(&mut self, _req: &Request<'_>, ino: u64, name: &OsStr, reply: ReplyEmpty) {
        let acls = self.posix_acl.load(Ordering::Relaxed);
        if let Err(code) = reserved_xattr(name, acls) {
            reply.error(code);
            return;
        }
        let name = name.to_owned();
        let is_sec_cap = name.as_bytes() == SEC_CAP_XATTR;
        let is_acl = name.as_bytes() == acl::ACCESS || name.as_bytes() == acl::DEFAULT;
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            let res = this.with_vol(Op::Removexattr, |v| {
                let r = inode_of(v, ino)?;
                protected::check_immutable_or_append(v, r)?;
                let res = v.remove_xattr(r, name.as_bytes());
                // No ACL is what the caller wants.
                if is_acl && matches!(res, Err(NxfsError::NoData)) {
                    return Ok(());
                }
                if is_sec_cap && matches!(res, Ok(()) | Err(NxfsError::NoData)) {
                    lock_privs(&privs).note_no_cap(r.ino);
                }
                res.map_err(e)
            });
            match res {
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    fn create(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let uid = req.uid();
        let gid = req.gid();
        self.create_body(
            parent,
            name.as_bytes(),
            mode,
            umask,
            (uid, gid),
            flags,
            reply,
        );
    }

    fn fallocate(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        length: i64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let (Ok(off), Ok(len)) = (u64::try_from(offset), u64::try_from(length)) else {
            reply.error(EINVAL);
            return;
        };
        let req_uid = req.uid();
        let killpriv = self.handle_killpriv.load(Ordering::Relaxed);
        let flags = self.handle_flags(fh).unwrap_or(0);
        self.dispatch(move |this| {
            let privs = Arc::clone(&this.privs);
            let res = this.with_vol(Op::Fallocate, |v| {
                let r = inode_of(v, ino)?;
                protected::check_fallocate(v, r, mode)?;
                strip_privileges_then(
                    v,
                    &privs,
                    r,
                    killpriv && len > 0,
                    killpriv && len > 0 && req_uid != 0,
                    |v| v.fallocate(r, mode as u32, off, len).map_err(e),
                )?;
                commit_if_sync(v, flags)
            });
            this.tell_cleared();
            match res {
                // The kernel drops its pages of a range set to zero.
                Ok(()) => reply.ok(),
                Err(code) => reply.error(code),
            }
        });
    }

    /// The attributes of `chattr` and `lsattr`. Linux checks who may change them, asks
    /// for the `fsxattr` first, and gives `c`, `i` and `a` back.
    fn ioctl(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: u32,
        cmd: u32,
        in_data: &[u8],
        out_size: u32,
        reply: ReplyIoctl,
    ) {
        let uid = req.uid();
        let in_data = in_data.to_vec();
        self.dispatch(
            move |this| match this.ioctl_body((ino, fh), uid, cmd, &in_data, out_size) {
                Ok(data) => reply.ioctl(0, &data),
                Err(code) => reply.error(code),
            },
        );
    }

    fn lseek(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        self.dispatch(move |this| {
            let answer = move |fs: &mut Nxfs<D>, reply: ReplyLseek| match fs
                .lseek_body(ino, offset, whence)
            {
                Ok(o) => reply.offset(o as i64),
                Err(code) => reply.error(code),
            };
            if !this.open_for_writing(engine_ino(ino)) {
                answer(this, reply);
                return;
            }
            // The kernel may still hold newer data than the engine and
            // does not write it back before asking, so a "hole" could be
            // data and a copy would silently lose it. Make it write the
            // file back first. Only the notifier thread may wait for
            // that (see `serve`): the writes need this thread.
            // The kernel does not say if one of them fails.
            let mut fs = this.worker();
            let before = lock_failed(&this.failed_writes).count;
            let job = Inval {
                ino: engine_ino(ino),
                off: 0,
                len: 0,
                then: Some(Box::new(move |flushed| {
                    let failed = lock_failed(&fs.failed_writes).since(before, engine_ino(ino));
                    if flushed && !failed {
                        answer(&mut fs, reply);
                    } else {
                        reply.error(libc::EIO);
                    }
                })),
            };
            if let Err(std::sync::mpsc::SendError(job)) = this.inval.send(job)
                && let Some(then) = job.then
            {
                then(false);
            }
        });
    }
}
