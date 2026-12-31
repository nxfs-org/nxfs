// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use nxfs::engine::store::Fault;

pub(super) struct Nxfs<D: BlockDevice> {
    /// `None` after `destroy` (clean unmount).
    pub(super) vol: Shared<D>,
    pub(super) stats: Arc<FuseStats>,
    /// Always acquired after `vol` (never across engine calls or before `vol`).
    pub(super) privs: Arc<Mutex<PrivCache>>,
    pub(super) handle_killpriv: Arc<AtomicBool>,
    /// Whether the kernel handles POSIX ACLs (since Linux 4.9).
    pub(super) posix_acl: Arc<AtomicBool>,
    pub(super) handles: Arc<Mutex<HashMap<u64, (u64, i32)>>>,
    pub(super) next_handle: Arc<AtomicU64>,
    pub(super) moved: Arc<Mutex<MovedDirs>>,
    pub(super) pool: Option<Arc<Pool>>,
    /// Set when the final commit failed (`close_volume`).
    pub(super) unmount_failed: Arc<AtomicBool>,
    /// Set once unmount begins (`destroy` / `serve` teardown) so active
    /// control-socket sends stop promptly at the next step.
    pub(super) unmounting: Arc<AtomicBool>,
    pub(super) negative_ttl: Duration,
    pub(super) attr_ttl: Duration,
    pub(super) inval: std::sync::mpsc::Sender<Inval>,
    /// For notices that must reach the kernel before a reply does.
    pub(super) notifier: Arc<OnceLock<fuser::Notifier>>,
    pub(super) writeback: bool,
    /// `-o dirsync` in batched mode: directory changes commit at once.
    pub(super) dir_sync: bool,
    pub(super) failed_writes: Arc<Mutex<FailedWrites>>,
    /// The mount is being closed while programs use it: the kernel will
    /// not send the file times it keeps any more.
    pub(super) closing_now: Arc<AtomicBool>,
}

/// Whether the kernel may keep the inode's cached pages (or listing) for
/// a new open. Reads served from that cache never reach the engine, so
/// when a read now would update the atime the cache is dropped instead:
/// always under `strictatime`, only while an update is due under
/// `relatime`, never under `noatime` or on a read-only mount.
pub(super) fn keep_cache_on_open<D: BlockDevice>(
    v: &Volume<D>,
    r: InodeRef,
    is_dir: bool,
) -> Result<bool, i32> {
    Ok(!v.atime_due(r, is_dir, super::super::clock()).map_err(e)?)
}

/// Directories that got another parent since they were last opened. The
/// kernel may still have their listing, in which ".." is the old parent;
/// a move changes neither the time nor the version it goes by.
#[derive(Default)]
pub(super) struct MovedDirs {
    dirs: std::collections::HashSet<u64>,
    /// Too many to remember: no directory keeps its listing any more.
    pub(super) all: bool,
}

impl MovedDirs {
    pub(super) const MOST: usize = 65_536;

    pub(super) fn add(&mut self, ino: u64) {
        if self.dirs.len() >= Self::MOST {
            self.dirs = std::collections::HashSet::new();
            self.all = true;
        }
        if !self.all {
            self.dirs.insert(ino);
        }
    }

    /// Whether `ino` may have moved since the last call.
    pub(super) fn take(&mut self, ino: u64) -> bool {
        self.all || self.dirs.remove(&ino)
    }
}

/// The bad blocks behind an I/O error. (Those of which another copy was good are told
/// by the next tick.)
fn bad_blocks<D: BlockDevice, T>(v: &Volume<D>, res: &Result<T, i32>) -> Vec<Fault> {
    match res {
        Err(libc::EIO | libc::EILSEQ) => faults::take(v),
        _ => Vec::new(),
    }
}

