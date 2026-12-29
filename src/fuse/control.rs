// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Byte budget per volume-lock acquisition during a mounted `send` (4 MiB).
pub(super) const CTL_SEND_STEP_BUDGET: usize = 4 * 1024 * 1024;

/// Maximum concurrent `send` streams served by one mounted daemon.
pub(super) const MAX_CONCURRENT_SENDS: usize = 2;

/// Nodes that an online `fsck` reads before it lets go of the shared lock. Few: on a
/// disk with moving heads each can take 10 ms, for which writers wait.
pub(super) const CTL_FSCK_STEP_BUDGET: usize = 16;

/// It goes on with the lock for this time if the nodes come quickly.
pub(super) const CTL_FSCK_HOLD: Duration = Duration::from_millis(2);

/// Maximum concurrent online metadata checks served by one mounted daemon.
pub(super) const MAX_CONCURRENT_CHECKS: usize = 1;

/// Maximum concurrent control-socket handler threads.
pub(super) const MAX_CTL_CONNS: usize = 16;

pub(super) struct AtomicDecGuard(pub(super) Arc<AtomicUsize>);

impl Drop for AtomicDecGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct SendCursorGuard<D: BlockDevice> {
    pub(super) vol: Shared<D>,
    pub(super) cur: Option<SendCursor>,
}

impl<D: BlockDevice> Drop for SendCursorGuard<D> {
    fn drop(&mut self) {
        if let Some(cur) = self.cur.take()
            && let Ok(mut guard) = self.vol.write()
            && let Some(v) = guard.as_mut()
        {
            v.send_end(cur);
        }
    }
}

pub(super) struct OnlineCheckGuard<D: BlockDevice> {
    pub(super) vol: Shared<D>,
    pub(super) cur: Option<OnlineCheckCursor>,
}

impl<D: BlockDevice> Drop for OnlineCheckGuard<D> {
    fn drop(&mut self) {
        if let Some(cur) = self.cur.take()
            && let Ok(mut guard) = self.vol.write()
            && let Some(v) = guard.as_mut()
        {
            let _ = v.check_online_end(cur);
        }
    }
}

/// Non-blocking check for whether the peer has closed or hung up the control socket.
pub(super) fn peer_disconnected(stream: &UnixStream) -> bool {
    let mut events = libc::POLLHUP | libc::POLLERR | libc::POLLIN;
    #[cfg(target_os = "linux")]
    {
        events |= libc::POLLRDHUP;
    }
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: valid pollfd pointer for 1 descriptor and timeout 0.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc <= 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if pfd.revents & libc::POLLRDHUP != 0 {
        return true;
    }
    if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
        return true;
    }
    if pfd.revents & libc::POLLIN != 0 {
        let mut byte = 0u8;
        // SAFETY: valid 1-byte buffer with MSG_PEEK | MSG_DONTWAIT.
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&mut byte as *mut u8).cast::<libc::c_void>(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return true;
        }
    }
    false
}

/// How long a snapshot waits for the kernel's page cache.
pub(super) const SNAPSHOT_WRITE_BACK: Duration = Duration::from_secs(120);

/// Has the kernel send the changes that it still keeps in its page cache.
pub(super) type WriteBack = dyn Fn() -> io::Result<()> + Send + Sync;

/// The control socket in the file system. Removed once: later the path may
/// belong to another mount.
pub(super) struct SocketFile(pub(super) Mutex<Option<PathBuf>>);

impl SocketFile {
    pub(super) fn remove(&self) {
        if let Some(path) = self.0.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A bound control-socket listener before its accept thread starts.
/// Removes the socket file on drop if startup aborts (e.g. FUSE mount fails).
pub(super) struct BoundControl {
    listener: Option<UnixListener>,
    pub(super) file: Arc<SocketFile>,
    pub(super) unmounting: Arc<AtomicBool>,
    daemon_euid: u32,
}

impl BoundControl {
    pub(super) fn bind(
        mountpoint: &str,
        opt: &ControlSocketOpt,
        unmounting: Arc<AtomicBool>,
    ) -> Result<Option<Self>, String> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let daemon_euid = unsafe { libc::geteuid() };
        let (sock_path, is_default) = match opt {
            ControlSocketOpt::Disabled => return Ok(None),
            ControlSocketOpt::Path(p) => (PathBuf::from(p), false),
            ControlSocketOpt::Default => {
                let canon = match std::fs::canonicalize(mountpoint) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!(
                            "nxfs: WARNING: control socket disabled (canonicalize {mountpoint}: {e})"
                        );
                        return Ok(None);
                    }
                };
                let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
                match ctl::default_socket_path_for(&canon, xdg.as_deref(), daemon_euid) {
                    Ok(p) => (p, true),
                    Err(e) => {
                        eprintln!("nxfs: WARNING: control socket disabled: {e}");
                        return Ok(None);
                    }
                }
            }
        };

