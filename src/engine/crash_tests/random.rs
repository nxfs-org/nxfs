// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Crash sweeps over seeded random workloads.
//!
//! The named sweeps above crash hand-written sequences. Here a generator
//! builds valid random sequences of every `Op` kind (namespace, data,
//! links, exchange, xattrs, preallocation, punch and zero, snapshots and
//! their deletion, LZ4), in per-call and batched durability, and each run
//! goes through the same `sweep_run`: crash at every write and flush with
//! every variant, recover, fsck, compare with the model before or after the
//! in-flight operation, crash recovery itself and recover again.
//!
//! Also a store-level B-tree sweep: random inserts and deletes per
//! transaction, crashed at every event of every commit; each crash image
//! must mount, pass fsck and hold exactly the tree before or after that
//! commit.
//!
//! CI runs a few seeds; `NXFS_RANDOM_SEEDS=n` (and `NXFS_RANDOM_SEED0`) runs
//! more, e.g. the ignored heavy test in release.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::super::format::{FIRST_SUBVOL, Key};
use super::super::fsck;
use super::super::store::Store;
use super::*;

const NAMES: [&str; 10] = ["a", "b", "c", "d", "e", "d/a", "d/b", "d/c", "e/a", "e/b"];
const XNAMES: [&str; 3] = ["user.a", "user.b", "user.c"];
const SNAPS: [&str; 3] = ["s1", "s2", "s3"];

#[derive(Clone)]
enum Kind {
    /// Inode id, shared by hard links.
    File(u32),
    Dir,
}

/// Just enough of the namespace to generate only valid calls (`apply`
/// unwraps every result); the visible state itself is recorded from the
/// volume by `record_mode`.
#[derive(Default)]
struct Gen {
    names: BTreeMap<&'static str, Kind>,
    xattrs: BTreeMap<u32, Vec<&'static str>>,
    snaps: Vec<&'static str>,
    /// Snapshot names ever used: a deleted one stays taken until its drop
    /// completes (docs/API.md 8), so names are never reused.
    used_snaps: Vec<&'static str>,
    next_ino: u32,
}

fn parent(p: &str) -> Option<&str> {
    p.split_once('/').map(|(d, _)| d)
}