impl<D: BlockDevice + Send + Sync + 'static> Nxfs<D> {
    /// Run a request on the session thread, even with a worker pool.
    /// Write-locked requests run one at a time anyway; handing them to a
    /// worker only added a thread wake-up and moved the volume's hot
    /// state between cores (single-client create/unlink were 30-47%
    /// slower that way).
    pub(super) fn dispatch<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Nxfs<D>) + Send + 'static,
    {
        f(self);
    }

    /// Run a file read: on a pool worker when there is a pool, so reads
    /// from several clients run at once under the read lock. Other
    /// read-locked requests (lookup, getattr, readlink, readdir,
    /// readdirplus) use `dispatch`: they take microseconds, a hand-off to
    /// a worker costs about as much, and pooling them measured slower for
    /// one client and no faster for several.
    pub(super) fn dispatch_shared<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Nxfs<D>) + Send + 'static,
    {
        if self.pool.is_none() {
            f(self);
            return;
        }
        let mut worker = self.worker();
        self.pool
            .as_ref()
            .expect("pool checked above")
            .submit(Box::new(move || f(&mut worker)));
    }

    /// The state a request needs off the session thread.
    pub(super) fn worker(&self) -> Nxfs<D> {
        Nxfs {
            vol: Arc::clone(&self.vol),
            stats: Arc::clone(&self.stats),
            privs: Arc::clone(&self.privs),
            handle_killpriv: Arc::clone(&self.handle_killpriv),
            posix_acl: Arc::clone(&self.posix_acl),
            handles: Arc::clone(&self.handles),
            next_handle: Arc::clone(&self.next_handle),
            moved: Arc::clone(&self.moved),
            pool: None,
            unmount_failed: Arc::clone(&self.unmount_failed),
            unmounting: Arc::clone(&self.unmounting),
            negative_ttl: self.negative_ttl,
            attr_ttl: self.attr_ttl,
            inval: self.inval.clone(),
            notifier: Arc::clone(&self.notifier),
            writeback: self.writeback,
            dir_sync: self.dir_sync,
            failed_writes: Arc::clone(&self.failed_writes),
            closing_now: Arc::clone(&self.closing_now),
        }
    }

    /// After a call that may have cleared set-id bits, before its reply:
    /// have the kernel forget the file's cached attributes. Without the
    /// range that would drop pages this waits for no page and no call.
    pub(super) fn tell_cleared(&self) {
        if let Some(ino) = CLEARED_SET_ID.take()
            && let Some(n) = self.notifier.get()
        {
            // An error means that the kernel does not have the inode.
            let _ = n.inval_inode(fuse_ino(ino), -1, 0);
        }
    }

    /// The flags that an open file has been opened with.
    pub(super) fn handle_flags(&self, fh: u64) -> Option<i32> {
        let handles = self.handles.lock().unwrap_or_else(|p| p.into_inner());
        handles.get(&fh).map(|h| h.1)
    }

    /// Whether any open handle of `ino` (number) can write. Only then
    /// can the kernel hold file data the engine has not seen: through a
    /// shared memory map, which keeps its handle open and is written back
    /// when it is unmapped, or, with `-o writeback`, through plain writes,
    /// which closing writes back.
    pub(super) fn open_for_writing(&self, ino: u64) -> bool {
        self.handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .any(|&(i, flags)| i == ino && flags & libc::O_ACCMODE != libc::O_RDONLY)
    }

    /// Attributes for a reply. A regular file that may hold data the
    /// engine has not seen never shows 0 blocks: programs such as
    /// `tar -S` take 0 blocks for "all hole" and skip the contents.
    /// With `-o writeback` the size may be behind as well.
    pub(super) fn attr(&self, ino: u64, i: &InodeItem) -> FileAttr {
        let mut a = attr(ino, i);
        if a.blocks == 0 && a.kind == FileType::RegularFile && (a.size > 0 || self.writeback) {
            a.blocks = 1;
        }
        a
    }

    pub(super) fn lookup_body(&mut self, parent: u64, name: &[u8], reply: ReplyEntry) {
        let privs = Arc::clone(&self.privs);
        let res = self.with_vol_read(Op::Lookup, |v| {
            let r = resolve_lookup(v, parent, name)?;
            let i = v.getattr_shared(r).map_err(e)?;
            lock_privs(&privs).note_inode(r.ino, &i);
            Ok((r, i))
        });
        match res {
            Ok((r, i)) => reply.entry(&self.attr_ttl, &self.attr(r.ino, &i), r.generation),
            Err(libc::ENOENT) if !self.negative_ttl.is_zero() => {
                reply.entry(&self.negative_ttl, &negative_attr(), 0)
            }
            Err(code) => reply.error(code),
        }
    }

    pub(super) fn unlink_body(&mut self, parent: u64, name: &[u8], reply: ReplyEmpty) {
        let res = self.with_vol(Op::Unlink, |v| {
            let p = inode_of(v, parent)?;
            protected::check_remove(v, p, name)?;
            v.unlink(p, name).map_err(e)
        });
        match res {
            Ok(()) => reply.ok(),
            Err(code) => reply.error(code),
        }
    }

    /// `creator`: the user and group of the process, who own a whiteout.
    pub(super) fn rename_body(
        &mut self,
        (parent, name): (u64, &[u8]),
        (newparent, newname): (u64, &[u8]),
        flags: u32,
        creator: (u32, u32),
        reply: ReplyEmpty,
    ) {
        let moved = Arc::clone(&self.moved);
        let mut new_parent = Vec::new();
        let res = self.with_vol(Op::Rename, |v| {
            let p = inode_of(v, parent)?;
            let np = if newparent == parent {
                p
            } else {
                inode_of(v, newparent)?
            };
            let ((src, src_dir), dst) = protected::check_rename(v, p, name, np, newname, flags)?;
            if flags & RENAME_WHITEOUT != 0 {
                v.set_creator(creator.0, creator.1);
            }
            v.rename(p, name, np, newname, flags).map_err(e)?;
            if p.ino != np.ino {
                let mut moved = moved.lock().unwrap_or_else(|p| p.into_inner());
                // After an exchange there is something at the old place, too.
                if src_dir {
                    moved.add(src.ino);
                    new_parent.push(src.ino);
                }
                if flags & RENAME_EXCHANGE != 0
                    && let Some((dst, dst_dir)) = dst
                    && dst_dir
                {
                    moved.add(dst.ino);
                    new_parent.push(dst.ino);
                }
            }
            Ok(())
        });
        if let Err(code) = res {
            reply.error(code);
            return;
        }
        let Some(last) = new_parent.pop() else {
            reply.ok();
            return;
        };
        // A program that has a moved directory open may start its listing
        // again, which the kernel has: it is dropped before the reply. Only
        // the notifier thread may do that (see `serve`).
        let job = |ino, then| Inval {
            ino,
            off: 0,
            len: 0,
            then,
        };
        for ino in new_parent {
            let _ = self.inval.send(job(ino, None));
        }
        let answer = job(last, Some(Box::new(move |_| reply.ok())));
        if let Err(std::sync::mpsc::SendError(job)) = self.inval.send(answer)
            && let Some(then) = job.then
        {
            then(false);
        }
    }

    pub(super) fn write_body(
        &mut self,
        ino: u64,
        off: u64,
        data: &[u8],
        write_flags: u32,
        reply: ReplyWrite,
    ) {
        let killpriv = self.handle_killpriv.load(Ordering::Relaxed);
        let privs = Arc::clone(&self.privs);
        let cached = write_flags & FUSE_WRITE_CACHE != 0;
        let from_cache = self.writeback && cached && !self.closing_now.load(Ordering::Acquire);
        let res = self.with_vol_bytes(Op::Write, |v| {
            let r = inode_of(v, ino)?;
            v.set_client_keeps_times(from_cache);
            let kill = write_flags & FUSE_WRITE_KILL_PRIV != 0;
            let n = match cached {
                true => write_cached_after_privilege_strip(v, &privs, r, off, data, killpriv, kill),
                false => write_after_privilege_strip(v, &privs, r, off, data, killpriv, kill),
            };
            v.set_client_keeps_times(false);
            let n = n?;
            Ok((n, n as u64))
        });
        self.tell_cleared();
        if cached && let Err(code) = res {
            // Before the reply: whoever waits for the write looks then.
            let log = lock_failed(&self.failed_writes).add(engine_ino(ino));
            if log {
                eprintln!(
                    "nxfs: inode {}: changes in memory could not be saved: {}. They are lost \
                     unless the program writes them again; other files may be affected too",
                    engine_ino(ino),
                    io::Error::from_raw_os_error(code)
                );
            }
        }
        match res {
            Ok(n) => reply.written(n as u32),
            Err(code) => reply.error(code),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_body(
        &mut self,
        parent: u64,
        name: &[u8],
        mode: u32,
        umask: u32,
        creator: (u32, u32),
        flags: i32,
        reply: ReplyCreate,
    ) {
        let privs = Arc::clone(&self.privs);
        let res = self.with_vol(Op::Create, |v| {
            let p = inode_of(v, parent)?;
            protected::check_create(v, p)?;
            v.set_creator(creator.0, creator.1);
            let na = new_entry_acls(v, p, mode, umask, false)?;
            let (r, i) = if na.access.is_none() {
                v.create_open(p, name, na.mode & 0o7777).map_err(e)?
            } else {
                let r = na.create(v, |v| v.create(p, name, na.mode & 0o7777))?;
                v.open(r).map_err(e)?;
                (r, v.getattr(r).map_err(e)?)
            };
            let mut pc = lock_privs(&privs);
            pc.note_mode(r.ino, i.mode);
            pc.note_no_cap(r.ino);
            Ok((r, i))
        });
        match res {
            Ok((r, i)) => {
                let fh = self.next_handle.fetch_add(1, Ordering::Relaxed);
                self.handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(fh, (r.ino, flags | libc::O_CREAT));
                reply.created(
                    &self.attr_ttl,
                    &self.attr(r.ino, &i),
                    r.generation,
                    fh,
                    FOPEN_KEEP_CACHE,
                )
            }
            Err(code) => reply.error(code),
        }
    }

    /// Run `f` under the volume write lock with the clock refreshed to now.
    /// Poisoned locks and unmounted volumes map to `EIO`; the lock is
    /// always released before returning so `reply.*` is never called under it.
    pub(super) fn with_vol<T>(
        &mut self,
        op: Op,
        f: impl FnOnce(&mut Volume<D>) -> Result<T, i32>,
    ) -> Result<T, i32> {
        self.with_vol_bytes(op, |v| f(v).map(|val| (val, 0)))
    }

    fn lock_timed<T>(
        vol: &Shared<D>,
        enabled: bool,
        wait: &mut Duration,
        work: &mut Duration,
        f: impl FnOnce(&mut Volume<D>) -> Result<T, i32>,
    ) -> Result<T, i32> {
        if !enabled {
            let mut guard = vol.write().map_err(|_| libc::EIO)?;
            let v = guard.as_mut().ok_or(libc::EIO)?;
            let _ = v.set_now(super::super::clock());
            let res = f(v);
            let bad = bad_blocks(v, &res);
            drop(guard);
            faults::tell(bad);
            return res;
        }
        let t0 = Instant::now();
        let mut guard = vol.write().map_err(|_| libc::EIO)?;
        let t1 = Instant::now();
        let v = guard.as_mut().ok_or(libc::EIO)?;
        let _ = v.set_now(super::super::clock());
        let res = f(v);
        let bad = bad_blocks(v, &res);
        let t2 = Instant::now();
        drop(guard);
        faults::tell(bad);
        *wait += t1.duration_since(t0);
        *work += t2.duration_since(t1);
        res
    }

    pub(super) fn with_vol_bytes<T>(
        &mut self,
        op: Op,
        f: impl FnOnce(&mut Volume<D>) -> Result<(T, u64), i32>,
    ) -> Result<T, i32> {
        let enabled = self.stats.is_enabled();
        let (mut wait, mut work) = (Duration::ZERO, Duration::ZERO);
        let commit = self.dir_sync && op.changes_a_directory();
        let f = |v: &mut Volume<D>| {
            let res = f(v)?;
            if commit {
                v.commit_batch().map_err(e)?;
            }
            Ok(res)
        };
        let res = Self::lock_timed(&self.vol, enabled, &mut wait, &mut work, f);
        if enabled {
            let bytes = res.as_ref().map_or(0, |(_, b)| *b);
            self.stats.record(op, wait, work, bytes);
        }
        res.map(|(val, _)| val)
    }

    /// Like `lock_timed`, under the read lock: several readers run at
    /// once. The volume clock is not refreshed (that needs the write
    /// lock); readers that judge atime pass `clock()` themselves.
    fn lock_timed_read<T>(
        vol: &Shared<D>,
        enabled: bool,
        wait: &mut Duration,
        work: &mut Duration,
        f: impl FnOnce(&Volume<D>) -> Result<T, i32>,
    ) -> Result<T, i32> {
        if !enabled {
            let guard = vol.read().map_err(|_| libc::EIO)?;
            let v = guard.as_ref().ok_or(libc::EIO)?;
            let res = f(v);
            let bad = bad_blocks(v, &res);
            drop(guard);
            faults::tell(bad);
            return res;
        }
        let t0 = Instant::now();
        let guard = vol.read().map_err(|_| libc::EIO)?;
        let t1 = Instant::now();
        let v = guard.as_ref().ok_or(libc::EIO)?;
        let res = f(v);
        let bad = bad_blocks(v, &res);
        let t2 = Instant::now();
        drop(guard);
        faults::tell(bad);
        *wait += t1.duration_since(t0);
        *work += t2.duration_since(t1);
        res
    }

    /// `with_vol` for reads: under the read lock (`lock_timed_read`).
    pub(super) fn with_vol_read<T>(
        &mut self,
        op: Op,
        f: impl FnOnce(&Volume<D>) -> Result<T, i32>,
    ) -> Result<T, i32> {
        self.with_vol_read_bytes(op, |v| f(v).map(|val| (val, 0)))
    }

    pub(super) fn getxattr_body(&mut self, ino: u64, name: &[u8]) -> Result<Vec<u8>, i32> {
        known_xattr(name, self.posix_acl.load(Ordering::Relaxed))?;
        let is_sec_cap = name == SEC_CAP_XATTR;
        let privs = Arc::clone(&self.privs);
        self.with_vol_read(Op::Getxattr, |v| {
            let r = inode_of(v, ino)?;
            match v.get_xattr_shared(r, name) {
                Ok(val) => Ok(val),
                Err(NxfsError::NoData) => {
                    if is_sec_cap {
                        lock_privs(&privs).note_no_cap(r.ino);
                    }
                    Err(e(NxfsError::NoData))
                }
                Err(err) => Err(e(err)),
            }
        })
    }

    /// `trusted.*` names are for the administrator, as on other file systems.
    pub(super) fn listxattr_body(&mut self, ino: u64, admin: bool) -> Result<Vec<u8>, i32> {
        let mut buf = Vec::new();
        let acls = self.posix_acl.load(Ordering::Relaxed);
        self.with_vol_read(Op::Listxattr, |v| {
            let r = inode_of(v, ino)?;
            v.list_xattr_visit_shared(r, |n| {
                if known_xattr(n, acls).is_ok() && (admin || !n.starts_with(b"trusted.")) {
                    buf.extend_from_slice(n);
                    buf.push(0);
                }
                // Linux passes on no longer list: it answers `E2BIG`
                // itself, and a file can have any number of names.
                buf.len() <= XATTR_LIST_MAX
            })
            .map_err(e)
        })?;
        Ok(buf)
    }

    pub(super) fn lseek_body(&mut self, ino: u64, offset: i64, whence: i32) -> Result<u64, i32> {
        // Linux returns ENXIO for SEEK_DATA/SEEK_HOLE with a negative
        // offset (lseek(2); xfstests generic/448).
        let Ok(off) = u64::try_from(offset) else {
            return Err(match whence {
                libc::SEEK_DATA | libc::SEEK_HOLE => libc::ENXIO,
                _ => EINVAL,
            });
        };
        self.with_vol_read(Op::Lseek, |v| {
            let r = inode_of(v, ino)?;
            match whence {
                libc::SEEK_DATA => v.seek_data_shared(r, off).map_err(e),
                libc::SEEK_HOLE => v.seek_hole_shared(r, off).map_err(e),
                _ => Err(ENOSYS),
            }
        })
    }

    pub(super) fn statfs_body(&mut self) -> Result<(u64, u64, u64), i32> {
        self.with_vol_read(Op::Statfs, |v| {
            let (total, used, _) = v.statfs();
            let total = total.saturating_add(v.store.growable());
            let free = total.saturating_sub(used);
            // Available to ordinary writes: the reserve excluded.
            Ok((total, free, v.store.data_available()))
        })
    }

    pub(super) fn with_vol_read_bytes<T>(
        &mut self,
        op: Op,
        f: impl FnOnce(&Volume<D>) -> Result<(T, u64), i32>,
    ) -> Result<T, i32> {
        let enabled = self.stats.is_enabled();
        let (mut wait, mut work) = (Duration::ZERO, Duration::ZERO);
        let res = Self::lock_timed_read(&self.vol, enabled, &mut wait, &mut work, f);
        if enabled {
            let bytes = res.as_ref().map_or(0, |(_, b)| *b);
            self.stats.record(op, wait, work, bytes);
        }
        res.map(|(val, _)| val)
    }

    /// A shared read found `r`'s atime due: write it under the write
    /// lock (the clock refreshed), as the exclusive reads do.
    pub(super) fn update_atime(&mut self, r: InodeRef, is_dir: bool) -> Result<(), i32> {
        let (mut wait, mut work) = (Duration::ZERO, Duration::ZERO);
        Self::lock_timed(&self.vol, false, &mut wait, &mut work, |v| {
            v.update_atime(r, is_dir).map(|_| ()).map_err(e)
        })
    }

    pub(super) fn readdir_body(
        &mut self,
        ino: u64,
        offset: u64,
        reply: &mut ReplyDirectory,
        enabled: bool,
        wait: &mut Duration,
        work: &mut Duration,
    ) -> Result<(), i32> {
        let dir = Self::lock_timed_read(&self.vol, enabled, wait, work, |v| inode_of(v, ino))?;
        if offset < 1 && reply.add(ino, 1, FileType::Directory, ".") {
            return Ok(());
        }
        if offset < 2 {
            let up = Self::lock_timed_read(&self.vol, enabled, wait, work, |v| {
                Ok(v.parent_of_shared(dir).unwrap_or(dir))
            })?;
            if reply.add(fuse_ino(up.ino), 2, FileType::Directory, "..") {
                return Ok(());
            }
        }
        let cookie = if offset < 3 { 0 } else { offset };
        let now = super::super::clock();
        let due = Self::lock_timed_read(&self.vol, enabled, wait, work, |v| {
            v.readdir_visit_shared(dir, cookie, usize::MAX, now, |en| {
                // Directory entries store the POSIX type (`mode >> 12`,
                // NAMESPACE.md 3), the same encoding as DT_*.
                let k = kind(u32::from(en.ty) << 12);
                Ok(!reply.add(
                    fuse_ino(en.ino),
                    en.next as i64,
                    k,
                    OsStr::from_bytes(en.name),
                ))
            })
            .map_err(e)
        })?;
        if due {
            self.update_atime(dir, true)?;
        }
        Ok(())
    }

    pub(super) fn readdirplus_body(
        &mut self,
        ino: u64,
        offset: u64,
        reply: &mut ReplyDirectoryPlus,
        enabled: bool,
        wait: &mut Duration,
        work: &mut Duration,
    ) -> Result<(), i32> {
        let mut cookie = if offset < 3 { 0 } else { offset };
        let attr_ttl = self.attr_ttl;
        let mut special = offset < 3;
        let now = super::super::clock();
        let mut due = None;
        loop {
            let (full, empty) = Self::lock_timed_read(&self.vol, enabled, wait, work, |v| {
                let dir = inode_of(v, ino)?;
                if special {
                    let dir_attr = v.getattr_shared(dir).map_err(e)?;
                    if offset < 1
                        && reply.add(
                            fuse_ino(ino),
                            1,
                            ".",
                            &TTL,
                            &self.attr(engine_ino(ino), &dir_attr),
                            0,
                        )
                    {
                        return Ok((true, false));
                    }
                    if offset < 2 {
                        // (A deleted directory has no parent. The kernel
                        // takes only the number from this entry.)
                        let up = v.parent_of_shared(dir).unwrap_or(dir);
                        let up_attr = self.attr(up.ino, &dir_attr);
                        if reply.add(fuse_ino(up.ino), 2, "..", &TTL, &up_attr, 0) {
                            return Ok((true, false));
                        }
                    }
                    special = false;
                }
                let (entries, d) = if special {
                    v.readdir_shared(dir, 0, 128, now).map_err(e)?
                } else {
                    v.readdir_shared(dir, cookie, 128, now).map_err(e)?
                };
                if d {
                    due = Some(dir);
                }
                if entries.is_empty() {
                    return Ok((false, true));
                }
                for entry in entries {
                    let next = entry.next;
                    let (attr, ttl, generation) = match v.getattr_ino_shared(entry.ino) {
                        Ok(i) => (self.attr(entry.ino, &i), attr_ttl, i.generation),
                        // Only this name fails, when a program uses it.
                        Err(_) => (unreadable_attr(entry.ino, entry.ty), Duration::ZERO, 0),
                    };
                    if reply.add(
                        attr.ino,
                        next as i64,
                        OsStr::from_bytes(&entry.name),
                        &ttl,
                        &attr,
                        generation,
                    ) {
                        cookie = next;
                        return Ok((true, false));
                    }
                    cookie = next;
                }
                Ok((false, false))
            })?;
            if full || empty {
                if let Some(dir) = due {
                    self.update_atime(dir, true)?;
                }
                return Ok(());
            }
        }
    }

    pub(super) fn reply_entry(
        &mut self,
        op: Op,
        f: impl FnOnce(&mut Volume<D>) -> Result<InodeRef, i32>,
        reply: ReplyEntry,
    ) {
        let privs = Arc::clone(&self.privs);
        let res = self.with_vol(op, |v| {
            let r = f(v)?;
            let i = v.getattr(r).map_err(e)?;
            lock_privs(&privs).note_inode(r.ino, &i);
            Ok((r, i))
        });
        match res {
            Ok((r, i)) => reply.entry(&self.attr_ttl, &self.attr(r.ino, &i), r.generation),
            Err(code) => reply.error(code),
        }
    }

    pub(super) fn fsync_ino(&mut self, op: Op, ino: u64, reply: ReplyEmpty) {
        let res = self.with_vol(op, |v| {
            let r = inode_of(v, ino)?;
            v.fsync(r).map_err(e)
        });
        match res {
            Ok(()) => reply.ok(),
            Err(code) => reply.error(code),
        }
    }
}
