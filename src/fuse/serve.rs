// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

#[allow(clippy::too_many_arguments)]
pub fn serve<D: BlockDevice + Send + Sync + 'static>(
    mut v: Volume<D>,
    mountpoint: &str,
    ro: bool,
    allow_other: AllowOtherMode,
    vfs: VfsMountFlags,
    durability: Durability,
    commit_every: Option<Duration>,
    threads: usize,
    negative_ttl: Duration,
    attr_ttl: Duration,
    writeback: bool,
    control: &ControlSocketOpt,
    rebuild: Option<RebuildStep<D>>,
) -> Result<(), String> {
    // SAFETY: ignoring SIGPIPE ensures a disconnected control-socket client
    // returns EPIPE instead of terminating the FUSE mount daemon.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let signals = Signals::block();
    // Before the mount: afterwards the path leads into it.
    let canonical = std::fs::canonicalize(mountpoint).unwrap_or_else(|_| PathBuf::from(mountpoint));
    if v.needs_remount() {
        eprintln!(
            "nxfs: WARNING: the device failed to write during the mount; mounted \
             read-only, and fsync fails until a mount can write the newest commit again"
        );
    }
    if let Some(why) = v.why_read_only() {
        eprintln!("nxfs: WARNING: mounted read-only: {why}");
    } else if !ro && v.is_read_only() {
        eprintln!("nxfs: WARNING: mounted read-only: the subvolume is read-only");
    }
    if v.damaged_pending() > 0 {
        eprintln!(
            "nxfs: WARNING: {} deleted files or subvolumes are damaged and keep their \
             space; run nxfs fsck",
            v.damaged_pending()
        );
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let is_root = unsafe { libc::geteuid() == 0 };
    // A volume the engine mounted read-only (unknown ro_compat feature,
    // degraded pool, read-only subvolume, ...) is mounted
    // read-only for the kernel too.
    // The volume itself can still change below a mounted read-only snapshot:
    // subvolumes are deleted, and their space is freed.
    let idle = v.is_volume_read_only();
    let ro = ro || v.is_read_only();
    if !idle {
        v.set_durability(durability).map_err(super::super::err)?;
    }
    let unmounting = Arc::new(AtomicBool::new(false));
    let bound_ctl = BoundControl::bind(mountpoint, control, Arc::clone(&unmounting))?;
    let socket = bound_ctl.as_ref().map(|b| Arc::clone(&b.file));
    let options = build_mount_options(ro, is_root, allow_other, v.atime_mode(), vfs);
    let vol: Shared<D> = Arc::new(VolLock::new(Some(v)));
    let stats = Arc::new(FuseStats::from_env());
    let privs = Arc::new(Mutex::new(PrivCache::default()));
    let handle_killpriv = Arc::new(AtomicBool::new(false));
    let handles = Arc::new(Mutex::new(HashMap::new()));
    let next_handle = Arc::new(AtomicU64::new(1));
    let pool = (threads > 1).then(|| Arc::new(Pool::new(threads)));
    let committer = if idle {
        None
    } else {
        commit_every
            .map(|every| Committer::start(Arc::clone(&vol), every, Some(Arc::clone(&stats))))
    };
    let unmount_failed = Arc::new(AtomicBool::new(false));
    // Cache invalidations go through a dedicated thread: the kernel's
    // invalidation can wait for a page lock held by a request that only
    // a request handler can answer, so a handler must never send one.
    let (inval_tx, inval_rx) = std::sync::mpsc::channel::<Inval>();
    let attr_notifier = Arc::new(OnceLock::new());
    let (flush_tx, open_files) = (inval_tx.clone(), Arc::clone(&handles));
    let failed_writes = Arc::new(Mutex::new(FailedWrites::default()));
    let failed_at_end = Arc::clone(&failed_writes);
    let to_write_back = (
        Arc::clone(&open_files),
        flush_tx.clone(),
        Arc::clone(&failed_writes),
    );
    let closing_now = Arc::new(AtomicBool::new(false));
    let session = fuser::Session::new(
        Nxfs {
            vol: Arc::clone(&vol),
            stats: Arc::clone(&stats),
            privs,
            handle_killpriv,
            posix_acl: Arc::default(),
            handles,
            next_handle,
            moved: Arc::default(),
            pool: pool.clone(),
            unmount_failed: Arc::clone(&unmount_failed),
            unmounting: Arc::clone(&unmounting),
            negative_ttl,
            attr_ttl,
            inval: inval_tx,
            notifier: Arc::clone(&attr_notifier),
            writeback,
            dir_sync: vfs.dir_sync && durability != Durability::PerCall,
            failed_writes: Arc::clone(&failed_writes),
            closing_now: Arc::clone(&closing_now),
        },
        Path::new(mountpoint),
        &options,
    );
    let mut ctl_server = None;
    let forced = Arc::new(AtomicBool::new(false));
    let mut guard = None;
    let mut rebuilder = None;
    let res = match session {
        Ok(mut session) => {
            let connection = Connection::of(&canonical).map(Arc::new);
            guard = connection.as_deref().and_then(Guard::start);
            let watched = match &connection {
                None => {
                    signals.unblock();
                    Err(io::Error::other("the mount is not in the mount table"))
                }
                Some(conn) => {
                    let (vol, failed) = (Arc::clone(&vol), Arc::clone(&unmount_failed));
                    let closing = Arc::clone(&unmounting);
                    let (open, jobs) = (Arc::clone(&open_files), flush_tx);
                    let counted = Arc::clone(&failed_writes);
                    Shutdown {
                        connection: Arc::clone(conn),
                        ended: Arc::clone(&unmounting),
                        forced: Arc::clone(&forced),
                        failed_writes: Box::new(move || lock_failed(&counted).signal()),
                        flush: Box::new(move |failed, wait, stop| {
                            closing_now.store(true, Ordering::Release);
                            flush_open_files(&open, &jobs, wait, stop)
                                && lock_failed(&failed_writes).count == failed
                                && !lock_failed(&failed_writes).lost_at_end()
                        }),
                        close: Box::new(move || {
                            closing.store(true, Ordering::Release);
                            take_and_close(&vol, &failed);
                        }),
                        leave: Box::new(move || {
                            if let Some(socket) = &socket {
                                socket.remove();
                            }
                        }),
                        unsaved: Arc::clone(&unmount_failed),
                    }
                    .watch(signals)
                }
            };
            if let Err(err) = watched {
                eprintln!("nxfs: WARNING: signals will not unmount cleanly: {err}");
            }
            let _ = attr_notifier.set(session.notifier());
            let notifier = session.notifier();
            let conn = connection.clone();
            let spawned = std::thread::Builder::new()
                .name("nxfs-inval".into())
                .spawn(move || {
                    for Inval {
                        ino,
                        off,
                        len,
                        then,
                    } in inval_rx
                    {
                        let inval = || notifier.inval_inode(fuse_ino(ino), off, len);
                        let res = match &conn {
                            Some(conn) => conn.asking(inval),
                            None => Some(inval()),
                        };
                        let ok = match res {
                            Some(Ok(())) => true,
                            None => false,
                            // The kernel has nothing of this file.
                            Some(Err(err)) if err.raw_os_error() == Some(libc::ENOENT) => true,
                            Some(Err(err)) => {
                                eprintln!("nxfs: cannot invalidate inode {ino}: {err}");
                                false
                            }
                        };
                        if let Some(then) = then {
                            then(ok);
                        }
                    }
                });
            if let Err(err) = spawned {
                Err(err)
            } else {
                if let Some(bound) = bound_ctl {
                    let (conn, stopping) = (connection.clone(), Arc::clone(&unmounting));
                    let (open, jobs, failed) = to_write_back;
                    let write_back = move || {
                        let Some(conn) = &conn else {
                            return Err(io::Error::other("the mount is not in the mount table"));
                        };
                        let before = lock_failed(&failed).count;
                        // This sends all writes at once, but Linux 7.0
                        // does not wait for the answers. Only open files
                        // can have some left: closing waits.
                        conn.write_back()?;
                        let stop = || stopping.load(Ordering::Acquire);
                        if !flush_open_files(&open, &jobs, SNAPSHOT_WRITE_BACK, &stop) {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        if lock_failed(&failed).count != before {
                            return Err(io::Error::other("a write failed"));
                        }
                        Ok(())
                    };
                    match bound.start(Arc::clone(&vol), Arc::new(write_back)) {
                        Ok(srv) => ctl_server = Some(srv),
                        Err(err) => {
                            eprintln!(
                                "nxfs: WARNING: failed to start control socket thread: {err}"
                            );
                        }
                    }
                }
                if let Some(step) = rebuild.filter(|_| !idle) {
                    let tell = |line: &str| eprintln!("nxfs: {line}");
                    tell("the rebuild goes on while the pool is mounted");
                    rebuilder = Some(Rebuilder::start(Arc::clone(&vol), step, tell));
                }
                let mut res = or_unmounted(session.run());
                if forced.load(Ordering::Acquire) {
                    // The connection was ended on purpose, after the
                    // volume was closed (`Shutdown`). The mount may
                    // still be in its place.
                    if let Some(conn) = &connection {
                        conn.detach();
                    }
                    res = Ok(());
                }
                if res.is_ok() {
                    // `run` returns Ok only once the kernel has ended
                    // the connection (unmounted). fuser 0.14's mount
                    // drop then misreads the dead connection as still
                    // mounted and unmounts the mountpoint path again,
                    // after the final commit in `destroy`, which can
                    // remove a new filesystem mounted there meanwhile.
                    // Skip that drop; the volume is closed below via
                    // `leftover` since `destroy` did not run.
                    std::mem::forget(session);
                }
                res
            }
        }
        Err(err) => Err(err),
    };
    // The connection is over: nothing is left to guard.
    drop(guard);
    unmounting.store(true, Ordering::Release);
    if let Some(ctl) = ctl_server {
        ctl.stop();
    }
    if let Some(r) = rebuilder {
        r.stop();
    }
    if let Some(c) = committer {
        c.stop();
    }
    if let Some(pool) = &pool {
        pool.drain();
    }
    // The kernel has written everything back by now, and told nobody if a
    // write failed.
    if lock_failed(&failed_at_end).lost_at_end() {
        unmount_failed.store(true, Ordering::Relaxed);
    }
    take_and_close(&vol, &unmount_failed);
    stats.print_once();
    res.map_err(|e| format!("Failed to mount: {e}"))?;
    if unmount_failed.load(Ordering::Relaxed) {
        return Err("nxfs mount: the last changes were not saved".into());
    }
    Ok(())
}

/// The kernel ends a connection with `ENODEV`, or, when it does so just as the
/// daemon takes a request, with `ECONNABORTED` (`fuse_dev_do_read`): the mount
/// is gone in both cases. fuser takes only the first for an unmount.
pub(super) fn or_unmounted(res: io::Result<()>) -> io::Result<()> {
    match res {
        Err(err) if err.raw_os_error() == Some(libc::ECONNABORTED) => Ok(()),
        res => res,
    }
}

/// Commit everything and record the clean unmount. FUSE gives `destroy`
/// no way to return an error, so a failure is kept in `failed`, and
/// `serve` turns it into the process's exit status.
pub(super) fn close_volume<D: BlockDevice>(mut v: Volume<D>, failed: &AtomicBool) {
    // The clean-unmount commit carries the current time.
    let _ = v.set_now(super::super::clock());
    if v.commit_batch().is_ok() {
        discard_rest(&mut v);
    }
    if let Err(err) = v.unmount() {
        failed.store(true, Ordering::Relaxed);
        eprintln!("nxfs: unmount failed: {err}");
    }
}

/// Close the volume if it is still open. The lock is held until it is
/// closed: whoever finds it closed may end the process.
pub(super) fn take_and_close<D: BlockDevice>(vol: &Shared<D>, failed: &AtomicBool) {
    match vol.write() {
        Ok(mut open) => {
            if let Some(v) = open.take() {
                // (A read-only mount has no tick that tells them.)
                faults::tell(faults::take(&v));
                close_volume(v, failed);
            }
        }
        // A call ended in a panic, perhaps in the middle of a change: what
        // is not committed yet must not be. The last commit is whole.
        Err(p) => {
            if p.into_inner().take().is_some() {
                failed.store(true, Ordering::Relaxed);
                eprintln!(
                    "nxfs: closed after an internal error; \
                     the changes since the last commit are not saved"
                );
            }
        }
    }
}