impl Gen {
    fn parent_ok(&self, p: &str) -> bool {
        parent(p).is_none_or(|d| matches!(self.names.get(d), Some(Kind::Dir)))
    }
    fn files(&self) -> Vec<(&'static str, u32)> {
        self.names
            .iter()
            .filter_map(|(&n, k)| match k {
                Kind::File(i) => Some((n, *i)),
                Kind::Dir => None,
            })
            .collect()
    }
    fn free_names(&self) -> Vec<&'static str> {
        NAMES
            .iter()
            .copied()
            .filter(|n| !self.names.contains_key(n) && self.parent_ok(n))
            .collect()
    }
    fn empty_dirs(&self) -> Vec<&'static str> {
        self.names
            .iter()
            .filter(|(n, k)| {
                matches!(k, Kind::Dir) && !self.names.keys().any(|c| parent(c) == Some(n))
            })
            .map(|(&n, _)| n)
            .collect()
    }
    fn links(&self, ino: u32) -> usize {
        self.files().iter().filter(|f| f.1 == ino).count()
    }

    /// One valid op, or None if the drawn kind is not possible now.
    fn op(&mut self, rng: &mut Rng, batched: bool) -> Option<Op> {
        let pick = |rng: &mut Rng, n: usize| rng.below(n as u64) as usize;
        let files = self.files();
        let free = self.free_names();
        match rng.below(20) {
            0..=2 => {
                let n = *free.get(pick(rng, free.len().max(1)))?;
                self.next_ino += 1;
                self.names.insert(n, Kind::File(self.next_ino));
                Some(Op::Create(n))
            }
            3 => {
                let n = *free.get(pick(rng, free.len().max(1)))?;
                self.names.insert(n, Kind::Dir);
                Some(Op::Mkdir(n))
            }
            4..=6 => {
                let (f, _) = *files.get(pick(rng, files.len().max(1)))?;
                let off = rng.below(40) * 1531;
                let len = 1 + rng.below(3) as usize * 9000 + rng.below(700) as usize;
                Some(Op::Write(f, off, len, 1 + rng.below(250) as u8))
            }
            7 => {
                let (f, _) = *files.get(pick(rng, files.len().max(1)))?;
                Some(Op::Truncate(f, rng.below(60_000)))
            }
            8 => {
                let (f, _) = *files.get(pick(rng, files.len().max(1)))?;
                self.names.remove(f);
                Some(Op::Unlink(f))
            }
            9 => {
                // A file onto a free name or onto another inode's name.
                let (a, ia) = *files.get(pick(rng, files.len().max(1)))?;
                let mut targets: Vec<&'static str> = free.clone();
                targets.extend(files.iter().filter(|f| f.1 != ia).map(|f| f.0));
                let b = *targets.get(pick(rng, targets.len().max(1)))?;
                let k = self.names.remove(a)?;
                self.names.insert(b, k);
                Some(Op::Rename(a, b))
            }
            10 => {
                let dirs = self.empty_dirs();
                let d = *dirs.get(pick(rng, dirs.len().max(1)))?;
                self.names.remove(d);
                Some(Op::Rmdir(d))
            }
            11 => {
                let (a, ia) = *files.get(pick(rng, files.len().max(1)))?;
                let b = *free.get(pick(rng, free.len().max(1)))?;
                if self.links(ia) >= 3 {
                    return None;
                }
                self.names.insert(b, Kind::File(ia));
                Some(Op::Link(a, b))
            }
            12 => {
                let a = *files.get(pick(rng, files.len().max(1)))?;
                let others: Vec<_> = files.iter().filter(|f| f.1 != a.1).collect();
                let b = **others.get(pick(rng, others.len().max(1)))?;
                self.names.insert(a.0, Kind::File(b.1));
                self.names.insert(b.0, Kind::File(a.1));
                Some(Op::Exchange(a.0, b.0))
            }
            13 => {
                let (f, i) = *files.get(pick(rng, files.len().max(1)))?;
                let x = XNAMES[pick(rng, XNAMES.len())];
                let set = self.xattrs.entry(i).or_default();
                if !set.contains(&x) {
                    set.push(x);
                }
                let len = [5usize, 300, 5000][pick(rng, 3)];
                Some(Op::SetX(f, x, len, 1 + rng.below(250) as u8))
            }
            14 => {
                let (f, i) = *files.get(pick(rng, files.len().max(1)))?;
                let set = self.xattrs.get_mut(&i)?;
                if set.is_empty() {
                    return None;
                }
                let x = set.remove(pick(rng, set.len()));
                Some(Op::RemoveX(f, x))
            }
            15 => {
                let (f, _) = *files.get(pick(rng, files.len().max(1)))?;
                let mode = [
                    0,
                    FALLOC_KEEP_SIZE,
                    FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE,
                    FALLOC_KEEP_SIZE | FALLOC_ZERO_RANGE,
                ][pick(rng, 4)];
                let off = rng.below(30) * 2048;
                let len = 1 + rng.below(6) * 4096 + rng.below(3000);
                Some(Op::Falloc(f, mode, off, len))
            }
            // snapshot and delete_subvol commit by themselves (docs/API.md 8),
            // which the batched recording does not model.
            16 if !batched => {
                let n = *SNAPS.iter().find(|s| !self.used_snaps.contains(s))?;
                self.snaps.push(n);
                self.used_snaps.push(n);
                Some(Op::Snapshot(n, rng.below(2) == 0))
            }
            17 if !batched => {
                if self.snaps.is_empty() {
                    return None;
                }
                let n = self.snaps.remove(pick(rng, self.snaps.len()));
                Some(Op::DeleteSnap(n))
            }
            18 => {
                let (f, _) = *files.get(pick(rng, files.len().max(1)))?;
                Some(Op::Compress(f))
            }
            _ => batched.then_some(Op::Sync),
        }
    }
}

/// A valid random workload: a short setup (not crashed) and `n` ops.
fn workload(seed: u64, n: usize, batched: bool) -> (Vec<Op>, Vec<Op>) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut g = Gen::default();
    let mut setup = Vec::new();
    for _ in 0..200 {
        if setup.len() >= 6 {
            break;
        }
        if let Some(op) = g.op(&mut rng, false) {
            setup.push(op);
        }
    }
    let mut ops = Vec::new();
    for _ in 0..n * 50 {
        if ops.len() >= n {
            break;
        }
        if let Some(op) = g.op(&mut rng, batched) {
            ops.push(op);
        }
    }
    if batched {
        ops.push(Op::Sync);
    }
    (setup, ops)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(default)
}

