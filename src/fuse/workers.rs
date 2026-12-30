// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

pub(super) type Job = Box<dyn FnOnce() + Send + 'static>;

pub(super) struct PoolState {
    pub(super) jobs: VecDeque<Job>,
    pub(super) active: usize,
    pub(super) stopping: bool,
    /// Workers blocked on `work`; `submit` signals only when one is.
    pub(super) sleeping: usize,
}

/// How long an idle worker polls for the next job before it sleeps.
/// A FUSE client sends its next request within microseconds, and waking
/// a sleeping thread costs about as much as serving a cached read, so a
/// short poll keeps one client as fast as the single-threaded mount.
pub(super) const POOL_SPIN: Duration = Duration::from_micros(50);

pub(super) struct PoolInner {
    pub(super) state: Mutex<PoolState>,
    /// Jobs queued and not yet taken; read without the lock while polling.
    pub(super) queued: AtomicUsize,
    pub(super) work: Condvar,
    pub(super) drained: Condvar,
}

pub(super) struct Pool {
    pub(super) inner: Arc<PoolInner>,
    pub(super) workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Pool {
    pub(super) fn new(n: usize) -> Pool {
        assert!(n > 0);
        let inner = Arc::new(PoolInner {
            state: Mutex::new(PoolState {
                jobs: VecDeque::new(),
                active: 0,
                stopping: false,
                sleeping: 0,
            }),
            queued: AtomicUsize::new(0),
            work: Condvar::new(),
            drained: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(n);
        for _ in 0..n {
            let worker_inner = Arc::clone(&inner);
            workers.push(std::thread::spawn(move || {
                loop {
                    let Some(job) = worker_inner.next_job() else {
                        return;
                    };
                    // A panicking request must not kill the worker or leave
                    // `active` raised (drain would hang at unmount). Its reply
                    // is dropped unsent, which fuser answers with EIO.
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        eprintln!("nxfs: a FUSE request handler panicked");
                    }
                    let mut state = worker_inner.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.active -= 1;
                    if state.active == 0 && state.jobs.is_empty() {
                        worker_inner.drained.notify_all();
                    }
                }
            }));
        }
        Pool {
            inner,
            workers: Mutex::new(workers),
        }
    }

    pub(super) fn submit(&self, job: Job) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopping {
            drop(state);
            job();
            return;
        }
        state.jobs.push_back(job);
        self.inner.queued.fetch_add(1, Ordering::Release);
        if state.sleeping > 0 {
            self.inner.work.notify_one();
        }
    }

    pub(super) fn drain(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        while state.active != 0 || !state.jobs.is_empty() {
            state = self
                .inner
                .drained
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

impl PoolInner {
    /// The next job for a worker, or `None` once the pool is stopping
    /// and empty. Polls `queued` for up to `POOL_SPIN` before sleeping.
    fn next_job(&self) -> Option<Job> {
        loop {
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(job) = state.jobs.pop_front() {
                    self.queued.fetch_sub(1, Ordering::Relaxed);
                    state.active += 1;
                    return Some(job);
                }
                if state.stopping {
                    return None;
                }
            }
            let start = Instant::now();
            while self.queued.load(Ordering::Acquire) == 0 && start.elapsed() < POOL_SPIN {
                std::hint::spin_loop();
            }
            if self.queued.load(Ordering::Acquire) > 0 {
                continue;
            }
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            while state.jobs.is_empty() && !state.stopping {
                state.sleeping += 1;
                state = self.work.wait(state).unwrap_or_else(|p| p.into_inner());
                state.sleeping -= 1;
            }
            if state.jobs.is_empty() {
                return None;
            }
            self.queued.fetch_sub(1, Ordering::Relaxed);
            state.active += 1;
            return state.jobs.pop_front();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.drain();
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            state.stopping = true;
            self.inner.work.notify_all();
        }
        let mut workers = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        for worker in workers.drain(..) {
            let _ = worker.join();
        }
    }
}
