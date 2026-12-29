// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// What failed in a tick.
pub(super) enum TickError {
    Commit(NxfsError),
    /// Nothing is lost by this: the commit was done.
    Reclaim(NxfsError),
}

/// The tick errors that were logged already.
#[derive(Default)]
pub(super) struct TickLog {
    pub(super) commit: bool,
    reclaim: bool,
    /// So many deleted files are known to be damaged.
    damaged: usize,
}

impl TickLog {
    /// The line for an error, the first time.
    pub(super) fn line(&mut self, err: TickError) -> Option<String> {
        let (told, what, err) = match err {
            TickError::Commit(err) => (&mut self.commit, "background commit failed", err),
            TickError::Reclaim(err) => (
                &mut self.reclaim,
                "cannot free the space of deleted files",
                err,
            ),
        };
        (!std::mem::replace(told, true)).then(|| format!("nxfs: {what}: {err}"))
    }

    /// The line for deleted files that cannot be freed as they are damaged, when there are
    /// more than before.
    pub(super) fn damaged(&mut self, n: usize) -> Option<String> {
        (std::mem::replace(&mut self.damaged, n) < n).then(|| {
            format!(
                "nxfs: WARNING: {n} deleted files or subvolumes are damaged and keep their \
                 space; run nxfs fsck"
            )
        })
    }
}

/// Tell the device about blocks that are free, for a short time. Whether some still wait.
fn discard_for<D: BlockDevice>(v: &mut Volume<D>, time: Duration) -> bool {
    let start = Instant::now();
    loop {
        if v.discard_pending(8) == 0 {
            return false;
        }
        if start.elapsed() >= time {
            return true;
        }
    }
}

/// At the end of the mount, after the last commit.
pub(super) fn discard_rest<D: BlockDevice>(v: &mut Volume<D>) {
    discard_for(v, DISCARD_AT_END);
}

/// One transaction of freeing, a large one if there is room for it, or up to `most` small
/// ones.
fn free_some<D: BlockDevice>(v: &mut Volume<D>, most: u64) -> Result<u64, NxfsError> {
    let (total, used, before) = v.statfs();
    let room = (total.saturating_sub(used) / 8).min(ROOMY_BLOCKS);
    if room >= 2 * ROOMY_ITEMS as u64 {
        v.set_reclaim_items_per_txn(ROOMY_ITEMS)?;
        v.set_reclaim_blocks_per_txn(Some(room as usize));
        let r = v.reclaim(1);
        // (Both also bound other calls: a truncate must not take so much.)
        v.set_reclaim_blocks_per_txn(None);
        v.set_reclaim_items_per_txn(RECLAIM_ITEMS_PER_TXN)?;
        r?;
    }
    // What comes first can have no room; what is behind it may.
    for steps in [1, most] {
        if v.statfs().2 == before {
            v.reclaim(steps)?;
        }
    }
    Ok(v.statfs().2 - before)
}

/// What one part of a tick did.
#[derive(Default)]
pub(super) struct Done {
    pub(super) committed: bool,
    /// Transactions of freeing.
    pub(super) freed: u64,
    /// There is more to free, and it goes forward.
    pub(super) more: bool,
    /// The device does not know of all free blocks yet.
    pub(super) discards: bool,
}

/// Commit what is pending, then free some space of deleted files, in at most
/// `most` transactions. The commit comes first: damage that stops the second
/// must not delay it.
pub(super) fn run_commit_tick<D: BlockDevice>(
    v: &mut Volume<D>,
    most: u64,
) -> Result<Done, TickError> {
    let _ = v.set_now(super::super::clock());
    let mut done = Done {
        committed: v.batch_pending(),
        ..Done::default()
    };
    if done.committed {
        v.commit_batch().map_err(TickError::Commit)?;
    }
    // (With only the mounted snapshot read-only, the others are freed all the same.)
    if v.is_volume_read_only() || v.changes_lost() {
        return Ok(done);
    }
    let start = Instant::now();
    while v.reclaim_pending().map_err(TickError::Reclaim)? {
        done.more = true;
        if done.freed >= most || start.elapsed() >= RECLAIM_HOLD {
            return Ok(done);
        }
        let spent = free_some(v, most - done.freed).map_err(TickError::Reclaim)?;
        done.freed += spent;
        if spent == 0 {
            break; // nothing of it can be freed now
        }
    }
    done.more = false;
    Ok(done)
}

/// How a part of a tick ended.
pub(super) struct TickEnd {
    /// False once the volume has been taken out (unmount) or the lock is
    /// poisoned.
    pub(super) alive: bool,
    /// A line for the log.
    pub(super) line: Option<String>,
    pub(super) done: Done,
}

