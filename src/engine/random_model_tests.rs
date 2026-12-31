// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Randomized operations compared against an in-memory model, with the online
//! metadata check running between changes: single disks, pools, encrypted
//! subvolumes, full volumes, member changes, and damaged metadata blocks.
//! `NXFS_SEEDS` overrides the default seed count per test, and `NXFS_SHARD=i/n`
//! shards cases across processes.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fsck::CheckOptions;
use super::pool::{Pool, PoolOptions};
use super::pool_test_help::{MOUNTED, SIZE, bad_copies, closed, disks, pool_with};
use super::store::Discards;
use super::tests::{HKEY, Rng, Shard, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

type FileMap = BTreeMap<String, Vec<u8>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnlineEnd {
    Completed,
    NoSpace,
    StateChanged,
}

#[derive(Default, Debug)]
struct RunCounts {
    ops: u64,
    no_space: u64,
    clones: u64,
    snapshots_created: u64,
    snapshots_deleted: u64,
    online_completed: u64,
    online_stopped_no_space: u64,
    online_stopped_state_changed: u64,
    crash_checks: u64,
    removals_finished: u64,
    rebuilds_finished: u64,
    removal_no_space_during_check: u64,
    removal_no_space_after_check: u64,
    unlinks_refused: u64,
}

impl RunCounts {
    fn add(&mut self, other: &Self) {
        self.ops += other.ops;
        self.no_space += other.no_space;
        self.clones += other.clones;
        self.snapshots_created += other.snapshots_created;
        self.snapshots_deleted += other.snapshots_deleted;
        self.online_completed += other.online_completed;
        self.online_stopped_no_space += other.online_stopped_no_space;
        self.online_stopped_state_changed += other.online_stopped_state_changed;
        self.crash_checks += other.crash_checks;
        self.removals_finished += other.removals_finished;
        self.rebuilds_finished += other.rebuilds_finished;
        self.removal_no_space_during_check += other.removal_no_space_during_check;
        self.removal_no_space_after_check += other.removal_no_space_after_check;
        self.unlinks_refused += other.unlinks_refused;
    }
}

struct ModelVolume<D: BlockDevice> {
    volume: Volume<D>,
    files: FileMap,
    attrs: BTreeMap<String, Vec<u8>>,
    snapshots: BTreeMap<u64, FileMap>,
    rng: Rng,
    step_count: u64,
    max_file_bytes: usize,
    lz4: bool,
    encrypted: bool,
    context: String,
    counts: RunCounts,
}

fn seed_count(default: u64) -> u64 {
    std::env::var("NXFS_SEEDS").map_or(default, |s| s.parse().unwrap())
}

fn seed_rng(seed: u64) -> Rng {
    let mut rng = Rng(seed.wrapping_mul(0x1234_5678_9abc_def1) | 1);
    for _ in 0..5 {
        rng.next();
    }
    rng
}

fn member_uuid(seed: u64, round: u64) -> [u8; 16] {
    let mut id = [0u8; 16];
    id[0] = 0xa5;
    id[1..8].copy_from_slice(&seed.to_le_bytes()[..7]);
    id[8..16].copy_from_slice(&round.to_le_bytes());
    id
}

fn random_mount_options(rng: &mut Rng, lz4: bool) -> MountOptions {
    MountOptions {
        inline_data: rng.below(2) == 0,
        compress: lz4 && rng.below(2) == 0,
        locality: rng.below(4) == 0,
        cache_limit: [16, 64, 4096][rng.below(3) as usize],
        bitmap_bytes: [None, Some(0), Some(200)][rng.below(3) as usize],
        discards: match rng.below(3) {
            0 => Discards::InCommit,
            1 => Discards::OnRequest,
            _ => Discards::Never,
        },
        ..MountOptions::default()
    }
}

impl<D: BlockDevice> ModelVolume<D> {
    fn new(
        volume: Volume<D>,
        seed: u64,
        max_file_bytes: usize,
        lz4: bool,
        context: String,
    ) -> Self {
        Self {
            volume,
            files: FileMap::new(),
            attrs: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            rng: Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed) | 1),
            step_count: 0,
            max_file_bytes,
            lz4,
            encrypted: false,
            context,
            counts: RunCounts::default(),
        }
    }

    fn random_data(&mut self, len: usize) -> Vec<u8> {
        let kind = self.rng.below(5);
        let base = self.rng.next();
        let mut x = base | 1;
        (0..len)
            .map(|i| {
                if i.is_multiple_of(8) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                }
                match kind {
                    0 => (base as u8).wrapping_add((i / 700) as u8) | 1,
                    1 => (x >> ((i % 8) * 8)) as u8,
                    2 => 0,
                    3 => {
                        if (i / BLOCK).is_multiple_of(2) {
                            (x >> ((i % 8) * 8)) as u8
                        } else {
                            base as u8
                        }
                    }
                    _ => ((i as u64 * 7 + base) >> 3) as u8,
                }
            })
            .collect()
    }

    fn random_offset(&mut self) -> usize {
        let byte = self.rng.below(self.max_file_bytes as u64) as usize;
        match self.rng.below(3) {
            0 => byte,
            _ => byte / BLOCK * BLOCK,
        }
    }

    fn random_len(&mut self) -> usize {
        match self.rng.below(5) {
            0 => 1 + self.rng.below(300) as usize,
            1 => 1 + self.rng.below(self.max_file_bytes as u64 / 2) as usize,
            2 => BLOCK,
            _ => (1 + self.rng.below(20) as usize) * BLOCK,
        }
    }

    fn read_all(&mut self, file: InodeRef) -> Vec<u8> {
        let size = self.volume.getattr(file).unwrap().size as usize;
        let mut buf = vec![0xEEu8; size];
        let got = self.volume.read_at(file, 0, &mut buf).unwrap();
        assert_eq!(got, size);
        buf
    }

    fn assert_same(&self, what: &str, name: &str, got: &[u8], want: &[u8]) {
        if got != want {
            let at = got.iter().zip(want).position(|(a, b)| a != b);
            panic!(
                "{} step {}: {what} {name}: len {} want {}, first difference {at:?}",
                self.context,
                self.step_count,
                got.len(),
                want.len()
            );
        }
    }

    fn verify_model(&mut self) {
        let root = self.volume.root().unwrap();
        for (name, want) in self.files.clone() {
            let file = self.volume.lookup(root, name.as_bytes()).unwrap();
            let got = self.read_all(file);
            self.assert_same("file", &name, &got, &want);
        }
        for (name, want) in self.attrs.clone() {
            let file = self.volume.lookup(root, name.as_bytes()).unwrap();
            assert_eq!(
                self.volume.get_xattr(file, b"user.x").unwrap(),
                want,
                "{} step {}: attr {name}",
                self.context,
                self.step_count
            );
        }
        for (id, files) in self.snapshots.clone() {
            let snap_root = self.volume.root_in(id).unwrap();
            for (name, want) in files {
                let file = self
                    .volume
                    .lookup_in(id, snap_root, name.as_bytes())
                    .unwrap();
                let size = self.volume.getattr_in(id, file).unwrap().size as usize;
                let mut buf = vec![0xEEu8; size];
                assert_eq!(self.volume.read_at_in(id, file, 0, &mut buf).unwrap(), size);
                self.assert_same("snapshot file", &name, &buf, &want);
            }
        }
    }

    /// After a failed change, bytes outside `from..to` are unchanged and bytes
    /// inside are either the old value, `new_byte(i)`, or zero past old EOF.
    fn verify_after_failure(
        &mut self,
        name: &str,
        file: InodeRef,
        from: usize,
        to: usize,
        new_byte: impl Fn(usize) -> u8,
    ) {
        let got = self.read_all(file);
        let old = self.files[name].clone();
        for i in 0..got.len().max(old.len()) {
            let g = got.get(i).copied();
            let o = old.get(i).copied();
            let ok = g == o
                || (i >= from && i < to && g == Some(new_byte(i)))
                || (i >= old.len() && g == Some(0));
            assert!(
                ok,
                "{} step {}: {name} byte {i} after failure: {g:?} old {o:?}",
                self.context, self.step_count
            );
        }
        self.files.insert(name.into(), got);
    }

    fn expect_ok<T>(&mut self, result: Result<T>, freeing: bool) -> Option<T> {
        self.counts.ops += 1;
        match result {
            Ok(value) => Some(value),
            Err(NxfsError::NoSpace) if !freeing => {
                self.counts.no_space += 1;
                None
            }
            Err(e) => panic!(
                "{} step {}: {e:?} (freeing {freeing})",
                self.context, self.step_count
            ),
        }
    }

    fn step(&mut self) {
        self.step_count += 1;
        let root = self.volume.root().unwrap();
        let name = format!("f{}", self.rng.below(10));
        let file = self.volume.lookup(root, name.as_bytes()).ok();
        assert_eq!(file.is_some(), self.files.contains_key(&name));
        let choice = self.rng.below(32);
        if choice < 10 {
            let f = match file {
                Some(f) => f,
                None => {
                    let r = self.volume.create(root, name.as_bytes(), 0o644);
                    let Some(f) = self.expect_ok(r, false) else {
                        return;
                    };
                    self.files.insert(name.clone(), Vec::new());
                    f
                }
            };
            let (off, len) = (self.random_offset(), self.random_len());
            let data = self.random_data(len);
            let r = self.volume.write_at(f, off as u64, &data);
            let n = match self.expect_ok(r, false) {
                Some(n) => n,
                None => {
                    self.verify_after_failure(&name, f, off, off + len, |i| data[i - off]);
                    return;
                }
            };
            assert!(n > 0 && n <= len);
            let entry = self.files.get_mut(&name).unwrap();
            if entry.len() < off + n {
                entry.resize(off + n, 0);
            }
            entry[off..off + n].copy_from_slice(&data[..n]);
            let got = self.read_all(f);
            let want = self.files[&name].clone();
            self.assert_same("write", &name, &got, &want);
            return;
        }
        match (choice, file) {
            (10..=11, _) if self.lz4 => {
                let on = self.rng.below(2) == 0;
                self.volume.set_compress(on).unwrap();
            }
            (12, Some(f)) if self.lz4 => {
                let on = self.rng.below(2) == 0;
                let r = self.volume.set_compression(f, on);
                self.expect_ok(r, false);
            }
            (13..=14, Some(_)) => {
                // Unlink is class 3 (never NoSpace) only when no snapshot shares
                // nodes; with snapshots it is class 2 (SPACE.md section 5.1).
                let unshared = self.snapshots.is_empty();
                let r = self.volume.unlink(root, name.as_bytes());
                if self.expect_ok(r, unshared).is_some() {
                    self.files.remove(&name);
                    self.attrs.remove(&name);
                } else {
                    self.counts.unlinks_refused += 1;
                }
            }
            (15..=16, Some(f)) => {
                let to = self.random_offset();
                let r = self.volume.truncate(f, to as u64);
                if self.expect_ok(r, false).is_some() {
                    self.files.get_mut(&name).unwrap().resize(to, 0);
                } else {
                    self.verify_after_failure(&name, f, 0, 0, |_| 0);
                }
            }
            (17..=20, Some(f)) => {
                let (off, len) = (self.random_offset(), self.random_len());
                let mode = [
                    FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
                    FALLOC_ZERO_RANGE,
                    FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
                    0,
                    FALLOC_KEEP_SIZE,
                ][self.rng.below(5) as usize];
                let r = self.volume.fallocate(f, mode, off as u64, len as u64);
                if self.expect_ok(r, false).is_some() {
                    let entry = self.files.get_mut(&name).unwrap();
                    if mode & FALLOC_KEEP_SIZE == 0 && entry.len() < off + len {
                        entry.resize(off + len, 0);
                    }
                    if mode & (FALLOC_PUNCH_HOLE | FALLOC_ZERO_RANGE) != 0 {
                        let end = entry.len().min(off + len);
                        if off < end {
                            entry[off..end].fill(0);
                        }
                    }
                } else if mode & (FALLOC_PUNCH_HOLE | FALLOC_ZERO_RANGE) != 0 {
                    self.verify_after_failure(&name, f, off, off + len, |_| 0);
                } else {
                    self.verify_after_failure(&name, f, 0, 0, |_| 0);
                }
            }
            (21..=24 | 27, _) if self.encrypted => {}
            (21..=24, Some(f)) => {
                let target_name = format!("f{}", self.rng.below(10));
                let Ok(target) = self.volume.lookup(root, target_name.as_bytes()) else {
                    return;
                };
                let (src_off, mut dst_off) = (self.random_offset(), self.random_offset());
                let len = self.random_len();
                if self.rng.below(4) != 0 {
                    dst_off = dst_off / BLOCK * BLOCK + src_off % BLOCK;
                }
                if target_name == name && src_off < dst_off + len && dst_off < src_off + len {
                    return;
                }
                let r =
                    self.volume
                        .clone_range(f, src_off as u64, target, dst_off as u64, len as u64);
                let src = self.files[&name].clone();
                match self.expect_ok(r, false) {
                    Some(n) => {
                        let n = n as usize;
                        let avail = src.len().saturating_sub(src_off).min(len);
                        assert!(
                            n <= avail,
                            "{} step {}: cloned {n} of {avail}",
                            self.context,
                            self.step_count
                        );
                        if n == 0 {
                            assert_eq!(avail, 0);
                            return;
                        }
                        let entry = self.files.get_mut(&target_name).unwrap();
                        if entry.len() < dst_off + n {
                            entry.resize(dst_off + n, 0);
                        }
                        entry[dst_off..dst_off + n].copy_from_slice(&src[src_off..src_off + n]);
                        self.counts.clones += 1;
                    }
                    None => {
                        self.verify_after_failure(
                            &target_name,
                            target,
                            dst_off,
                            dst_off + len,
                            |i| src.get(src_off + i - dst_off).copied().unwrap_or(0),
                        );
                    }
                }
                let got = self.read_all(target);
                let want = self.files[&target_name].clone();
                self.assert_same("clone", &target_name, &got, &want);
            }
            (25, Some(f)) => {
                // Keep the previous length often to exercise in-place replacement.
                let len = match self.attrs.get(&name) {
                    Some(prev) if self.rng.below(3) != 0 => prev.len(),
                    _ => 1 + self.rng.below(2500) as usize,
                };
                let value = self.random_data(len);
                let r = self.volume.set_xattr(f, b"user.x", &value, 0);
                if self.expect_ok(r, false).is_some() {
                    self.attrs.insert(name, value);
                }
            }
            (26, Some(f)) => {
                let mode = self.rng.below(0o1000) as u32;
                let r = self.volume.setattr(f, Some(mode), None, None, None, None);
                self.expect_ok(r, false);
            }
            (27, _) => {
                if self.snapshots.len() < 3 {
                    let read_only = self.rng.below(2) == 0;
                    let r = self
                        .volume
                        .snapshot(format!("s{}", self.step_count).as_bytes(), read_only);
                    if let Some(id) = self.expect_ok(r, false) {
                        self.snapshots.insert(id, self.files.clone());
                        self.counts.snapshots_created += 1;
                    }
                }
            }
            (28, _) => {
                if let Some(&id) = self.snapshots.keys().nth(self.rng.below(3) as usize) {
                    let r = self.volume.delete_subvol(id);
                    self.expect_ok(r, true);
                    self.snapshots.remove(&id);
                    self.counts.snapshots_deleted += 1;
                }
            }
            (29, _) => {
                let count = 1 + self.rng.below(64) as usize;
                if self.rng.below(2) == 0 {
                    self.volume.discard_pending(count);
                } else {
                    let from = self.rng.below(self.volume.statfs().0);
                    let min = self.rng.below(8);
                    let r = self.volume.trim(from, u64::MAX, min).map(|_| ());
                    self.expect_ok(r, true);
                }
            }
            (30, Some(f)) => {
                let r = self.volume.fsync(f);
                self.expect_ok(r, true);
            }
            (31, _) => {
                let r = self.volume.sync();
                self.expect_ok(r, true);
            }
            _ => {}
        }
    }

    fn check_whole(&mut self) {
        self.volume.sync().unwrap();
        self.verify_model();
        let report = self.volume.check();
        assert!(
            report.ok(),
            "{} step {}: {:#?}",
            self.context,
            self.step_count,
            report.problems
        );
    }

    /// Run an online metadata check while interleaving model steps. Returns
    /// true when the check reached the end, or false when stopped for NoSpace.
    fn run_online_check(&mut self, max_interleaved_steps: u64) -> bool {
        // Windows of one group, or of a few leaves of the extent tree.
        let few = self.step_count.is_multiple_of(2);
        super::fsck_windows::TEST_LEAVES.set(few.then_some(2));
        let opts = CheckOptions {
            window_blocks: if few { 0 } else { 1024 },
        };
        let mut cur = match self.volume.check_online_begin(&opts) {
            Ok(c) => c,
            Err(e) => panic!(
                "{} step {}: online begin {e:?}",
                self.context, self.step_count
            ),
        };
        let budget = 1 + self.rng.below(12) as usize;
        let completed = loop {
            for _ in 0..self.rng.below(max_interleaved_steps) {
                self.step();
            }
            match self.volume.check_online_step(&mut cur, budget) {
                Ok(false) => {}
                Ok(true) => break true,
                Err(NxfsError::NoSpace) => break false,
                Err(e) => panic!(
                    "{} step {}: online step {e:?}",
                    self.context, self.step_count
                ),
            }
        };
        let report = self.volume.check_online_end(cur);
        assert!(!self.volume.store.has_check_pin(), "{}", self.context);
        if completed {
            self.counts.online_completed += 1;
            assert!(
                report.ok(),
                "{} step {}: online check {:#?}",
                self.context,
                self.step_count,
                report.problems
            );
        } else {
            self.counts.online_stopped_no_space += 1;
            assert!(
                report.problems.is_empty(),
                "{} step {}: stopped online check reported {:#?}",
                self.context,
                self.step_count,
                report.problems
            );
        }
        completed
    }

    /// Fill the volume leaving only a few blocks free; returns false if the
    /// filler file could not be created.
    fn fill_nearly_full(&mut self) -> bool {
        let root = self.volume.root().unwrap();
        self.volume.set_compress(false).unwrap();
        let file = match self.volume.create(root, b"zfill", 0o644) {
            Ok(file) => file,
            Err(e) => {
                assert_eq!(e, NxfsError::NoSpace, "{}", self.context);
                return false;
            }
        };
        let mut off = 0u64;
        let gap = 1 + self.rng.below(3);
        for len in [32usize, 4, 1] {
            let data: Vec<u8> = (0..len * BLOCK)
                .map(|i| (i * 31 + i / 255) as u8 | 1)
                .collect();
            loop {
                match self.volume.write_at(file, off, &data) {
                    Ok(n) => off += n as u64 + if len == 1 { gap * BLOCK as u64 } else { 0 },
                    Err(e) => {
                        assert_eq!(e, NxfsError::NoSpace, "{}", self.context);
                        break;
                    }
                }
            }
        }
        let punch_count = self.rng.below(12);
        for _ in 0..punch_count {
            let at = self.rng.below(off / BLOCK as u64 + 1) * BLOCK as u64;
            let _ =
                self.volume
                    .fallocate(file, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, at, BLOCK as u64);
        }
        true
    }

    fn unfill(&mut self) {
        let root = self.volume.root().unwrap();
        self.volume.unlink(root, b"zfill").unwrap();
    }

    /// Delete snapshots first so remaining file unlinks are unshared class 3.
    fn empty(&mut self) {
        let root = self.volume.root().unwrap();
        for id in self.snapshots.keys().copied().collect::<Vec<_>>() {
            self.volume.delete_subvol(id).unwrap();
        }
        self.snapshots.clear();
        for name in self.files.keys().cloned().collect::<Vec<_>>() {
            self.volume.unlink(root, name.as_bytes()).unwrap();
        }
        self.files.clear();
        self.attrs.clear();
    }
}

