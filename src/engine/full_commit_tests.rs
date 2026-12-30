// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A full volume fails single calls with `NoSpace`, never the commit: a
//! failed commit drops every completed call of the batch.

use alloc::vec::Vec;

use super::format::{PROFILE_MIRROR2, PROFILE_MIRROR3, PROFILE_RAIDZ1, PROFILE_RAIDZ2};
use super::fs::{
    Durability, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, InodeRef, Volume,
};
use super::pool_test_help::new_pool;
use super::tests::{HKEY, Shard, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const T0: (u64, u32) = (50, 0);

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

struct Run {
    seed: u64,
    max_dirty_nodes: usize,
    /// One explicit commit per this many calls, on average.
    commit_every: u64,
    snapshots: bool,
    steps: u64,
}

/// Random calls that fill the volume; returns the failed calls.
fn fill<D: BlockDevice>(v: &mut Volume<D>, run: &Run, what: &str) -> u64 {
    let mut rng = Rng(run.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: run.max_dirty_nodes,
    })
    .unwrap();
    let root = v.root().unwrap();
    let mut files: Vec<(u64, InodeRef)> = Vec::new();
    let mut full = 0;
    for step in 0..run.steps {
        let fill = step as u8;
        let op = rng.below(100);
        let result = if files.len() < 4 || op < 22 {
            let name = alloc::format!("f{step}");
            v.create(root, name.as_bytes(), 0o644)
                .map(|f| files.push((step, f)))
        } else {
            let i = rng.below(files.len() as u64) as usize;
            let (id, f) = files[i];
            match op {
                0..50 => v
                    .write_at(f, rng.below(64) * 4096, &[fill; 4096])
                    .map(|_| ()),
                50..70 => v.write_at(f, rng.below(200_000), &[fill; 100]).map(|_| ()),
                70..85 if full == 0 => v.write_at(f, 0, &[fill; 65_536]).map(|_| ()),
                70..87 => v.set_xattr(f, b"user.x", &[7; 900], 0),
                87..90 => {
                    let from = files[(i + 1) % files.len()].1;
                    let (at, to) = (rng.below(32) * 4096, rng.below(200_000));
                    v.clone_range(from, at, f, to, 150_000).map(|_| ())
                }
                90..92 => v.truncate(f, rng.below(300_000)),
                92 => v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 1 << 30),
                93 => v.fallocate(f, 0, rng.below(64) * 4096, 40_000),
                94 => v.fallocate(f, FALLOC_ZERO_RANGE, rng.below(64) * 4096, 100_000),
                95..99 => {
                    let name = alloc::format!("f{id}");
                    let r = v.unlink(root, name.as_bytes());
                    if r.is_ok() {
                        files.swap_remove(i);
                    }
                    r
                }
                _ if run.snapshots && rng.below(12) == 0 => v
                    .snapshot(alloc::format!("s{step}").as_bytes(), true)
                    .map(|_| ()),
                _ => Ok(()),
            }
        };
        match result {
            Ok(()) => {}
            Err(NxfsError::NoSpace) => full += 1,
            Err(e) => panic!("{what} seed={} step={step} op={op}: {e:?}", run.seed),
        }
        if rng.below(run.commit_every) == 0 {
            let r = if rng.below(2) == 0 {
                v.sync()
            } else {
                v.commit_batch()
            };
            r.unwrap_or_else(|e| panic!("{what} seed={} step={step}: commit {e:?}", run.seed));
        }
    }
    v.sync()
        .unwrap_or_else(|e| panic!("{what} seed={}: last sync {e:?}", run.seed));
    let report = v.check();
    assert!(
        report.ok(),
        "{what} seed={}: {:#?}",
        run.seed,
        report.problems
    );
    full
}

