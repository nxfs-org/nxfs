// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Per-call CPU growth in long batched transactions.

use std::time::{Duration, Instant};

use super::fs::{Durability, InodeRef, Volume};
use super::store::Store;
use super::tests::{HKEY, UUID};
use crate::storage::MemoryDisk;

const MEASURE_CALLS: usize = 500;
const RUNS: usize = 5;
const POINTS: [usize; 4] = [1_000, 5_000, 20_000, 50_000];

fn timed(mut f: impl FnMut()) -> Duration {
    let start = Instant::now();
    f();
    start.elapsed() / MEASURE_CALLS as u32
}

fn median(mut samples: [Duration; RUNS]) -> Duration {
    samples.sort_unstable();
    samples[RUNS / 2]
}

fn volume() -> Volume<MemoryDisk> {
    let mut v = Volume::format(MemoryDisk::new(262_144), UUID, HKEY, (1000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000_000,
    })
    .unwrap();
    v
}

fn populate(v: &mut Volume<MemoryDisk>, root: InodeRef, calls: usize, shared: bool) {
    for i in 0..calls {
        let name = alloc::format!("seed-{i:05}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    if shared {
        v.snapshot(b"cpu-shared", false).unwrap();
    }
}

fn bench_create(at: usize, shared: bool) -> Duration {
    let samples = core::array::from_fn(|run| {
        let mut v = volume();
        let root = v.root().unwrap();
        populate(&mut v, root, at, shared);
        timed(|| {
            for i in 0..MEASURE_CALLS {
                let name = alloc::format!("create-{run}-{at}-{i}");
                v.create(root, name.as_bytes(), 0o644).unwrap();
            }
        })
    });
    median(samples)
}

fn bench_write(at: usize, overwrite: bool, shared: bool) -> Duration {
    let samples = core::array::from_fn(|run| {
        let mut v = volume();
        let root = v.root().unwrap();
        populate(&mut v, root, at, shared);
        let files: Vec<_> = (0..MEASURE_CALLS)
            .map(|i| {
                let name = alloc::format!("write-{run}-{i}");
                let f = v.create(root, name.as_bytes(), 0o644).unwrap();
                if overwrite {
                    v.write_at(f, 0, &[0x44; 4096]).unwrap();
                }
                f
            })
            .collect();
        timed(|| {
            for &f in &files {
                v.write_at(f, 0, &[0x55; 4096]).unwrap();
            }
        })
    });
    median(samples)
}

fn bench_unlink(at: usize, shared: bool) -> Duration {
    let samples = core::array::from_fn(|run| {
        let mut v = volume();
        let root = v.root().unwrap();
        populate(&mut v, root, at, shared);
        for i in 0..MEASURE_CALLS {
            let name = alloc::format!("unlink-{run}-{i}");
            v.create(root, name.as_bytes(), 0o644).unwrap();
        }
        timed(|| {
            for i in 0..MEASURE_CALLS {
                let name = alloc::format!("unlink-{run}-{i}");
                v.unlink(root, name.as_bytes()).unwrap();
            }
        })
    });
    median(samples)
}

fn bench_rename(at: usize, shared: bool) -> Duration {
    let samples = core::array::from_fn(|run| {
        let mut v = volume();
        let root = v.root().unwrap();
        populate(&mut v, root, at, shared);
        for i in 0..MEASURE_CALLS {
            for prefix in ["rename-src", "rename-dst"] {
                let name = alloc::format!("{prefix}-{run}-{i}");
                v.create(root, name.as_bytes(), 0o644).unwrap();
            }
        }
        timed(|| {
            for i in 0..MEASURE_CALLS {
                let src = alloc::format!("rename-src-{run}-{i}");
                let dst = alloc::format!("rename-dst-{run}-{i}");
                v.rename(root, src.as_bytes(), root, dst.as_bytes(), 0)
                    .unwrap();
            }
        })
    });
    median(samples)
}

fn bench_truncate(at: usize, shared: bool) -> Duration {
    let samples = core::array::from_fn(|run| {
        let mut v = volume();
        let root = v.root().unwrap();
        populate(&mut v, root, at, shared);
        let files: Vec<_> = (0..MEASURE_CALLS)
            .map(|i| {
                let name = alloc::format!("truncate-{run}-{i}");
                let f = v.create(root, name.as_bytes(), 0o644).unwrap();
                v.write_at(f, 0, &[0x66; 12 * 1024]).unwrap();
                f
            })
            .collect();
        timed(|| {
            for &f in &files {
                v.truncate(f, 4096).unwrap();
            }
        })
    });
    median(samples)
}

fn bench_set_xattr(at: usize, shared: bool) -> Duration {
    let samples = core::array::from_fn(|run| {
        let mut v = volume();
        let root = v.root().unwrap();
        populate(&mut v, root, at, shared);
        let files: Vec<_> = (0..MEASURE_CALLS)
            .map(|i| {
                let name = alloc::format!("xattr-{run}-{i}");
                v.create(root, name.as_bytes(), 0o644).unwrap()
            })
            .collect();
        timed(|| {
            for &f in &files {
                v.set_xattr(f, b"user.k", &[0x77; 128], 0).unwrap();
            }
        })
    });
    median(samples)
}

#[test]
#[ignore = "manual release CPU measurement; intentionally expensive"]
fn batched_per_call_cpu_growth() {
    for shared in [false, true] {
        for at in POINTS {
            let label = if shared { "shared" } else { "plain" };
            let rows = [
                ("create", bench_create(at, shared)),
                ("write-new", bench_write(at, false, shared)),
                ("overwrite", bench_write(at, true, shared)),
                ("unlink", bench_unlink(at, shared)),
                ("rename-over", bench_rename(at, shared)),
                ("truncate", bench_truncate(at, shared)),
                ("set-xattr", bench_set_xattr(at, shared)),
            ];
            for (operation, duration) in rows {
                std::println!(
                    "BATCH_CPU mode={label} after={at} operation={operation} ns={}",
                    duration.as_nanos()
                );
            }
        }
    }
}

fn overwrite_pending_alloc_visits(at: usize) -> usize {
    let mut v = volume();
    let root = v.root().unwrap();
    populate(&mut v, root, at, false);
    let target = v.create(root, b"target", 0o644).unwrap();
    v.write_at(target, 0, &[0x11; 4096]).unwrap();
    Store::<MemoryDisk>::test_reset_pending_alloc_visited();
    v.write_at(target, 0, &[0x22; 4096]).unwrap();
    Store::<MemoryDisk>::test_pending_alloc_visited()
}

#[test]
fn pending_alloc_lookup_visits_do_not_grow_with_batch() {
    let small = overwrite_pending_alloc_visits(1_000);
    let large = overwrite_pending_alloc_visits(50_000);
    assert_eq!(small, large, "small={small} large={large}");
    assert!(small <= 1, "one predecessor lookup, got {small}");
    std::println!("PENDING_ALLOC_VISITS small={small} large={large}");
}
