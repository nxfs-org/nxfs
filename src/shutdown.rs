// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! How a FUSE mount ends without `fusermount3 -u`.
//!
//! **Signals.** `SIGTERM`, `SIGINT` and `SIGHUP` (`systemctl stop`, Ctrl-C, a
//! closed terminal) save everything and unmount, as `fusermount3 -u` does. If
//! programs still use the mount, it is detached at once and closed a few
//! seconds later; a second signal does not wait.
//!
//! **A killed daemon.** The kernel ends the connection of a FUSE daemon that
//! dies, and every waiting program gets an error, once the daemon's last
//! thread is gone. The thread that asks the kernel to write a file's pages
//! back can be waiting for exactly those writes, which nobody answers any
//! more: it cannot die, and every program that uses the mount hangs with it.
//! A small guard process outlives the daemon and ends the connection.

use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Hidden subcommand of the guard process: `<daemon pid>`.
pub const GUARD_COMMAND: &str = "__fuse-guard";

/// How long programs that still use a detached mount may go on.
const GRACE: Duration = Duration::from_secs(5);

/// How long the kernel may take to write open files back: at most, and after a
/// second signal.
const WRITE_BACK: Duration = Duration::from_secs(20);
const WRITE_BACK_HURRY: Duration = Duration::from_secs(2);

/// See `Shutdown::flush`.
type Flush = dyn Fn(u64, Duration, &dyn Fn() -> bool) -> bool + Send;

/// Device minor of the FUSE mount at `mountpoint` (canonical path): the name
/// of its connection in `/sys/fs/fuse/connections`. Read from the mount
/// table, which asks nothing of the filesystem.
fn fuse_minor(mountpoint: &Path) -> Option<u32> {
    let table = std::fs::read("/proc/self/mountinfo").ok()?;
    minor_in(&table, mountpoint)
}

/// The topmost mount at a path is the last one listed.
fn minor_in(table: &[u8], mountpoint: &Path) -> Option<u32> {
    // id, parent, major:minor, root, mount point, options ... - type ...
    let line = table.split(|&b| b == b'\n').rfind(|l| {
        l.split(|&b| b == b' ').nth(4).map(unescape).as_deref()
            == Some(mountpoint.as_os_str().as_bytes())
    })?;
    let mut fields = line.split(|&b| b == b' ');
    let dev = std::str::from_utf8(fields.nth(2)?).ok()?;
    let kind = fields.skip_while(|f| *f != b"-").nth(1)?;
    if kind != b"fuse" && !kind.starts_with(b"fuse.") {
        return None;
    }
    let (major, minor) = dev.split_once(':')?;
    (major == "0").then(|| minor.parse().ok())?
}