/// The first part of a tick of the background committer, or a later one.
/// `most`: how many transactions of freeing are left; none: go on only if no
/// program has changed anything since. (Each part commits, and the changes of
/// busy programs are to be committed together.)
pub(super) fn commit_tick_inner<D: BlockDevice>(
    vol: &Shared<D>,
    log: &mut TickLog,
    stats: Option<&FuseStats>,
    most: Option<u64>,
) -> TickEnd {
    let end = |alive| TickEnd {
        alive,
        line: None,
        done: Done::default(),
    };
    let t0 = Instant::now();
    let Ok(mut guard) = vol.write() else {
        return end(false);
    };
    let t1 = Instant::now();
    let Some(v) = guard.as_mut() else {
        return end(false);
    };
    let res = match most.is_none() && v.batch_pending() {
        true => Ok(Done::default()),
        false => run_commit_tick(v, most.unwrap_or(TICK_RECLAIM_TXNS)),
    };
    let discards = !res.as_ref().is_ok_and(|d| d.more) && discard_for(v, DISCARD_HOLD);
    let damaged = log.damaged(v.damaged_pending());
    let bad = faults::take(v);
    let t2 = Instant::now();
    drop(guard);
    faults::tell(bad);
    let did_work = res.as_ref().map_or(true, |d| d.committed || d.freed > 0);
    if did_work && let Some(s) = stats.filter(|s| s.is_enabled()) {
        s.record(
            Op::CommitTick,
            t1.duration_since(t0),
            t2.duration_since(t1),
            0,
        );
    }
    let (mut done, line) = match res {
        Ok(done) => (done, damaged),
        Err(err) => (Done::default(), log.line(err).or(damaged)),
    };
    done.discards = discards;
    TickEnd {
        alive: true,
        line,
        done,
    }
}

#[cfg(test)]
pub(super) fn commit_tick<D: BlockDevice>(vol: &Shared<D>, failed: &mut bool) -> Option<String> {
    let mut log = TickLog {
        commit: *failed,
        ..TickLog::default()
    };
    let line = commit_tick_inner(vol, &mut log, None, Some(TICK_RECLAIM_TXNS)).line;
    *failed = log.commit;
    line
}

pub(super) struct Committer {
    pub(super) stop: Arc<(Mutex<bool>, Condvar)>,
    pub(super) handle: Option<JoinHandle<()>>,
}

impl Committer {
    pub(super) fn start<D: BlockDevice + Send + Sync + 'static>(
        vol: Shared<D>,
        every: Duration,
        stats: Option<Arc<FuseStats>>,
    ) -> Committer {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut log = TickLog::default();
            let (lock, cvar) = &*stop_bg;
            let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
            let mut tick = Instant::now() + every;
            // A mount leaves the freeing to this thread: it begins soon.
            let mut deadline = tick.min(Instant::now() + RECLAIM_PAUSE);
            // What this tick still frees, whether programs are busy or not.
            let mut left = None;
            while !*stopped {
                let wait_for = deadline.saturating_duration_since(Instant::now());
                if !wait_for.is_zero() {
                    let (guard, res) = cvar
                        .wait_timeout(stopped, wait_for)
                        .unwrap_or_else(|p| p.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    if !res.timed_out() && Instant::now() < deadline {
                        continue;
                    }
                }
                drop(stopped);
                let start = Instant::now();
                let regular = start >= tick;
                if regular {
                    left = Some(TICK_RECLAIM_TXNS);
                }
                let end = commit_tick_inner(&vol, &mut log, stats.as_deref(), left);
                if let Some(m) = end.line {
                    eprintln!("{m}");
                }
                if !end.alive {
                    break;
                }
                stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                if regular {
                    tick = now + every;
                }
                left = left
                    .filter(|_| end.done.more)
                    .and_then(|n| n.checked_sub(end.done.freed))
                    .filter(|&n| n > 0);
                // The others get as much time as this took, or more.
                let took = now - start;
                let pause = match (end.done.more, end.done.discards) {
                    (true, _) => took,
                    (false, true) => took * DISCARD_PAUSE,
                    (false, false) => every,
                };
                deadline = tick.min(now + pause.max(RECLAIM_PAUSE));
            }
        });
        Committer {
            stop,
            handle: Some(handle),
        }
    }

    pub(super) fn shutdown(&mut self) {
        let (lock, cvar) = &*self.stop;
        {
            let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    pub(super) fn stop(mut self) {
        self.shutdown();
    }
}

impl Drop for Committer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