#[test]
fn random_single_volume_matches_model_with_online_check() {
    let mut shard = Shard::new();
    let mut counts = RunCounts::default();
    for seed in 1..=seed_count(2) {
        if !shard.mine() {
            continue;
        }
        let mut rng = seed_rng(seed);
        let lz4 = rng.below(3) != 0;
        let opts = random_mount_options(&mut rng, lz4);
        // Alternate between tight and spacious volumes on the first two seeds.
        let blocks = [1536usize, 4096, 1200][((seed - 1) as usize) % 3];
        let v = Volume::format_features(
            MemoryDisk::new(blocks),
            UUID,
            HKEY,
            (1000, 0),
            1024,
            if lz4 {
                WITH_LZ4 | WITH_INLINE
            } else {
                WITH_INLINE
            },
        )
        .unwrap();
        let v = Volume::mount_with(v.unmount().unwrap(), false, (2000, 0), &opts).unwrap();
        let context = format!(
            "single seed {seed} blocks {blocks} lz4 {lz4} inline {} compress {} locality {} cache {} discards {:?}",
            opts.inline_data, opts.compress, opts.locality, opts.cache_limit, opts.discards
        );
        let mut model = ModelVolume::new(v, seed, 90 * BLOCK, lz4, context);
        let batched = rng.below(2) == 0;
        if batched {
            model
                .volume
                .set_durability(Durability::Batched {
                    max_dirty_nodes: 64,
                })
                .unwrap();
        }
        for round in 0..4 {
            for _ in 0..60 {
                model.step();
            }
            let filled = round % 2 == 1 && model.fill_nearly_full();
            for _ in 0..60 {
                model.step();
            }
            model.run_online_check(5);
            model.check_whole();
            if filled {
                model.unfill();
            }
            if rng.below(2) == 0 {
                // Simulate a crash while an online check pin is held.
                let cur = model
                    .volume
                    .check_online_begin(&CheckOptions::default())
                    .unwrap();
                for _ in 0..20 {
                    model.step();
                }
                model.volume.commit_batch().unwrap();
                let copy = model.volume.store.dev.clone();
                let mut mounted = Volume::mount_with(copy, false, (3000, 0), &opts).unwrap();
                let report = mounted.check();
                assert!(
                    report.ok(),
                    "{} crash round {round}: {:#?}",
                    model.context,
                    report.problems
                );
                drop(model.volume.check_online_end(cur));
                model.counts.crash_checks += 1;
            }
            if round == 2 {
                let dev = model.volume.unmount().unwrap();
                model.volume = Volume::mount_with(dev, false, (4000, 0), &opts).unwrap();
                if batched {
                    model
                        .volume
                        .set_durability(Durability::Batched {
                            max_dirty_nodes: 64,
                        })
                        .unwrap();
                }
            }
            model.check_whole();
            // After flushing discards and syncing, free space matches a fresh mount.
            model.volume.discard_pending(usize::MAX);
            model.volume.sync().unwrap();
            let fresh = Volume::mount_with(model.volume.store.dev.clone(), false, (3000, 0), &opts)
                .unwrap();
            assert_eq!(model.volume.statfs(), fresh.statfs(), "{}", model.context);
        }
        // Fill while pinned, then empty everything without adding space.
        let root = model.volume.root().unwrap();
        let cur = model
            .volume
            .check_online_begin(&CheckOptions::default())
            .unwrap();
        let filler = model.volume.create(root, b"full_pin", 0o644).ok();
        if let Some(f) = filler {
            let mut off = 0u64;
            while let Ok(n) = model
                .volume
                .write_at(f, off, &vec![(off >> 12) as u8 | 1; BLOCK])
            {
                off += n as u64 + BLOCK as u64;
            }
        }
        model.empty();
        if filler.is_some() {
            model.volume.unlink(root, b"full_pin").unwrap();
        }
        drop(model.volume.check_online_end(cur));
        model.check_whole();
        counts.add(&model.counts);
    }
    shard.report();
    std::eprintln!("single: {counts:?}");
    if shard.ran == shard.seen {
        assert!(counts.ops > 0);
        assert!(counts.online_completed > 0);
        assert!(counts.no_space > 0);
        assert!(counts.clones > 0);
        assert!(counts.snapshots_created > 0);
    }
}