fn single_runs(seeds: core::ops::Range<u64>, steps: u64, shard: &mut Shard) {
    for seed in seeds.filter(|_| shard.mine()) {
        let blocks = [4_096usize, 8_192, 16_384][(seed % 3) as usize];
        let run = Run {
            seed,
            max_dirty_nodes: [2048usize, 1024, 100_000][(seed / 3 % 3) as usize],
            commit_every: [300u64, 1000, 3000, 8000][(seed / 9 % 4) as usize],
            snapshots: seed % 2 == 0,
            steps,
        };
        let mut v = Volume::format(MemoryDisk::new(blocks), UUID, HKEY, T0).unwrap();
        let full = fill(&mut v, &run, "single");
        assert!(full > 0, "seed={seed}: the volume never filled");
    }
}

fn pool_runs(seeds: core::ops::Range<u64>, steps: u64, shard: &mut Shard) {
    let profiles = [
        ("mirror2", PROFILE_MIRROR2, 2),
        ("mirror2 of 3", PROFILE_MIRROR2, 3),
        ("mirror3", PROFILE_MIRROR3, 3),
        ("raidz1", PROFILE_RAIDZ1, 3),
        ("raidz2", PROFILE_RAIDZ2, 4),
    ];
    for (name, profile, members) in profiles {
        for seed in seeds.clone().filter(|_| shard.mine()) {
            let run = Run {
                seed,
                max_dirty_nodes: [2048usize, 100_000][(seed % 2) as usize],
                commit_every: [300u64, 3000, 8000][(seed % 3) as usize],
                snapshots: seed % 4 < 2,
                steps,
            };
            let mut v = new_pool(members, profile);
            let full = fill(&mut v, &run, name);
            assert!(full > 0, "{name} seed={seed}: the pool never filled");
        }
    }
}

#[test]
fn full_volume_never_fails_a_commit() {
    single_runs(30..36, 10_000, &mut Shard::new());
}

#[test]
fn full_pool_never_fails_a_commit() {
    pool_runs(0..2, 10_000, &mut Shard::new());
}

#[test]
#[ignore = "long full-volume matrix"]
fn full_volume_never_fails_a_commit_long() {
    let mut shard = Shard::new();
    single_runs(0..72, 30_000, &mut shard);
    pool_runs(0..12, 30_000, &mut shard);
    shard.report();
}

/// Deletions may use more than other calls. With snapshots they free nothing, so
/// they use it up, until a batch commit did not fit: an unlink failed and
/// every later sync reported a lost batch (found by the long matrix).
#[test]
fn deletions_on_an_exhausted_pool_never_lose_a_batch() {
    let mut v = new_pool(3, PROFILE_RAIDZ1);
    let run = Run {
        seed: 0,
        max_dirty_nodes: 2048,
        commit_every: 300,
        snapshots: true,
        steps: 20_000,
    };
    assert!(fill(&mut v, &run, "raidz1") > 0);

    // The volume can still be emptied: first the snapshots, then the files.
    let used = |v: &Volume<_>| v.statfs().1;
    let before = used(&v);
    let ids: Vec<u64> = v
        .list_subvols()
        .unwrap()
        .iter()
        .filter(|s| s.read_only)
        .map(|s| s.id)
        .collect();
    assert!(!ids.is_empty());
    for id in ids {
        v.delete_subvol(id).unwrap();
    }
    v.sync().unwrap();
    let root = v.root().unwrap();
    for step in 0..run.steps {
        match v.unlink(root, alloc::format!("f{step}").as_bytes()) {
            Ok(()) | Err(NxfsError::NotFound) => {}
            Err(e) => panic!("unlink f{step}: {e:?}"),
        }
    }
    v.sync().unwrap();
    assert!(
        used(&v) < before / 10,
        "{} of {before} blocks still in use",
        used(&v)
    );
    assert!(v.check().ok());
}