/// Undo the mount table's `\ooo` escapes.
fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let octal = s.get(i + 1..i + 4).filter(|d| {
            s[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)) && d[0] <= b'3'
        });
        if let Some(d) = octal {
            out.push(d.iter().fold(0u8, |n, c| (n << 3) | (c - b'0')));
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// The kernel's side of one FUSE mount, looked up once, right after
/// mounting. Later the path may lead to another mount, and the kernel gives
/// the number of a connection that ended to the next one.
pub struct Connection {
    mountpoint: PathBuf,
    minor: u32,
    /// The connection's `abort` file. Held open, it stands for this
    /// connection only.
    abort: Option<File>,
    /// How many threads of the daemon are in `asking`.
    asking: AtomicUsize,
    /// No more of them: the process is about to end.
    over: AtomicBool,
}

impl Connection {
    pub fn of(mountpoint: &Path) -> Option<Self> {
        let minor = fuse_minor(mountpoint)?;
        let path = format!("/sys/fs/fuse/connections/{minor}/abort");
        let abort = File::options().write(true).open(&path);
        // As in a container without that file system.
        #[cfg(feature = "test-internals")]
        let abort = match std::env::var_os("NXFS_TEST_NO_FUSECTL") {
            Some(_) => Err(std::io::ErrorKind::NotFound.into()),
            None => abort,
        };
        if let Err(err) = &abort {
            eprintln!(
                "nxfs: WARNING: {path}: {err}; if the daemon is killed, programs that use \
                 the mount can hang (is fusectl mounted on /sys/fs/fuse/connections?)"
            );
        }
        Some(Self {
            mountpoint: mountpoint.to_path_buf(),
            minor,
            abort: abort.ok(),
            asking: AtomicUsize::new(0),
            over: AtomicBool::new(false),
        })
    }

    /// End the connection: every request in it fails, also those that wait.
    fn abort(&self) -> bool {
        self.abort
            .as_ref()
            .is_some_and(|mut f| f.write_all(b"1").is_ok())
    }

    /// Run `f`, in which the kernel can wait for requests that only this
    /// daemon answers. A thread cannot die in there, and the connection lasts
    /// as long as any thread of the daemon does. So every such call goes
    /// through here; `None` if the daemon is ending.
    pub fn asking<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        // (In this order, and the other way round in `asked`: one of the two
        // sees the other.)
        self.asking.fetch_add(1, Ordering::SeqCst);
        let res = (!self.over.load(Ordering::SeqCst)).then(f);
        self.asking.fetch_sub(1, Ordering::SeqCst);
        res
    }

    /// Let no thread into `asking` any more and wait until all are out.
    /// Requests must still be answered meanwhile.
    fn asked(&self, wait: Duration) -> bool {
        self.over.store(true, Ordering::SeqCst);
        let end = Instant::now() + wait;
        while self.asking.load(Ordering::SeqCst) != 0 {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Whether the path still leads to this mount.
    fn is_mounted(&self) -> bool {
        fuse_minor(&self.mountpoint) == Some(self.minor)
    }

    /// Have the kernel write back everything that programs changed here. Can
    /// wait for the request handlers: never call it in one of them, nor with
    /// the volume locked. Linux 7.0 does not wait for the answers of a FUSE
    /// daemon, so the last writes may still be on their way.
    pub fn write_back(&self) -> std::io::Result<()> {
        // (Already the opening is a request.)
        self.asking(|| self.sync_mount())
            .unwrap_or_else(|| Err(std::io::Error::other("unmounting")))
    }

    fn sync_mount(&self) -> std::io::Result<()> {
        let d = File::open(&self.mountpoint)?;
        // Another mount may lie there by now, or none.
        let dev = d.metadata()?.dev();
        if (libc::major(dev), libc::minor(dev)) != (0, self.minor) {
            return Err(std::io::Error::other("the mount is not in its place"));
        }
        // SAFETY: syncfs takes a valid open descriptor owned by `d`.
        match unsafe { libc::syncfs(d.as_raw_fd()) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    /// Take the mount out of the tree, also if it is in use.
    pub fn detach(&self) {
        if self.is_mounted() {
            detach(&self.mountpoint);
        }
    }
}

fn signal_set(signals: &[i32]) -> libc::sigset_t {
    // SAFETY: sigemptyset initialises the set; sigaddset gets a valid set and
    // valid signal numbers.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &s in signals {
            libc::sigaddset(&mut set, s);
        }
        set
    }
}

fn block(set: &libc::sigset_t) {
    // SAFETY: `set` is an initialised signal set.
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, set, std::ptr::null_mut());
    }
}

/// The next signal of `set`, or `None` after `wait`.
fn next_signal(set: &libc::sigset_t, wait: Duration) -> Option<i32> {
    let t = libc::timespec {
        tv_sec: wait.as_secs() as libc::time_t,
        tv_nsec: wait.subsec_nanos() as libc::c_long,
    };
    // SAFETY: `set` is an initialised signal set, `t` a valid timespec.
    let s = unsafe { libc::sigtimedwait(set, std::ptr::null_mut(), &t) };
    (s > 0).then_some(s)
}

/// The signals that end the mount, blocked in this and all later threads so
/// that `Shutdown::watch`'s thread receives them. A signal the daemon was
/// started to ignore (`nohup`, a background job) stays ignored.
#[derive(Clone, Copy)]
pub struct Signals(libc::sigset_t);