fn run_pool(profile: u8, member_count: usize, seed: u64, with_online_check: bool) -> RunCounts {
    let profile_seed = seed ^ (u64::from(profile) << 40) ^ ((member_count as u64) << 32);
    let mut rng = seed_rng(profile_seed);
    let opts = random_mount_options(&mut rng, true);
    let devs = closed(pool_with(
        disks(member_count),
        profile,
        WITH_LZ4 | WITH_INLINE,
    ));
    let mount = |devs: Vec<MemoryDisk>| {
        Volume::mount_pool_with(devs, MOUNTED, &opts, &PoolOptions::default()).unwrap()
    };
    let context = format!(
        "pool seed {seed} profile {profile} members {member_count} online {with_online_check} inline {} compress {} locality {} cache {} discards {:?}",
        opts.inline_data, opts.compress, opts.locality, opts.cache_limit, opts.discards
    );
    let mut model: ModelVolume<Pool<MemoryDisk>> =
        ModelVolume::new(mount(devs), profile_seed, 150 * BLOCK, true, context);
    let batched = rng.below(2) == 0;
    if batched {
        model
            .volume
            .set_durability(Durability::Batched {
                max_dirty_nodes: 64,
            })
            .unwrap();
    }
    for round in 0..3 {
        for _ in 0..50 {
            model.step();
        }
        let filled = round % 2 == 1 && model.fill_nearly_full();
        for _ in 0..50 {
            model.step();
        }
        if with_online_check {
            model.run_online_check(5);
        }
        model.check_whole();
        if filled {
            model.unfill();
        }
        let bad = bad_copies(&mut model.volume);
        assert!(bad.is_empty(), "{} round {round}: {bad:?}", model.context);
        if round == 1 {
            let devs = closed(model.volume);
            model.volume = mount(devs);
            if batched {
                model
                    .volume
                    .set_durability(Durability::Batched {
                        max_dirty_nodes: 64,
                    })
                    .unwrap();
            }
        }
    }
    model.empty();
    model.check_whole();
    model.counts
}