/// One call that frees thousands of extents joins a batch on a full volume.
#[test]
fn freeing_a_fragmented_file_never_loses_the_batch() {
    const BLOCKS: u64 = 6000;
    for shared in [false, true] {
        for punch in [false, true] {
            let what = alloc::format!("shared={shared} punch={punch}");
            let mut v = Volume::format(MemoryDisk::new(32_768), UUID, HKEY, T0).unwrap();
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 100_000,
            })
            .unwrap();
            let root = v.root().unwrap();
            let a = v.create(root, b"a", 0o644).unwrap();
            let b = v.create(root, b"b", 0o644).unwrap();
            // Alternate two files, so neither has two adjacent blocks.
            for i in 0..BLOCKS {
                v.write_at(a, i * 4096, &[1; 4096]).unwrap();
                v.write_at(b, i * 4096, &[2; 4096]).unwrap();
            }
            v.sync().unwrap();
            if shared {
                v.snapshot(b"s", true).unwrap();
            }
            let filler = v.create(root, b"filler", 0o644).unwrap();
            let mut len = 0;
            while v.write_at(filler, len, &[3; 65_536]).is_ok() {
                len += 65_536;
            }
            v.sync().unwrap();
            // Completed calls of one batch, up to the limit of the volume.
            let mut made = 0;
            while made < 2000
                && v.create(root, alloc::format!("n{made}").as_bytes(), 0o644)
                    .is_ok()
            {
                made += 1;
            }
            if punch {
                v.fallocate(a, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, BLOCKS * 4096)
            } else {
                v.truncate(a, 0)
            }
            .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            v.sync().unwrap_or_else(|e| panic!("{what}: commit {e:?}"));
            for i in 0..made {
                v.lookup(root, alloc::format!("n{i}").as_bytes())
                    .unwrap_or_else(|e| panic!("{what}: n{i} lost: {e:?}"));
            }
            assert!(v.check().ok(), "{what}");
        }
    }
}

/// Data and tree nodes of a file written in random order alternate on the
/// volume, so freeing one old node changes a leaf far away, and so on. The
/// limit must cover that chain (`Store::commit` compares the two in test
/// builds); it decides when a batch on a nearly full volume must commit.
#[test]
fn the_limit_covers_a_scattered_file() {
    for (blocks, writes, step) in [(60_000, 4000u64, 1009), (120_000, 12_000, 2017)] {
        let mut v = Volume::format(MemoryDisk::new(blocks), UUID, HKEY, (1, 0)).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        for i in 0..writes {
            v.write_at(f, i * step % writes * 4096, &[1; 4096]).unwrap();
        }
    }
}

/// A volume that refuses every write still lets files be emptied, also those
/// that are empty already, and deleted.
#[test]
fn truncate_and_unlink_work_on_a_full_volume() {
    for batched in [false, true] {
        let mut v = Volume::format(MemoryDisk::new(4096), UUID, HKEY, T0).unwrap();
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 500,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let name = |i: u32| alloc::format!("f{i}").into_bytes();
        let mut files = Vec::new();
        for i in 0..40 {
            files.push(v.create(root, &name(i), 0o644).unwrap());
        }
        for (i, f) in files.iter().enumerate().skip(10) {
            let mut at = 0;
            while v.write_at(*f, at, &[i as u8; 3 * 4096]).is_ok() {
                at += 3 * 4096;
                if at > 400_000 {
                    break;
                }
            }
        }
        // Fill what is left with the smallest changes.
        let mut n = 0;
        while v.create(root, &name(1000 + n), 0o644).is_ok() {
            n += 1;
        }
        assert_eq!(v.create(root, b"no", 0o644), Err(NxfsError::NoSpace));
        for f in &files {
            v.truncate(*f, 0).unwrap();
            v.truncate(*f, 0).unwrap();
        }
        for i in 0..40 {
            v.unlink(root, &name(i)).unwrap();
        }
        v.sync().unwrap();
        assert!(v.check().ok());
        assert!(v.create(root, b"yes", 0o644).is_ok());
    }
}
