// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Make a change durable that came through a handle opened with `O_SYNC`
/// or `O_DSYNC`. The kernel asks for that itself (`fsync`) after a write,
/// but not after `copy_file_range` and `fallocate`.
pub(super) fn commit_if_sync<D: BlockDevice>(v: &mut Volume<D>, flags: i32) -> Result<(), i32> {
    // (`O_SYNC` contains `O_DSYNC`.)
    if flags & libc::O_DSYNC == 0 {
        return Ok(());
    }
    v.commit_batch().map_err(e)
}

/// One job for the notifier thread: drop the kernel's cached pages of a
/// range of `ino` (dirty ones are written back first), then run `then`,
/// told whether the kernel accepted it.
pub(super) struct Inval {
    pub(super) ino: u64,
    pub(super) off: i64,
    pub(super) len: i64,
    pub(super) then: Option<Box<dyn FnOnce(bool) + Send>>,
}

/// Writes from the kernel's page cache that failed. The program that made
/// them hears of it with its next `fsync` or `close`; but the notice that
/// makes the kernel write a file back succeeds all the same.
#[derive(Default)]
pub(super) struct FailedWrites {
    pub(super) count: u64,
    /// The count when a signal ended the mount.
    at_signal: Option<u64>,
    /// The inodes (numbers) of the last ones, the newest last.
    pub(super) last: VecDeque<u64>,
    /// Files with a failed write of which perhaps no program knows yet:
    /// they are still open for writing, and none has synced them since.
    untold: HashSet<u64>,
    /// Handles of which a descriptor was closed without an error.
    flushed: HashSet<u64>,
    /// Whether there were any when the signal came.
    untold_at_signal: bool,
    /// When the log had the last line about it.
    pub(super) logged: Option<Instant>,
}

impl FailedWrites {
    pub(super) const MOST: usize = 64;
    const LOG_AGAIN: Duration = Duration::from_secs(60);

    /// A write to `ino` failed. Whether the log is to have a line: the
    /// kernel tells only a program that syncs or closes the file.
    pub(super) fn add(&mut self, ino: u64) -> bool {
        self.count += 1;
        if self.last.len() == Self::MOST {
            self.last.pop_front();
        }
        self.last.push_back(ino);
        let new = self.untold.insert(ino);
        let log = new && self.logged.is_none_or(|t| t.elapsed() >= Self::LOG_AGAIN);
        if log {
            self.logged = Some(Instant::now());
        }
        log
    }

    /// The programs that use `ino` know of its failed writes: the last
    /// one that could write has closed it, or one has synced it. (The
    /// kernel passes a sync on only when it had no error to report, so
    /// it has reported an earlier one before.)
    pub(super) fn told(&mut self, ino: u64) {
        self.untold.remove(&ino);
    }

    /// The kernel asks for a `flush`: a descriptor of `fh` is closed, and there
    /// was no error left that nobody had been told.
    pub(super) fn flushed(&mut self, fh: u64, ino: u64) {
        self.told(ino);
        self.flushed.insert(fh);
    }

    /// `fh` of `ino` is gone. Without a `flush` before, `close` has reported an
    /// error. After one nobody hears of what failed since: a mapping can go on
    /// writing when the file is closed. `in_use`: whether somebody else can still
    /// write to the file.
    pub(super) fn released(&mut self, fh: u64, ino: u64, in_use: impl FnOnce() -> bool) {
        let flushed = self.flushed.remove(&fh);
        if !flushed && self.untold.contains(&ino) && !in_use() {
            self.told(ino);
        }
    }

    /// A signal ends the mount. What fails from now on is lost by that,
    /// and nobody may know yet of what failed shortly before.
    pub(super) fn signal(&mut self) -> u64 {
        self.untold_at_signal = !self.untold.is_empty();
        *self.at_signal.insert(self.count)
    }

    /// Whether the end of the mount has to report a loss. (Without a signal every file is
    /// closed then: what is still there failed after that, and nobody was told.)
    pub(super) fn lost_at_end(&self) -> bool {
        let late = self
            .at_signal
            .map_or(!self.untold.is_empty(), |n| self.count != n);
        self.untold_at_signal || late
    }

    /// Whether a write to `ino` failed since the count was `before`.
    pub(super) fn since(&self, before: u64, ino: u64) -> bool {
        let new = usize::try_from(self.count - before).unwrap_or(usize::MAX);
        // (More than are remembered: one of them may be it.)
        new > self.last.len() || self.last.iter().rev().take(new).any(|&i| i == ino)
    }
}

pub(super) fn lock_failed(failed: &Mutex<FailedWrites>) -> std::sync::MutexGuard<'_, FailedWrites> {
    failed.lock().unwrap_or_else(|p| p.into_inner())
}

/// Have the kernel write back the changes programs made in files that are
/// still open (`-o writeback`, `mmap`). Waits up to `wait` for it, or until
/// `stop` says so: false if it is not done. (Not whether a write failed:
/// see `FailedWrites`.)
pub(super) fn flush_open_files(
    open: &Mutex<HashMap<u64, (u64, i32)>>,
    jobs: &std::sync::mpsc::Sender<Inval>,
    wait: Duration,
    stop: &dyn Fn() -> bool,
) -> bool {
    let inodes: HashSet<u64> = {
        let open = open.lock().unwrap_or_else(|p| p.into_inner());
        let writable = open
            .values()
            .filter(|h| h.1 & libc::O_ACCMODE != libc::O_RDONLY);
        writable.map(|h| h.0).collect()
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    for ino in inodes {
        let done = done_tx.clone();
        let job = Inval {
            ino,
            off: 0,
            len: 0,
            then: Some(Box::new(move |ok| {
                let _ = done.send(ok);
            })),
        };
        if jobs.send(job).is_err() {
            return false;
        }
    }
    drop(done_tx);
    let end = Instant::now() + wait;
    let mut saved = true;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match done_rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(ok) => saved &= ok,
            // Every job has run.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return saved,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if left.is_zero() || stop() => {
                return false;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}