#[test]
fn random_pools_match_model() {
    let mut shard = Shard::new();
    let mut counts = RunCounts::default();
    for seed in 1..=seed_count(1) {
        for (profile, members) in [
            (PROFILE_RAIDZ1, 3),
            (PROFILE_RAIDZ1, 5),
            (PROFILE_RAIDZ2, 5),
            (PROFILE_MIRROR2, 2),
        ] {
            if !shard.mine() {
                continue;
            }
            counts.add(&run_pool(profile, members, seed, false));
        }
    }
    shard.report();
    std::eprintln!("pools: {counts:?}");
    if shard.ran == shard.seen {
        assert!(counts.ops > 0);
        assert!(counts.no_space > 0);
        assert!(counts.clones > 0);
        assert!(counts.snapshots_created > 0);
    }
}

#[test]
fn random_pools_match_model_with_online_check() {
    let mut shard = Shard::new();
    let mut counts = RunCounts::default();
    for seed in 1..=seed_count(1) {
        for (profile, members) in [
            (PROFILE_RAIDZ1, 3),
            (PROFILE_RAIDZ2, 5),
            (PROFILE_MIRROR2, 2),
        ] {
            if !shard.mine() {
                continue;
            }
            counts.add(&run_pool(profile, members, seed, true));
        }
    }
    shard.report();
    std::eprintln!("pools_online: {counts:?}");
    if shard.ran == shard.seen {
        assert!(counts.ops > 0);
        assert!(counts.online_completed > 0);
        assert!(counts.no_space > 0);
        assert!(counts.clones > 0);
    }
}