fn random_sweeps(default_seeds: u64, n: usize) {
    let seeds = env_u64("NXFS_RANDOM_SEEDS", default_seeds);
    let seed0 = env_u64("NXFS_RANDOM_SEED0", 1);
    for s in seed0..seed0 + seeds {
        for batched in [false, true] {
            let (setup, ops) = workload(s, n, batched);
            let name = alloc::format!("random seed {s} batched {batched}");
            std::println!("{name}: setup {setup:?}\n  ops {ops:?}");
            let run = record_mode(2048, 512, &setup, &ops, batched);
            sweep_run(&name, run);
        }
    }
}

#[test]
fn crash_sweep_random_workloads() {
    random_sweeps(2, 8);
}

/// `cargo test --release --features test-internals --lib
/// crash_sweep_random_workloads_heavy -- --ignored --nocapture`
/// (`NXFS_RANDOM_SEEDS`, `NXFS_RANDOM_SEED0` select the seeds).
#[test]
#[ignore = "heavy: many random workloads, run in release"]
fn crash_sweep_random_workloads_heavy() {
    random_sweeps(40, 16);
}

const TY: u8 = 200;
type Tree = BTreeMap<Key, Vec<u8>>;

fn tree_of<D: BlockDevice>(s: &mut Store<D>) -> Tree {
    s.range(
        FIRST_SUBVOL,
        Key::new(0, TY, 0),
        Key::new(u64::MAX, TY, u64::MAX),
        usize::MAX,
    )
    .unwrap()
    .into_iter()
    .filter(|(k, _)| k.ty == TY)
    .collect()
}

fn btree_sweep(seed: u64, rounds: u64, per_round: u64) -> u64 {
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(4096),
        log: log.clone(),
    };
    let mut s = Store::format_with(dev, UUID, HKEY, 1000, 1024).unwrap();
    let mut m = Tree::new();
    let mut rng = Rng(seed | 1);
    let mut images = 0;
    for round in 0..rounds {
        let before = m.clone();
        let base = s.dev.img.clone();
        log.borrow_mut().clear();
        s.begin().unwrap();
        for _ in 0..per_round {
            let k = Key::new(rng.below(1500), TY, rng.below(3));
            if rng.below(3) == 0 {
                let present = m.remove(&k).is_some();
                assert_eq!(s.delete(FIRST_SUBVOL, &k).unwrap(), present);
            } else {
                let len = rng.below(600) as usize;
                let v: Vec<u8> = (0..len)
                    .map(|i| (i as u64 ^ k.objectid ^ round) as u8)
                    .collect();
                s.insert(FIRST_SUBVOL, k, &v).unwrap();
                m.insert(k, v);
            }
        }
        s.commit((2000 + round, 0)).unwrap();
        let events = log.borrow().clone();
        assert!(!events.is_empty(), "commit wrote nothing");
        for k in 0..=events.len() {
            for var in VARIANTS {
                let img = crash_image(&base, &events, k, var);
                let ctx = alloc::format!(
                    "btree seed {seed} round {round} event {k}/{} {var:?}",
                    events.len()
                );
                let mut c = Store::mount(CrashDisk::from_image(img), false)
                    .unwrap_or_else(|e| panic!("{ctx}: mount failed: {e:?}"));
                let r = fsck::check(&mut c);
                assert!(r.ok(), "{ctx}: fsck: {:#?}", r.problems);
                let got = tree_of(&mut c);
                assert!(
                    got == before || got == m,
                    "{ctx}: tree matches neither before nor after the commit"
                );
                if k == events.len() && matches!(var, Variant::Prefix) {
                    assert!(got == m, "{ctx}: completed commit not visible");
                }
                images += 1;
            }
        }
    }
    let mut depth = 0;
    s.walk(FIRST_SUBVOL, &mut |_, n| {
        depth = depth.max(n.level);
        Ok(())
    })
    .unwrap();
    assert!(depth >= 1, "workload must split the tree (depth {depth})");
    images
}

#[test]
fn crash_sweep_btree_random_commits() {
    let seeds = env_u64("NXFS_RANDOM_SEEDS", 1);
    let seed0 = env_u64("NXFS_RANDOM_SEED0", 1);
    for s in seed0..seed0 + seeds {
        let images = btree_sweep(s, 6, 150);
        std::println!("btree seed {s}: {images} crash images");
    }
}