impl Signals {
    /// Call before any other thread is started.
    pub fn block() -> Self {
        let wanted: Vec<i32> = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP]
            .into_iter()
            .filter(|&s| {
                // SAFETY: only reads the current action into `old`.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(s, std::ptr::null(), &mut old) == 0
                        && old.sa_sigaction != libc::SIG_IGN
                }
            })
            .collect();
        let set = signal_set(&wanted);
        block(&set);
        Self(set)
    }

    /// Let the signals act as they do by default again.
    pub fn unblock(self) {
        // SAFETY: `self.0` is an initialised signal set.
        unsafe {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &self.0, std::ptr::null_mut());
        }
    }
}

/// Ends a mount when a signal asks for it.
pub struct Shutdown {
    pub connection: Arc<Connection>,
    /// Set once the mount has ended and the volume is being closed: then
    /// there is nothing left to hurry.
    pub ended: Arc<AtomicBool>,
    /// Set when the volume is closed with programs still using the mount.
    pub forced: Arc<AtomicBool>,
    /// How many of the kernel's writes have failed so far.
    pub failed_writes: Box<dyn Fn() -> u64 + Send>,
    /// Makes the kernel write back what programs changed in open files. Waits
    /// up to the given time, or until the function says to stop. Returns
    /// whether everything is saved: all is written back, and no more writes
    /// have failed than the given number.
    pub flush: Box<Flush>,
    /// Commits and closes the volume, or waits until that is done; no
    /// request is answered afterwards.
    pub close: Box<dyn FnOnce() + Send>,
    /// Removes what the mount has in the file system, before the process is
    /// ended.
    pub leave: Box<dyn FnOnce() + Send>,
    /// Set when something could not be saved, for the exit status.
    pub unsaved: Arc<AtomicBool>,
}

impl Shutdown {
    /// Wait for a signal in a thread of its own. If there can be none, the
    /// signals end the process again as they do by default.
    pub fn watch(self, signals: Signals) -> std::io::Result<()> {
        let set = signals.0;
        std::thread::Builder::new()
            .name("nxfs-signal".into())
            .spawn(move || {
                let sig = loop {
                    if let Some(s) = next_signal(&set, Duration::from_secs(3600)) {
                        break s;
                    }
                };
                self.end(sig, &set);
            })
            .map(|_| ())
            .inspect_err(|_| signals.unblock())
    }

    fn end(self, sig: i32, set: &libc::sigset_t) {
        let name = match sig {
            libc::SIGTERM => "SIGTERM",
            libc::SIGINT => "SIGINT",
            _ => "SIGHUP",
        };
        let conn = &self.connection;
        let at = conn.mountpoint.display();
        eprintln!("nxfs: {name}: saving and unmounting {at}");
        let failed = (self.failed_writes)();
        // Pages only the kernel has are written back first; this can take a
        // while and needs the request handlers, so it has its own thread.
        let detached = Arc::new(AtomicBool::new(false));
        let (done, theirs) = (Arc::clone(&detached), Arc::clone(conn));
        let helper = std::thread::Builder::new()
            .name("nxfs-unmount".into())
            .spawn(move || {
                if theirs.is_mounted() {
                    let _ = theirs.write_back();
                    // (Without users the kernel writes the rest back here.)
                    theirs.asking(|| theirs.detach());
                }
                done.store(true, Ordering::Release);
            });
        if helper.is_err() {
            detached.store(true, Ordering::Release);
        }
        // Without users of the mount the kernel ends the connection now. The
        // main thread then closes the volume, however long that takes, and
        // ends the process.
        let mut since = None;
        let mut hurry = false;
        loop {
            hurry |= next_signal(set, Duration::from_millis(100)).is_some();
            if self.ended.load(Ordering::Acquire) {
                continue;
            }
            if hurry {
                break;
            }
            if detached.load(Ordering::Acquire) {
                let start = *since.get_or_insert_with(Instant::now);
                if start.elapsed() >= GRACE {
                    break;
                }
            }
        }
        eprintln!(
            "nxfs: {at} is still in use; closing it now. \
             Programs that go on writing there lose those changes."
        );
        let wait = if hurry { WRITE_BACK_HURRY } else { WRITE_BACK };
        let stop = || next_signal(set, Duration::ZERO).is_some();
        if !(self.flush)(failed, wait, &stop) {
            eprintln!("nxfs: some changes in open files were not saved");
            self.unsaved.store(true, Ordering::Relaxed);
        }
        self.forced.store(true, Ordering::Release);
        (self.close)();
        if conn.abort() {
            // `serve` sees the end of the connection and returns.
            std::thread::sleep(Duration::from_secs(5));
        } else if !conn.asked(WRITE_BACK) {
            // Every request gets an error since the volume is closed, so this
            // should not happen.
            eprintln!("nxfs: the kernel still waits for {at}; programs there may hang");
        }
        conn.detach();
        (self.leave)();
        std::process::exit(i32::from(self.unsaved.load(Ordering::Relaxed)));
    }
}