#[test]
fn random_encrypted_subvolume_matches_model_with_online_check() {
    use super::crypt::CRYPT_FLAG_LZ4;
    use super::crypt_store_tests::create_enc_root_flags;

    let mut shard = Shard::new();
    let mut counts = RunCounts::default();
    for seed in 1..=seed_count(2) {
        if !shard.mine() {
            continue;
        }
        let mut rng = seed_rng(seed);
        let lz4 = rng.below(3) != 0;
        let mut opts = random_mount_options(&mut rng, false);
        opts.compress = false;
        let blocks = [1536usize, 4096, 1200][((seed - 1) as usize) % 3];
        let mut v = Volume::format_features(
            MemoryDisk::new(blocks),
            UUID,
            HKEY,
            (1000, 0),
            1024,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        let (id, key) =
            create_enc_root_flags(&mut v, b"e", 3, 4, if lz4 { CRYPT_FLAG_LZ4 } else { 0 });
        let open = |dev: MemoryDisk| {
            let mut v = Volume::mount_with(dev, false, (2000, 0), &opts).unwrap();
            v.crypt_unlock(id, &key).unwrap();
            v.select_subvol(id).unwrap();
            v
        };
        let context = format!(
            "crypt seed {seed} blocks {blocks} lz4 {lz4} inline {} locality {} cache {} discards {:?}",
            opts.inline_data, opts.locality, opts.cache_limit, opts.discards
        );
        let mut model =
            ModelVolume::new(open(v.unmount().unwrap()), seed, 90 * BLOCK, lz4, context);
        model.encrypted = true;
        let batched = rng.below(2) == 0;
        if batched {
            model
                .volume
                .set_durability(Durability::Batched {
                    max_dirty_nodes: 64,
                })
                .unwrap();
        }
        for round in 0..4 {
            for _ in 0..50 {
                model.step();
            }
            let filled = round % 2 == 1 && model.fill_nearly_full();
            for _ in 0..60 {
                model.step();
            }
            model.run_online_check(5);
            model.check_whole();
            if filled {
                model.unfill();
            }
            if round == 2 {
                let dev = model.volume.unmount().unwrap();
                model.volume = open(dev);
                if batched {
                    model
                        .volume
                        .set_durability(Durability::Batched {
                            max_dirty_nodes: 64,
                        })
                        .unwrap();
                }
            }
            model.check_whole();
            let mut cloned = open(model.volume.store.dev.clone());
            let report = cloned.check();
            assert!(
                report.ok(),
                "{} clone check round {round}: {:#?}",
                model.context,
                report.problems
            );
        }
        model.empty();
        model.check_whole();
        counts.add(&model.counts);
    }
    shard.report();
    std::eprintln!("crypt: {counts:?}");
    if shard.ran == shard.seen {
        assert!(counts.ops > 0);
        assert!(counts.online_completed > 0);
        assert!(counts.no_space > 0);
    }
}

/// Replace, rebuild, and remove pool members while an online check runs.
#[test]
fn online_check_survives_or_aborts_cleanly_during_pool_member_changes() {
    let mut shard = Shard::new();
    let mut counts = RunCounts::default();
    let mut rounds_run = 0u64;
    for seed in 1..=seed_count(1) {
        for (profile, members) in [
            (PROFILE_RAIDZ1, 4),
            (PROFILE_RAIDZ2, 6),
            (PROFILE_MIRROR2, 3),
        ] {
            if !shard.mine() {
                continue;
            }
            let profile_seed = seed ^ (u64::from(profile) << 40) ^ ((members as u64) << 32);
            let mut rng = seed_rng(profile_seed);
            let opts = random_mount_options(&mut rng, true);
            let devs = closed(pool_with(disks(members), profile, WITH_LZ4 | WITH_INLINE));
            let v = Volume::mount_pool_with(devs, MOUNTED, &opts, &PoolOptions::default()).unwrap();
            let max_file_bytes = [150, 1200][rng.below(2) as usize] * BLOCK;
            let base_context = format!(
                "pool_change seed {seed} profile {profile} members {members} inline {} compress {} locality {} cache {} discards {:?}",
                opts.inline_data, opts.compress, opts.locality, opts.cache_limit, opts.discards
            );
            let mut model =
                ModelVolume::new(v, profile_seed, max_file_bytes, true, base_context.clone());
            if rng.below(2) == 0 {
                model
                    .volume
                    .set_durability(Durability::Batched {
                        max_dirty_nodes: 64,
                    })
                    .unwrap();
            }
            for _ in 0..80 {
                model.step();
            }
            let mut seat = 0u16;
            for round in 0..4u64 {
                rounds_run += 1;
                for _ in 0..30 {
                    model.step();
                }
                if rng.below(2) == 0 {
                    model.volume.sync().unwrap();
                }
                // Alternate so every profile exercises both removals and rebuilds.
                let removing = (round + seed).is_multiple_of(2);
                let budget = 1 + rng.below(8) as usize;
                let mut cur = model
                    .volume
                    .check_online_begin(&CheckOptions {
                        window_blocks: 1024,
                    })
                    .unwrap();
                model.context = format!("{base_context} round {round} removing {removing}");
                let mut done = false;
                let mut added = false;
                let end = loop {
                    if rng.below(3) == 0 {
                        model.step();
                    }
                    if !done && rng.below(2) == 0 {
                        if removing {
                            if !added {
                                model
                                    .volume
                                    .add_member(MemoryDisk::new(SIZE), member_uuid(seed, round))
                                    .unwrap();
                                added = true;
                            } else {
                                match model.volume.remove_member(seat, 60) {
                                    Ok(progress) => {
                                        done = progress.done;
                                        if done {
                                            model.counts.removals_finished += 1;
                                        }
                                    }
                                    Err(NxfsError::NoSpace) => {
                                        model.counts.removal_no_space_during_check += 1;
                                    }
                                    Err(e) => panic!("{}: remove_member {e:?}", model.context),
                                }
                            }
                        } else if !added {
                            model
                                .volume
                                .replace_member(
                                    seat,
                                    MemoryDisk::new(SIZE),
                                    member_uuid(seed, round),
                                )
                                .unwrap();
                            added = true;
                        } else {
                            done = model.volume.rebuild(60).unwrap().done;
                            if done {
                                model.counts.rebuilds_finished += 1;
                            }
                        }
                    }
                    match model.volume.check_online_step(&mut cur, budget) {
                        Ok(false) => {}
                        Ok(true) => break OnlineEnd::Completed,
                        Err(NxfsError::NoSpace) => break OnlineEnd::NoSpace,
                        // CheckAbort::StateChanged maps to NxfsError::Invalid.
                        Err(NxfsError::Invalid) => break OnlineEnd::StateChanged,
                        Err(e) => panic!("{}: unexpected online check error {e:?}", model.context),
                    }
                };
                let report = model.volume.check_online_end(cur);
                assert!(!model.volume.store.has_check_pin(), "{}", model.context);
                match end {
                    OnlineEnd::Completed => {
                        model.counts.online_completed += 1;
                        assert!(
                            report.ok(),
                            "seed {seed} profile {profile} round {round} ({}): {:#?}",
                            model.context,
                            report.problems
                        );
                    }
                    OnlineEnd::NoSpace => {
                        model.counts.online_stopped_no_space += 1;
                        assert!(
                            report.problems.is_empty(),
                            "{}: NoSpace stop reported {:#?}",
                            model.context,
                            report.problems
                        );
                    }
                    OnlineEnd::StateChanged => {
                        model.counts.online_stopped_state_changed += 1;
                        assert!(
                            report.problems.is_empty(),
                            "{}: StateChanged stop reported {:#?}",
                            model.context,
                            report.problems
                        );
                    }
                }
                while added && !done {
                    if removing {
                        match model.volume.remove_member(seat, 200) {
                            Ok(progress) => {
                                done = progress.done;
                                if done {
                                    model.counts.removals_finished += 1;
                                }
                            }
                            Err(NxfsError::NoSpace) => {
                                model.counts.removal_no_space_after_check += 1;
                                model.volume.keep_member(seat).unwrap();
                                done = true;
                            }
                            Err(e) => panic!("{}: finish remove_member {e:?}", model.context),
                        }
                    } else {
                        done = model.volume.rebuild(200).unwrap().done;
                        if done {
                            model.counts.rebuilds_finished += 1;
                        }
                    }
                }
                model.check_whole();
                let bad = bad_copies(&mut model.volume);
                assert!(bad.is_empty(), "{}: {bad:?}", model.context);
                seat = model.volume.members()
                    [rng.below(model.volume.members().len() as u64) as usize]
                    .seat;
            }
            model.empty();
            model.check_whole();
            counts.add(&model.counts);
        }
    }
    shard.report();
    std::eprintln!("pool_change: rounds {rounds_run}, {counts:?}");
    assert_eq!(
        counts.online_completed
            + counts.online_stopped_no_space
            + counts.online_stopped_state_changed,
        rounds_run
    );
    if shard.ran == shard.seen {
        assert!(counts.ops > 0);
        assert!(counts.clones > 0);
        assert!(counts.removals_finished > 0);
        assert!(counts.rebuilds_finished > 0);
    }
}

/// Flip one bit in each volume-tree node and valid bitmap block: on a static
/// read-only mount the online check must find the same metadata damage as the
/// full check, with no misses and no false positives.
#[test]
fn online_check_misses_no_metadata_damage_found_by_full_check() {
    let mut shard = Shard::new();
    let (mut tested, mut both, mut neither, mut mount_failed) = (0u64, 0u64, 0u64, 0u64);
    let mut missed = Vec::new();
    let mut only_online = Vec::new();
    for seed in 1..=seed_count(1) {
        if !shard.mine() {
            continue;
        }
        let mut rng = seed_rng(seed);
        let v = Volume::format_features(
            MemoryDisk::new(2048),
            UUID,
            HKEY,
            (1000, 0),
            1024,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        let mut model = ModelVolume::new(v, seed, 90 * BLOCK, true, format!("damage seed {seed}"));
        for _ in 0..150 {
            model.step();
        }
        model.volume.sync().unwrap();
        let own = model.volume.store.volume_nodes().unwrap();
        let mut blocks: Vec<u64> = own.nodes.iter().map(|n| n.block).collect();
        blocks.extend(
            model
                .volume
                .store
                .valid_bitmaps(0, u64::MAX)
                .unwrap()
                .into_iter()
                .map(|b| b.0),
        );
        let dev = model.volume.store.dev.clone();
        for block in blocks {
            let mut damaged = dev.clone();
            let mut buf = [0u8; BLOCK];
            damaged.read_block(block, &mut buf).unwrap();
            let at = rng.below(BLOCK as u64) as usize;
            buf[at] ^= 1 << rng.below(8);
            damaged.write_block(block, &buf).unwrap();
            let Ok(mut v) = Volume::mount_with(damaged, true, (3000, 0), &MountOptions::default())
            else {
                mount_failed += 1;
                continue;
            };
            tested += 1;
            let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
            loop {
                match v.check_online_step(&mut cur, 3) {
                    Ok(false) => {}
                    Ok(true) => break,
                    Err(e) => panic!("seed {seed} block {block}: unexpected online error {e:?}"),
                }
            }
            let online = v.check_online_end(cur);
            assert!(!v.store.has_check_pin(), "seed {seed} block {block}");
            let full = v.check();
            match (full.ok(), online.ok()) {
                (false, false) => both += 1,
                (false, true) => missed.push(format!(
                    "seed {seed} block {block}: {:?}",
                    full.problems.first()
                )),
                (true, false) => only_online.push(format!(
                    "seed {seed} block {block}: {:?}",
                    online.problems.first()
                )),
                (true, true) => neither += 1,
            }
        }
    }
    shard.report();
    std::eprintln!(
        "damage: tested {tested}, both {both}, neither {neither}, mount_failed {mount_failed}, missed {}, only_online {}",
        missed.len(),
        only_online.len()
    );
    assert!(missed.is_empty(), "{missed:#?}");
    assert!(only_online.is_empty(), "{only_online:#?}");
    if shard.ran > 0 {
        assert!(tested > 0 && both > 0);
    }
}