        let fail_or_warn = |msg: String| -> Result<Option<Self>, String> {
            if is_default {
                eprintln!("nxfs: WARNING: control socket disabled: {msg}");
                Ok(None)
            } else {
                Err(format!("control socket: {msg}"))
            }
        };

        let parent = match sock_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if let Err(e) = ctl::ensure_secure_socket_dir(parent, daemon_euid) {
            return fail_or_warn(e);
        }

        // Refuse to overwrite a live socket or non-socket file; clean up
        // stale sockets left behind after an unclean daemon crash.
        match std::fs::symlink_metadata(&sock_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return fail_or_warn(format!(
                        "{} exists and is not a Unix socket",
                        sock_path.display()
                    ));
                }
                if UnixStream::connect(&sock_path).is_ok() {
                    return fail_or_warn(format!(
                        "{} is already in use by another process",
                        sock_path.display()
                    ));
                }
                if let Err(e) = std::fs::remove_file(&sock_path) {
                    return fail_or_warn(format!(
                        "remove stale socket {}: {e}",
                        sock_path.display()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return fail_or_warn(format!("stat {}: {e}", sock_path.display()));
            }
        }

        // Bound while single-threaded (before spawning worker/committer
        // threads), so temporarily restricting umask creates the socket
        // node with 0600 from birth without any race window.
        // SAFETY: umask has no memory-safety preconditions; serve() is still
        // single-threaded here.
        let prev_mask = unsafe { libc::umask(0o177) };
        let bind_res = UnixListener::bind(&sock_path);
        // SAFETY: restoring the exact previous umask while single-threaded.
        unsafe { libc::umask(prev_mask) };

        let listener = match bind_res {
            Ok(l) => l,
            Err(e) => {
                return fail_or_warn(format!("bind {}: {e}", sock_path.display()));
            }
        };
        if let Err(e) = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&sock_path);
            return fail_or_warn(format!("chmod 0600 {}: {e}", sock_path.display()));
        }
        if let Err(e) = listener.set_nonblocking(true) {
            let _ = std::fs::remove_file(&sock_path);
            return fail_or_warn(format!("nonblocking {}: {e}", sock_path.display()));
        }
        Ok(Some(Self {
            listener: Some(listener),
            file: Arc::new(SocketFile(Mutex::new(Some(sock_path)))),
            unmounting,
            daemon_euid,
        }))
    }

    pub(super) fn start<D: BlockDevice + Send + Sync + 'static>(
        mut self,
        vol: Shared<D>,
        write_back: Arc<WriteBack>,
    ) -> Result<ControlServer, io::Error> {
        let listener = self.listener.take().expect("bound listener");
        let file = Arc::clone(&self.file);
        let unmounting = Arc::clone(&self.unmounting);
        let daemon_euid = self.daemon_euid;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let unmounting_bg = Arc::clone(&unmounting);
        let active_sends = Arc::new(AtomicUsize::new(0));
        let active_checks = Arc::new(AtomicUsize::new(0));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let active = Arc::clone(&active_conns);

        let handle = std::thread::Builder::new()
            .name("nxfs-ctl".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) && !unmounting_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let Ok(uid) = ctl::peer_uid(&stream) else {
                                continue;
                            };
                            if !ctl::peer_uid_allowed(uid, daemon_euid) {
                                continue;
                            }
                            if active_conns
                                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                    (n < MAX_CTL_CONNS).then_some(n + 1)
                                })
                                .is_err()
                            {
                                let _ = ctl::write_status(
                                    &mut &stream,
                                    libc::EBUSY as u32,
                                    "too many concurrent control connections",
                                );
                                continue;
                            }
                            let vol = Arc::clone(&vol);
                            let write_back = Arc::clone(&write_back);
                            let active_sends = Arc::clone(&active_sends);
                            let active_checks = Arc::clone(&active_checks);
                            let conn_guard = AtomicDecGuard(Arc::clone(&active_conns));
                            let unmounting = Arc::clone(&unmounting_bg);
                            let _ = std::thread::Builder::new()
                                .name("nxfs-ctl-req".into())
                                .spawn(move || {
                                    let _conn_guard = conn_guard;
                                    handle_ctl_connection(
                                        stream,
                                        vol,
                                        &*write_back,
                                        active_sends,
                                        active_checks,
                                        unmounting,
                                    );
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            let mut pfd = libc::pollfd {
                                fd: listener.as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            };
                            // SAFETY: valid pollfd pointer for 1 fd.
                            unsafe {
                                libc::poll(&mut pfd, 1, 100);
                            }
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
            });
        // (Without a server `self` removes the file.)
        let h = handle?;
        self.file = Arc::new(SocketFile(Mutex::new(None)));
        Ok(ControlServer {
            file,
            active,
            stop,
            unmounting,
            handle: Some(h),
        })
    }
}

