// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A member of a pool that missed changes gets them while the volume is mounted
//! (`POOLS.md` 8), in small steps: between two of them the volume is free for others.

use super::*;
use nxfs::engine::fs::RebuildProgress;

/// One step of about so many blocks. A mount of a single device has none.
pub(crate) type RebuildStep<D> = fn(&mut Volume<D>, u64) -> Result<RebuildProgress, NxfsError>;

/// Blocks in the first step, in the smallest and in the largest.
const FIRST: u64 = 256;
const LEAST: u64 = 64;
const MOST: u64 = 8192;
/// As long as this others wait for a step, about.
const STEP: Duration = Duration::from_millis(60);

/// How many blocks the next step gets, if one of `blocks` took so long.
pub(super) fn next_step(blocks: u64, took: Duration) -> u64 {
    let next = match took {
        t if t < STEP / 2 => blocks * 2,
        t if t > STEP * 2 => blocks / 2,
        _ => blocks,
    };
    next.clamp(LEAST, MOST)
}

pub(super) struct Rebuilder {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Rebuilder {
    pub(super) fn start<D: BlockDevice + Send + Sync + 'static>(
        vol: Shared<D>,
        step: RebuildStep<D>,
        tell: fn(&str),
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            if let Some(line) = rebuild_until(&vol, step, &stopped) {
                tell(&line);
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    pub(super) fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl Drop for Rebuilder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Step by step to the end. What there is to say about it; `None`: it was stopped, and
/// the next mount goes on where it was.
fn rebuild_until<D: BlockDevice>(
    vol: &Shared<D>,
    step: RebuildStep<D>,
    stop: &AtomicBool,
) -> Option<String> {
    let (mut blocks, mut copied) = (FIRST, 0);
    while !stop.load(Ordering::Acquire) {
        let mut guard = vol.write().ok()?;
        let v = guard.as_mut()?;
        let began = Instant::now();
        let _ = v.set_now(super::super::clock());
        let r = step(v, blocks);
        let took = began.elapsed();
        drop(guard);
        match r {
            Ok(p) => {
                copied += p.copied;
                if p.done {
                    let lost = match p.lost {
                        0 => String::new(),
                        n => format!(
                            "; {n} block(s) have no good copy on any member (`nxfs fsck` names \
                             the files)"
                        ),
                    };
                    return Some(format!("rebuild done: {copied} blocks written{lost}"));
                }
            }
            Err(e) => {
                return Some(format!(
                    "WARNING: the rebuild stopped: {e}; the next mount or `nxfs rebuild` goes on"
                ));
            }
        }
        blocks = next_step(blocks, took);
        // The others get as much time as it had.
        std::thread::park_timeout(took.clamp(Duration::from_millis(5), Duration::from_secs(1)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::VolLock;
    use super::*;
    use nxfs::engine::fs::MountOptions;
    use nxfs::engine::pool::{MemberState, Pool, PoolOptions, PoolShape};
    use nxfs::storage::MemoryDisk;

    type Mirror = Volume<Pool<MemoryDisk>>;

    const NOW: (u64, u32) = (100, 0);
    const MIB: usize = 1 << 20;

    fn mount(devs: Vec<MemoryDisk>, degraded: bool) -> Mirror {
        let opts = MountOptions::default();
        let pool = PoolOptions {
            degraded,
            ..PoolOptions::default()
        };
        Volume::mount_pool_with(devs, NOW, &opts, &pool).unwrap()
    }

    fn put(v: &mut Mirror, name: &str, value: u8, len: usize) {
        let root = v.root().unwrap();
        let r = v.create(root, name.as_bytes(), 0o644).unwrap();
        assert_eq!(v.write_at(r, 0, &vec![value; len]).unwrap(), len);
    }

    fn holds(v: &mut Mirror, name: &str, value: u8, len: usize) -> bool {
        let root = v.root().unwrap();
        let r = v.lookup(root, name.as_bytes()).unwrap();
        let mut b = vec![!value; len];
        v.read_at(r, 0, &mut b).unwrap() == len && b.iter().all(|x| *x == value)
    }

    /// A mirror whose second member missed 20 MiB.
    fn behind() -> Vec<MemoryDisk> {
        let shape = PoolShape::of(nxfs::engine::format::PROFILE_MIRROR2, 1 << 15).unwrap();
        let devs = vec![MemoryDisk::new(1 << 18); 2];
        let mut v = Volume::format_pool(devs, &shape, [1; 16], [2; 16], NOW, 0).unwrap();
        put(&mut v, "before", 1, MIB);
        let mut devs = v.unmount().unwrap().into_devices();
        let old = devs.pop().unwrap();
        let mut v = mount(devs, true);
        put(&mut v, "missed", 2, 20 * MIB);
        let mut devs = v.unmount().unwrap().into_devices();
        devs.push(old);
        devs
    }

    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

    #[test]
    fn a_member_gets_what_it_missed_while_the_pool_is_used() {
        let v = mount(behind(), false);
        assert_eq!(v.members()[1].state, MemberState::Rebuilding);
        let vol: Shared<_> = Arc::new(VolLock::new(Some(v)));
        let tell = |line: &str| SAID.lock().unwrap().push(line.into());
        let r = Rebuilder::start(Arc::clone(&vol), Volume::rebuild, tell);
        let mut n = 0;
        while !r.handle.as_ref().unwrap().is_finished() {
            let mut guard = vol.write().unwrap();
            put(guard.as_mut().unwrap(), &format!("during {n}"), 3, 5000);
            n += 1;
            drop(guard);
            std::thread::sleep(Duration::from_millis(1));
        }
        r.stop();
        let said = SAID.lock().unwrap().join("\n");
        assert!(said.starts_with("rebuild done: "), "{said}");
        assert!(!said.contains("no good copy"), "{said}");
        assert!(n > 1, "{n} writes between the steps");
        let v = vol.write().unwrap().take().unwrap();
        assert!(v.members().iter().all(|m| m.state == MemberState::Online));
        // The second one has everything.
        let mut devs = v.unmount().unwrap().into_devices();
        let mut v = mount(devs.split_off(1), true);
        assert!(holds(&mut v, "before", 1, MIB));
        assert!(holds(&mut v, "missed", 2, 20 * MIB));
        for i in 0..n {
            assert!(holds(&mut v, &format!("during {i}"), 3, 5000));
        }
    }

    #[test]
    fn a_rebuild_ends_with_the_mount_and_the_next_one_goes_on() {
        let vol: Shared<_> = Arc::new(VolLock::new(Some(mount(behind(), false))));
        let stop = AtomicBool::new(false);
        // One step, and then it is told to stop.
        static STEPS: AtomicU64 = AtomicU64::new(0);
        let r = Rebuilder::start(
            Arc::clone(&vol),
            |v: &mut Mirror, _| {
                STEPS.fetch_add(1, Ordering::Relaxed);
                v.rebuild(64)
            },
            |line| panic!("{line}"),
        );
        while STEPS.load(Ordering::Relaxed) < 3 {
            std::thread::yield_now();
        }
        r.stop();
        let v = vol.write().unwrap().take().unwrap();
        let at = v.members()[1].cursor();
        assert!(at > 0 && v.members()[1].state == MemberState::Rebuilding);
        // A closed volume ends it too, without a word.
        assert_eq!(rebuild_until(&vol, Volume::rebuild, &stop), None);
        let v = mount(v.unmount().unwrap().into_devices(), false);
        assert_eq!(v.members()[1].cursor(), at);
        // An error ends it, with a line.
        let vol: Shared<_> = Arc::new(VolLock::new(Some(v)));
        let failed = rebuild_until(&vol, |_, _| Err(NxfsError::Io), &stop).unwrap();
        assert!(failed.contains("goes on"), "{failed}");
        let done = rebuild_until(&vol, Volume::rebuild, &stop).unwrap();
        assert!(done.starts_with("rebuild done"), "{done}");
    }

    #[test]
    fn a_step_is_short() {
        let ms = Duration::from_millis;
        assert_eq!(next_step(FIRST, ms(1)), 2 * FIRST);
        assert_eq!(next_step(FIRST, STEP), FIRST);
        assert_eq!(next_step(FIRST, ms(500)), FIRST / 2);
        assert_eq!(next_step(LEAST, ms(500)), LEAST);
        assert_eq!(next_step(MOST, ms(1)), MOST);
    }
}