fn detach(mountpoint: &Path) {
    let Ok(path) = CString::new(mountpoint.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `path` is a valid C string.
    if unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) } == 0 {
        return;
    }
    for bin in ["fusermount3", "fusermount"] {
        let r = Command::new(bin)
            .args(["-u", "-q", "-z", "--"])
            .arg(mountpoint)
            .stdin(Stdio::null())
            .status();
        if r.is_ok_and(|s| s.success()) {
            return;
        }
    }
}

/// The running guard process; it is stopped when this is dropped.
pub struct Guard(Child);

impl Guard {
    /// Start the guard for a mount. Call in the main thread: the guard is
    /// told when the thread that started it ends.
    pub fn start(connection: &Connection) -> Option<Self> {
        let abort = connection.abort.as_ref()?.try_clone().ok()?;
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg0("fuse-guard")
            .arg(GUARD_COMMAND)
            .arg(std::process::id().to_string())
            .current_dir("/")
            // What a terminal sends to the daemon does not reach the guard.
            .process_group(0)
            .stdin(abort)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only plain system calls, safe between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                // Blocked before it can come, and also after the exec.
                block(&signal_set(&[libc::SIGUSR1]));
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGUSR1);
                Ok(())
            });
        }
        cmd.spawn().ok().map(Self)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The guard process: wait until the daemon is dead, then end its connection,
/// whose `abort` file is the standard input.
pub fn guard_main(args: &[String]) -> Result<(), String> {
    let Some(daemon) = args.first().and_then(|a| a.parse::<u32>().ok()) else {
        return Err("internal command".into());
    };
    let set = signal_set(&[libc::SIGUSR1]);
    block(&set);
    // SAFETY: plain system calls; the name is a C string.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"fuse-guard".as_ptr());
        // What ends the daemon must not end the guard first.
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(s, libc::SIG_IGN);
        }
    }
    // The signal says that the starting thread ended, which is before the
    // whole process is gone; a missed one shows in the parent's id.
    // SAFETY: getppid has no preconditions.
    while unsafe { libc::getppid() } as u32 == daemon
        && next_signal(&set, Duration::from_secs(60)).is_none()
    {}
    // SAFETY: writes one byte from a static buffer to descriptor 0.
    unsafe {
        libc::write(0, b"1".as_ptr().cast(), 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_topmost_fuse_mount_at_a_path_is_found() {
        let table = b"22 1 8:2 / / rw - ext4 /dev/sda2 rw\n\
            90 22 0:51 / /mnt/a\\040b rw,nosuid shared:5 - fuse nxfs rw\n\
            91 22 0:52 / /mnt/x rw - fuse.nxfs nxfs rw\n\
            92 91 0:53 / /mnt/x rw - tmpfs tmpfs rw\n\
            93 22 0:54 / /mnt/y rw - tmpfs tmpfs rw\n\
            94 93 0:55 / /mnt/y rw - fuse nxfs rw\n";
        let at = |p: &str| minor_in(table, Path::new(p));
        assert_eq!(at("/mnt/a b"), Some(51));
        assert_eq!(at("/mnt/x"), None, "another filesystem lies on top");
        assert_eq!(at("/mnt/y"), Some(55));
        assert_eq!(at("/"), None);
        assert_eq!(at("/mnt"), None);
    }
}