impl Drop for BoundControl {
    fn drop(&mut self) {
        self.file.remove();
    }
}

pub(super) struct ControlServer {
    pub(super) file: Arc<SocketFile>,
    /// Connections being served.
    pub(super) active: Arc<AtomicUsize>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) unmounting: Arc<AtomicBool>,
    pub(super) handle: Option<JoinHandle<()>>,
}

impl ControlServer {
    pub(super) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.unmounting.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
            // Running requests end soon now; let them answer.
            let end = Instant::now() + Duration::from_secs(1);
            while self.active.load(Ordering::Acquire) != 0 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.file.remove();
    }

    pub(super) fn stop(mut self) {
        self.shutdown();
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Drop what is left of the deleted subvolume `id` in small steps, between
/// which other calls run, so that its name and space are free when the
/// command returns. If this stops early, the committer or the next mount
/// goes on.
pub(super) fn finish_delete<D: BlockDevice>(vol: &Shared<D>, id: u64, unmounting: &AtomicBool) {
    while !unmounting.load(Ordering::Acquire) {
        {
            let Ok(mut open) = vol.write() else { return };
            let Some(v) = open.as_mut() else { return };
            let there = v.list_subvols().is_ok_and(|s| s.iter().any(|s| s.id == id));
            // (Commits first: with changes pending nothing is dropped.)
            let goes_on = |d: Done| d.committed || d.freed > 0;
            if !there || !run_commit_tick(v, TICK_RECLAIM_TXNS).is_ok_and(goes_on) {
                return;
            }
        }
        // The lock is not fair: let the others have it.
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Free what was deleted before now, in short parts between which other calls run, for
/// about `most` at the longest.
pub(super) fn free_in_parts<D: BlockDevice>(
    vol: &Shared<D>,
    unmounting: &AtomicBool,
    most: Duration,
) {
    let begin = Instant::now();
    let mut now = None;
    while !unmounting.load(Ordering::Acquire) {
        let start = Instant::now();
        {
            let Ok(mut open) = vol.write() else { return };
            let Some(v) = open.as_mut() else { return };
            // (An error is not the snapshot's: it goes its own way.)
            let Ok(first_new) = now.map_or_else(|| v.next_file_number(), Ok) else {
                return;
            };
            now = Some(first_new);
            if !run_commit_tick(v, TICK_RECLAIM_TXNS).is_ok_and(|d| d.more)
                || !v.reclaim_pending_before(first_new).unwrap_or(false)
            {
                return;
            }
        }
        if begin.elapsed() >= most {
            return;
        }
        std::thread::sleep(start.elapsed().max(RECLAIM_PAUSE));
    }
}

pub(super) fn handle_ctl_connection<D: BlockDevice>(
    mut stream: UnixStream,
    vol: Shared<D>,
    write_back: &WriteBack,
    active_sends: Arc<AtomicUsize>,
    active_checks: Arc<AtomicUsize>,
    unmounting: Arc<AtomicBool>,
) {
    // One deadline for the whole request, not per read(): a peer that
    // trickles bytes cannot hold a connection slot (review finding).
    struct DeadlineReader<'a> {
        s: &'a UnixStream,
        deadline: Instant,
    }
    impl io::Read for DeadlineReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "control request deadline exceeded",
                ));
            }
            self.s.set_read_timeout(Some(left))?;
            io::Read::read(&mut self.s, buf)
        }
    }
    let read = ctl::read_request(&mut DeadlineReader {
        s: &stream,
        deadline: Instant::now() + Duration::from_secs(10),
    });
    // A client that stops reading a stream counts as disconnected after
    // this long, so it cannot pin snapshots or hold a send slot forever.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
    let args = match read {
        Ok(a) => a,
        Err(e) => {
            let _ = ctl::write_status(&mut stream, libc::EINVAL as u32, &e);
            return;
        }
    };
    let _ = stream.set_read_timeout(None);

    match args[0].as_str() {
        "subvols" => {
            if args.len() != 1 {
                let _ = ctl::write_status(
                    &mut stream,
                    libc::EINVAL as u32,
                    "subvols takes no arguments",
                );
                return;
            }
            let res = {
                let Ok(mut guard) = vol.write() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::EIO as u32, "volume lock poisoned");
                    return;
                };
                let Some(v) = guard.as_mut() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::ENODEV as u32, "volume is unmounting");
                    return;
                };
                match (v.list_subvols(), v.default_subvol()) {
                    (Ok(list), Ok(def)) => Ok(super::super::format_subvols(&list, def)),
                    (Err(e), _) | (_, Err(e)) => Err((e.errno(), format!("subvols: {e}"))),
                }
            };
            match res {
                Ok(out) => {
                    let _ = ctl::write_status(&mut stream, 0, &out);
                }
                Err((errno, msg)) => {
                    let _ = ctl::write_status(&mut stream, errno as u32, &msg);
                }
            }
        }
        "snapshot" => {
            let Some(name) = args.get(1) else {
                let _ =
                    ctl::write_status(&mut stream, libc::EINVAL as u32, "snapshot requires a name");
                return;
            };
            let mut ro = false;
            for opt in args.get(2..).unwrap_or(&[]) {
                if opt == "--read-only" {
                    ro = true;
                } else {
                    let _ = ctl::write_status(
                        &mut stream,
                        libc::EINVAL as u32,
                        &format!("snapshot: unknown option {opt}"),
                    );
                    return;
                }
            }
            let sv_ro = {
                let Ok(guard) = vol.read() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::EIO as u32, "volume lock poisoned");
                    return;
                };
                let Some(v) = guard.as_ref() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::ENODEV as u32, "volume is unmounting");
                    return;
                };
                if v.is_volume_read_only() {
                    let _ = ctl::write_status(
                        &mut stream,
                        libc::EROFS as u32,
                        "snapshot: read-only file system",
                    );
                    return;
                }
                v.is_read_only()
            };
            // (It frees what was deleted, and nobody else could do anything meanwhile.)
            free_in_parts(&vol, &unmounting, FREE_BEFORE_SNAPSHOT);
            // The snapshot holds every write that already returned.
            if !sv_ro && let Err(err) = write_back() {
                let _ = ctl::write_status(
                    &mut stream,
                    err.raw_os_error().unwrap_or(libc::EIO) as u32,
                    &format!("snapshot: cannot write the page cache back first: {err}"),
                );
                return;
            }
            let res = {
                let Ok(mut guard) = vol.write() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::EIO as u32, "volume lock poisoned");
                    return;
                };
                let Some(v) = guard.as_mut() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::ENODEV as u32, "volume is unmounting");
                    return;
                };
                let _ = v.set_now(super::super::clock());
                match v.snapshot(name.as_bytes(), ro) {
                    // (Not `sync`: it takes deleted files that are still open here out of
                    // the snapshot at once, and everybody waits.)
                    Ok(id) => match v.commit_batch() {
                        Ok(()) => Ok(id),
                        Err(e) => Err((e.errno(), format!("snapshot: commit failed: {e}"))),
                    },
                    Err(e) => Err((e.errno(), format!("snapshot: {e}"))),
                }
            };
            match res {
                Ok(id) => {
                    let _ = ctl::write_status(
                        &mut stream,
                        0,
                        &format!("nxfs: snapshot {name} is subvolume {id}\n"),
                    );
                    // With `-o sync` nobody else does it.
                    free_in_parts(&vol, &unmounting, FREE_BEFORE_SNAPSHOT);
                }
                Err((errno, msg)) => {
                    let _ = ctl::write_status(&mut stream, errno as u32, &msg);
                }
            }
        }
        "delete-subvol" => {
            if args.len() != 2 {
                let _ = ctl::write_status(
                    &mut stream,
                    libc::EINVAL as u32,
                    "delete-subvol requires <name|id>",
                );
                return;
            }
            let spec = &args[1];
            let res = {
                let Ok(mut guard) = vol.write() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::EIO as u32, "volume lock poisoned");
                    return;
                };
                let Some(v) = guard.as_mut() else {
                    let _ =
                        ctl::write_status(&mut stream, libc::ENODEV as u32, "volume is unmounting");
                    return;
                };
                let _ = v.set_now(super::super::clock());
                if v.is_volume_read_only() {
                    Err((libc::EROFS, "delete-subvol: read-only file system".into()))
                } else {
                    match v.list_subvols() {
                        Err(e) => Err((e.errno(), format!("delete-subvol: {e}"))),
                        Ok(subs) => match super::super::resolve_subvol_any(&subs, spec) {
                            Err((errno, msg)) => Err((errno, format!("delete-subvol: {msg}"))),
                            Ok(sv) => {
                                let id = sv.id;
                                if sv.deleting {
                                    Err((
                                        libc::ENOENT,
                                        format!(
                                            "delete-subvol: subvolume '{spec}' (id {id}) is already being deleted"
                                        ),
                                    ))
                                } else if id == v.selected_subvol() {
                                    Err((
                                        libc::EBUSY,
                                        format!(
                                            "delete-subvol: subvolume '{spec}' (id {id}) is currently mounted"
                                        ),
                                    ))
                                } else if v.default_subvol().ok() == Some(id) {
                                    Err((
                                        libc::EINVAL,
                                        format!(
                                            "delete-subvol: subvolume '{spec}' (id {id}) is the default subvolume"
                                        ),
                                    ))
                                } else if v.is_subvol_pinned(id) {
                                    Err((
                                        libc::EBUSY,
                                        format!(
                                            "delete-subvol: subvolume '{spec}' (id {id}) is in use by an active send"
                                        ),
                                    ))
                                } else {
                                    v.delete_subvol_later(id)
                                        .map(|()| id)
                                        .map_err(|e| (e.errno(), format!("delete-subvol: {e}")))
                                }
                            }
                        },
                    }
                }
            };
            match res {
                Ok(id) => {
                    finish_delete(&vol, id, &unmounting);
                    let _ = ctl::write_status(&mut stream, 0, "");
                }
                Err((errno, msg)) => {
                    let _ = ctl::write_status(&mut stream, errno as u32, &msg);
                }
            }
        }
        "send" => handle_ctl_send(&mut stream, &args[1..], vol, active_sends, unmounting),
        "fsck" => handle_ctl_fsck(&mut stream, &args[1..], vol, active_checks, unmounting),
        other => {
            let _ = ctl::write_status(
                &mut stream,
                libc::EINVAL as u32,
                &format!("unknown control command '{other}'"),
            );
        }
    }
}

pub(super) fn send_ctl_abort(stream: &mut UnixStream, errno: i32, msg: &str) {
    let _ = ctl::write_stream_chunk(stream, &[]);
    let _ = ctl::write_status(stream, errno as u32, msg);
}

pub(super) fn handle_ctl_send<D: BlockDevice>(
    stream: &mut UnixStream,
    args: &[String],
    vol: Shared<D>,
    active_sends: Arc<AtomicUsize>,
    unmounting: Arc<AtomicBool>,
) {
    let Some(snap_spec) = args.first() else {
        send_ctl_abort(stream, libc::EINVAL, "send: missing snapshot argument");
        return;
    };
    let mut parent_spec: Option<&str> = None;
    let mut lz4 = false;
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--parent" => {
                i += 1;
                let Some(p) = args.get(i) else {
                    send_ctl_abort(stream, libc::EINVAL, "send: --parent requires an argument");
                    return;
                };
                if parent_spec.replace(p.as_str()).is_some() {
                    send_ctl_abort(
                        stream,
                        libc::EINVAL,
                        "send: --parent specified more than once",
                    );
                    return;
                }
            }
            "--lz4" => lz4 = true,
            other => {
                send_ctl_abort(
                    stream,
                    libc::EINVAL,
                    &format!("send: unknown option {other}"),
                );
                return;
            }
        }
        i += 1;
    }

    if active_sends
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_CONCURRENT_SENDS).then_some(n + 1)
        })
        .is_err()
    {
        send_ctl_abort(
            stream,
            libc::EBUSY,
            "send: too many concurrent sends (limit 2)",
        );
        return;
    }
    let active_guard = AtomicDecGuard(active_sends);

    let opts = SendOptions::new().with_lz4(lz4);
    let begin_res = if unmounting.load(Ordering::Acquire) {
        Err((libc::ENODEV, "send: volume is unmounting".into()))
    } else {
        match vol.write() {
            Err(_) => Err((libc::EIO, "send: volume lock poisoned".into())),
            Ok(mut guard) => match guard.as_mut() {
                None => Err((libc::ENODEV, "send: volume is unmounting".into())),
                Some(v) => match v.list_subvols() {
                    Err(e) => Err((e.errno(), format!("send: {e}"))),
                    Ok(subs) => {
                        match super::super::resolve_subvol_errno(&subs, snap_spec, "snapshot") {
                            Err(e) => Err(e),
                            Ok(snap) => {
                                let snap_id = snap.id;
                                let parent_res = match parent_spec {
                                    Some(p) => super::super::resolve_subvol_errno(
                                        &subs,
                                        p,
                                        "parent snapshot",
                                    )
                                    .map(|sv| Some(sv.id)),
                                    None => Ok(None),
                                };
                                match parent_res {
                                    Err(e) => Err(e),
                                    Ok(parent_id) => v
                                        .send_begin(snap_id, parent_id, &opts)
                                        .map_err(|e| (e.errno(), format!("send: {e}"))),
                                }
                            }
                        }
                    }
                },
            },
        }
    };

    let cur = match begin_res {
        Ok(c) => c,
        Err((errno, msg)) => {
            drop(active_guard);
            send_ctl_abort(stream, errno, &msg);
            return;
        }
    };

    let mut cur_guard = SendCursorGuard {
        vol: Arc::clone(&vol),
        cur: Some(cur),
    };
    let mut buf = Vec::new();
    let mut final_err: Option<(i32, String)> = None;

    loop {
        if unmounting.load(Ordering::Acquire) {
            final_err = Some((libc::ENODEV, "send: volume unmounted during send".into()));
            break;
        }
        buf.clear();
        let step_res = {
            let Ok(mut guard) = vol.write() else {
                final_err = Some((libc::EIO, "send: volume lock poisoned".into()));
                break;
            };
            let Some(v) = guard.as_mut() else {
                final_err = Some((libc::ENODEV, "send: volume unmounted during send".into()));
                break;
            };
            let cur = cur_guard.cur.as_mut().expect("cursor live");
            let r = v.send_step(cur, &mut buf, CTL_SEND_STEP_BUDGET);
            r.map_err(|e| (e, v.send_failed_at()))
        };
        // Volume lock is released before writing any bytes to the socket,
        // so a slow or dead client never blocks filesystem operations.
        match step_res {
            Ok(done) => {
                if !buf.is_empty() && ctl::write_stream_chunk(stream, &buf).is_err() {
                    // Client disconnected: dropping cur_guard unpins via send_end.
                    drop(cur_guard);
                    drop(active_guard);
                    return;
                }
                if done {
                    break;
                }
            }
            Err((e, file)) => {
                let file = file.map_or(String::new(), |f| format!("{f}: "));
                final_err = Some((e.errno(), format!("send: {file}{e}")));
                break;
            }
        }
    }

    // Unpin and release concurrency slot BEFORE reporting completion to the
    // client so an immediate follow-up `delete-subvol` or `send` never races.
    drop(cur_guard);
    drop(active_guard);

    let _ = ctl::write_stream_chunk(stream, &[]);
    match final_err {
        None => {
            let _ = ctl::write_status(stream, 0, "");
        }
        Some((errno, msg)) => {
            let _ = ctl::write_status(stream, errno as u32, &msg);
        }
    }
}

pub(super) fn handle_ctl_fsck<D: BlockDevice>(
    stream: &mut UnixStream,
    args: &[String],
    vol: Shared<D>,
    active_checks: Arc<AtomicUsize>,
    unmounting: Arc<AtomicBool>,
) {
    if !args.is_empty() {
        send_ctl_abort(
            stream,
            libc::EINVAL,
            &format!("fsck: unexpected argument {}", args[0]),
        );
        return;
    }
    if active_checks
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_CONCURRENT_CHECKS).then_some(n + 1)
        })
        .is_err()
    {
        send_ctl_abort(
            stream,
            libc::EBUSY,
            "fsck: an online check is already running",
        );
        return;
    }
    let active_guard = AtomicDecGuard(active_checks);

    let begin_res = if unmounting.load(Ordering::Acquire) {
        Err((libc::ENODEV, "fsck: volume is unmounting".into()))
    } else {
        match vol.write() {
            Err(_) => Err((libc::EIO, "fsck: volume lock poisoned".into())),
            Ok(mut guard) => match guard.as_mut() {
                None => Err((libc::ENODEV, "fsck: volume is unmounting".into())),
                Some(v) => v
                    .check_online_begin(&CheckOptions::default())
                    .map_err(|e| match e {
                        NxfsError::Invalid => (
                            libc::EBUSY,
                            "fsck: an online check is already running".into(),
                        ),
                        other => (other.errno(), format!("fsck: {other}")),
                    }),
            },
        }
    };

    let cur = match begin_res {
        Ok(c) => c,
        Err((errno, msg)) => {
            drop(active_guard);
            send_ctl_abort(stream, errno, &msg);
            return;
        }
    };

    let mut cur_guard = OnlineCheckGuard {
        vol: Arc::clone(&vol),
        cur: Some(cur),
    };

    let abort_err = loop {
        if unmounting.load(Ordering::Acquire) {
            break Some((libc::ENODEV, "fsck: volume is unmounting".into()));
        }
        if peer_disconnected(stream) {
            drop(cur_guard);
            drop(active_guard);
            return;
        }
        let step_res = {
            let Ok(guard) = vol.read() else {
                break Some((libc::EIO, "fsck: volume lock poisoned".into()));
            };
            let Some(v) = guard.as_ref() else {
                break Some((libc::ENODEV, "fsck: volume is unmounting".into()));
            };
            let cur = cur_guard.cur.as_mut().expect("cursor live");
            let start = Instant::now();
            loop {
                let step = v.check_online_step(cur, CTL_FSCK_STEP_BUDGET);
                if !matches!(step, Ok(false)) || start.elapsed() >= CTL_FSCK_HOLD {
                    break step;
                }
            }
        };
        match step_res {
            Ok(true) => break None,
            Ok(false) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(NxfsError::NoSpace) => {
                break Some((
                    libc::ENOSPC,
                    "fsck: stopped because writes needed the space that the check had kept; run it again later".into(),
                ));
            }
            Err(NxfsError::NoMem) => {
                break Some((libc::ENOMEM, "fsck: stopped because memory is low".into()));
            }
            Err(NxfsError::Invalid) => {
                break Some((
                    libc::EAGAIN,
                    "fsck: stopped because volume state changed; retry".into(),
                ));
            }
            Err(e) => {
                break Some((e.errno(), format!("fsck: {e}")));
            }
        }
    };

    if let Some((errno, msg)) = abort_err {
        drop(cur_guard);
        drop(active_guard);
        send_ctl_abort(stream, errno, &msg);
        return;
    }

    let report = {
        let Some(cur) = cur_guard.cur.take() else {
            drop(active_guard);
            send_ctl_abort(stream, libc::EIO, "fsck: missing cursor");
            return;
        };
        match vol.write() {
            Ok(mut guard) => match guard.as_mut() {
                Some(v) => v.check_online_end(cur),
                None => {
                    drop(active_guard);
                    send_ctl_abort(stream, libc::ENODEV, "fsck: volume is unmounting");
                    return;
                }
            },
            Err(_) => {
                drop(active_guard);
                send_ctl_abort(stream, libc::EIO, "fsck: volume lock poisoned");
                return;
            }
        }
    };
    drop(cur_guard);
    drop(active_guard);

    let text = format_report(&report);
    for chunk in text.as_bytes().chunks(64 * 1024) {
        if ctl::write_stream_chunk(stream, chunk).is_err() {
            return;
        }
    }
    let _ = ctl::write_stream_chunk(stream, &[]);
    if report.ok() {
        let _ = ctl::write_status(stream, 0, "");
    } else if report.no_memory {
        let _ = ctl::write_status(stream, libc::ENOMEM as u32, "nxfs fsck: not enough memory");
    } else {
        let _ = ctl::write_status(
            stream,
            NxfsError::Corrupted.errno() as u32,
            "nxfs fsck: problems found",
        );
    }
}
