// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! RAID-Z data chunks: fixed rows, whole-row allocation and freeing, typed groups,
//! reconstruction of one or two members, write failures, scrub and
//! rebuild.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use super::format::*;
use super::fs::*;
use super::pool::{MemberState, Pool, PoolShape};
use super::pool_test_help::*;
use super::pool_tests::{crash_members, holds_metadata, tap};
use super::store::{BackRef, EXT_META, ExtentItem};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const T0: (u64, u32) = (1000, 0);

fn rz(sizes: &[usize], profile: u8) -> Volume<Pool<MemoryDisk>> {
    pool_on(sizes.iter().map(|&s| MemoryDisk::new(s)).collect(), profile)
}

fn clean<D: BlockDevice>(v: &mut Volume<D>) {
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// Files of known content (several rows, a partial last row, an xattr).
fn workload<D: BlockDevice>(v: &mut Volume<D>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let mut files = Vec::new();
    for i in 0..5u8 {
        let name = alloc::format!("f{i}").into_bytes();
        let f = v.create(d, &name, 0o644).unwrap();
        let data: Vec<u8> = (0..(5_000 + 47_000 * usize::from(i)))
            .map(|x| (x as u8).wrapping_mul(7) ^ i)
            .collect();
        v.write_at(f, 0, &data).unwrap();
        files.push((name, data));
    }
    let f0 = v.lookup(d, b"f0").unwrap();
    v.set_xattr(f0, b"user.big", &[9u8; 13_000], 0).unwrap();
    files
}

fn verify<D: BlockDevice>(v: &mut Volume<D>, files: &[(Vec<u8>, Vec<u8>)]) {
    let root = v.root().unwrap();
    let d = v.lookup(root, b"d").unwrap();
    for (name, data) in files {
        let f = v.lookup(d, name).unwrap();
        let mut b = vec![0u8; data.len()];
        assert_eq!(v.read_at(f, 0, &mut b).unwrap(), data.len());
        assert!(b == *data, "content of {name:?}");
    }
    let f0 = v.lookup(d, b"f0").unwrap();
    assert_eq!(v.get_xattr(f0, b"user.big").unwrap(), vec![9u8; 13_000]);
}

/// Data extents of the volume that lie in raidz chunks.
fn raidz_extents(v: &mut Volume<Pool<MemoryDisk>>) -> Vec<(u64, u64)> {
    let maps = v.extent_maps();
    maps.data_extents
        .iter()
        .map(|(&s, &(l, _))| (s, l))
        .filter(|&(s, _)| v.store.dev.rz_pos(s).is_some())
        .collect()
}

#[test]
fn raidz_pools_are_typed_and_round_trip() {
    for (sizes, profile) in [
        (&[8192usize, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192][..], PROFILE_RAIDZ2),
        (&[7000, 8192, 10000, 12000, 14000][..], PROFILE_RAIDZ2),
    ] {
        let mut v = rz(sizes, profile);
        let files = workload(&mut v);
        clean(&mut v);
        // Typed groups: mirrored metadata chunks, raidz data chunks.
        let chunks: Vec<ChunkItem> = v.store.dev.chunks.values().cloned().collect();
        assert!(chunks.iter().any(|c| c.flags & CHUNK_METADATA != 0));
        assert!(chunks.iter().any(|c| c.raidz().is_some()));
        assert!(
            chunks
                .iter()
                .filter(|c| c.raidz().is_none())
                .all(|c| c.profile != profile)
        );
        // Every data extent sits in a raidz chunk on whole rows; no node
        // does.
        let exts = raidz_extents(&mut v);
        assert!(!exts.is_empty());
        for &(s, l) in &exts {
            let (cs, cl, d) = v.store.dev.rz_geometry(s).unwrap();
            assert!(
                (s - cs) % d == 0 && (l % d == 0 || s + l == cs + cl),
                "extent ({s},{l})"
            );
        }
        verify(&mut v, &files);
        let members = closed(v);
        let mut v = Volume::mount_pool(members.into_iter().rev().collect(), false, T0).unwrap();
        verify(&mut v, &files);
        sound(&mut v, "mounted again");
    }
}

#[test]
fn raidz_reconstructs_any_missing_member_and_raidz2_any_two() {
    // Reconstruction uses only the row geometry, including over
    // unequal members (stripe widths differ between chunks).
    for (sizes, profile) in [
        (&[8192usize, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[7000, 8192, 10000, 12000, 14000][..], PROFILE_RAIDZ2),
    ] {
        let mut v = rz(sizes, profile);
        let files = workload(&mut v);
        let members = closed(v);
        let n = members.len();
        let p = profile_parity(profile).unwrap();
        let sets: Vec<Vec<usize>> = if p == 1 {
            (0..n).map(|a| vec![a]).collect()
        } else {
            (0..n)
                .flat_map(|a| (a + 1..n).map(move |b| vec![a, b]))
                .collect()
        };
        for gone in sets {
            let there = members.iter().enumerate();
            let m: Vec<MemoryDisk> = there
                .filter(|(i, _)| !gone.contains(i))
                .map(|(_, d)| d.clone())
                .collect();
            let mut d = Volume::mount_pool(m, false, T0)
                .unwrap_or_else(|e| panic!("{profile} without {gone:?}: {e:?}"));
            verify(&mut d, &files);
            clean(&mut d);
        }
    }
}

fn flip(d: &mut MemoryDisk, p: u64) {
    let mut b = [0u8; BLOCK_SIZE];
    d.read_block(p, &mut b).unwrap();
    b[123] ^= 0x3c;
    d.write_block(p, &b).unwrap();
}

#[test]
fn raidz_damaged_columns_and_parity_are_detected_rebuilt_and_healed() {
    for profile in [PROFILE_RAIDZ1, PROFILE_RAIDZ2] {
        let mut v = rz(&[8192, 8192, 8192, 8192], profile);
        let files = workload(&mut v);
        let (s, _) = raidz_extents(&mut v)[1];
        // Member and physical block of the data column of `s`, and P of the row before
        // it (one failure per row, within raidz1's tolerance).
        let z = v.store.dev.rz_pos(s).unwrap();
        let (data_member, pd) = places(&v, s)[0];
        let (pm, pphys) = parity_place(&v, s - (z.w - z.p) as u64, 0);
        let mut members = closed(v);
        flip(&mut members[data_member], pd);
        flip(&mut members[pm], pphys);
        let mut v = Volume::mount_pool(members, false, T0).unwrap();
        verify(&mut v, &files);
        clean(&mut v);
        assert!(
            v.store.corrected_reads() >= 1,
            "the damaged column was rebuilt"
        );
        let r = v.scrub().unwrap();
        assert!(
            r.bad >= 2 && r.healed >= 2 && r.unrecoverable == 0,
            "profile {profile}: {r:?}"
        );
        sound(&mut v, "healed");
        verify(&mut v, &files);
    }
}

#[test]
fn raidz_frees_space_in_whole_rows_only() {
    let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    v.sync().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"rows", 0o644).unwrap();
    v.write_at(f, 0, &vec![4u8; 10 * BLOCK_SIZE]).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let (s, l) = raidz_extents(&mut v)[0];
    let d = v.store.dev.rz_geometry(s).unwrap().2;
    assert_eq!(l % d, 0, "allocations span whole rows (padding included)");
    let full = v.statfs().1;
    // Truncating inside a row frees nothing of that row; the rows past it
    // are freed.
    v.truncate(f, BLOCK_SIZE as u64).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let kept: u64 = raidz_extents(&mut v).iter().map(|e| e.1).sum();
    assert_eq!(kept, d, "one row");
    assert!(v.statfs().1 < full);
    let mut b = vec![0u8; BLOCK_SIZE];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 4));
    v.unlink(root, b"rows").unwrap();
    v.sync().unwrap();
    clean(&mut v);
    assert!(
        v.statfs().1 <= base + 2,
        "the whole extent is returned (metadata aside)"
    );
}

/// A member that fails writes after `after` successful writes.
#[derive(Clone)]
struct FailWrites {
    inner: MemoryDisk,
    left: Rc<Cell<i64>>,
    error: i32,
}

impl BlockDevice for FailWrites {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        let n = self.left.get();
        if n == 0 {
            return Err(self.error);
        }
        self.left.set(n - 1);
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

#[test]
fn raidz_write_failure_at_any_point_of_a_commit_leaves_a_consistent_pool() {
    // Writes fail partway through a data commit. With one member the
    // pool goes on without it (POOLS 6); with two the commit fails
    // before its slot is written. Remounted with all members the pool is
    // fsck-clean, shows the old or the new state, and scrub finds every
    // referenced row's parity consistent (no stale parity, no write hole).
    let mut v = rz(&[8192, 8192, 8192], PROFILE_RAIDZ1);
    let files = workload(&mut v);
    let base: Vec<MemoryDisk> = closed(v);
    let (mut failures, mut survived) = (0, 0);
    for (victim, two) in (0..3).flat_map(|v| [(v, false), (v, true)]) {
        for after in [0i64, 1, 3, 8, 20, 50] {
            let left = Rc::new(Cell::new(-1i64));
            let devs: Vec<FailWrites> = base
                .iter()
                .enumerate()
                .map(|(i, d)| FailWrites {
                    inner: d.clone(),
                    error: -5,
                    left: if i == victim || two && i == (victim + 1) % 3 {
                        left.clone()
                    } else {
                        Rc::new(Cell::new(-1))
                    },
                })
                .collect();
            let mut v = Volume::mount_pool(devs, false, T0).unwrap();
            left.set(after);
            let root = v.root().unwrap();
            let r = v
                .create(root, b"late", 0o644)
                .and_then(|f| v.write_at(f, 0, &vec![0x66u8; 60_000]).map(|_| ()));
            assert!(two || r.is_ok(), "victim {victim} after {after}: {r:?}");
            failures += usize::from(r.is_err());
            survived += usize::from(!two && !all_online(&v));
            // Members back, healthy.
            let back = v.into_devices().into_iter().map(|d| d.inner).collect();
            let mut m = Volume::mount_pool(back, false, T0).unwrap();
            verify(&mut m, &files);
            clean(&mut m);
            if r.is_ok() {
                let root = m.root().unwrap();
                let f = m.lookup(root, b"late").unwrap();
                let mut got = vec![0u8; 60_000];
                assert_eq!(m.read_at(f, 0, &mut got).unwrap(), got.len());
                assert!(got.iter().all(|&b| b == 0x66), "victim {victim} {after}");
            }
            let s = m.scrub().unwrap();
            assert_eq!(s.unrecoverable, 0, "victim {victim} after {after}: {s:?}");
            rebuild(&mut m);
            sound(&mut m, "rebuilt");
        }
    }
    assert!(failures > 0 && survived > 0, "{failures} {survived}");
}

#[test]
fn a_raidz_member_that_is_behind_gets_rows_and_mirrors() {
    let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
    let files = workload(&mut v);
    // Without one that has no metadata: the old data chunks take nothing, those for
    // metadata have all their members, and a new data chunk goes to the other three.
    let away = (0..4).find(|&m| !holds_metadata(&v, m)).unwrap();
    let mut members = closed(v);
    let absent = members.remove(away);
    let mut d = Volume::mount_pool(members, false, T0).unwrap();
    let root = d.root().unwrap();
    assert!(!d.store.is_read_only(), "metadata chunks are fully present");
    d.mkdir(root, b"while-degraded", 0o755).unwrap();
    let before = raidz_extents(&mut d);
    let f = d.create(root, b"new", 0o644).unwrap();
    d.write_at(f, 0, &[1u8; 9000]).unwrap();
    for (s, _) in raidz_extents(&mut d) {
        let z = d.store.dev.rz_pos(s).unwrap();
        assert!(before.iter().any(|e| e.0 == s) || !d.store.dev.rz_on_member(&z, away));
    }
    let mut members = closed(d);
    members.push(absent);
    let mut v = Volume::mount_pool(members, false, T0).unwrap();
    assert_eq!(states(&v)[away], MemberState::Rebuilding);
    rebuild(&mut v);
    assert!(all_online(&v));
    verify(&mut v, &files);
    sound(&mut v, "rebuilt");
    // Any other one away: the rebuilt columns and parity carry it.
    let members = closed(v);
    for other in (0..4).filter(|m| *m != away) {
        let mut v = Volume::mount_pool(without(&members, other), true, T0).unwrap();
        verify(&mut v, &files);
        clean(&mut v);
    }
}

#[test]
fn crash_sweep_raidz_commit() {
    // A data write on a raidz1 pool crashed at every event (prefix and
    // flushed-only): each image mounts, shows the old or new file, is
    // fsck-clean, and scrub finds no unrecoverable row.
    let mut v = rz(&[8192, 8192, 8192], PROFILE_RAIDZ1);
    let files = workload(&mut v);
    let base = closed(v);
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut v = Volume::mount_pool(tap(&base, &log), false, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"new", 0o644).unwrap();
    let data: Vec<u8> = (0..70_000usize).map(|x| (x % 253) as u8).collect();
    v.write_at(f, 0, &data).unwrap();
    drop(v);
    let log = log.borrow().clone();
    let (mut old, mut new) = (0, 0);
    for k in 0..=log.len() {
        for flushed_only in [false, true] {
            let m = crash_members(&base, &log, k, flushed_only);
            let mut r = Volume::mount_pool(m, false, T0)
                .unwrap_or_else(|e| panic!("event {k}/{}: {e:?}", log.len()));
            rebuild(&mut r);
            verify(&mut r, &files);
            let root = r.root().unwrap();
            match r.lookup(root, b"new") {
                Ok(nf) if r.getattr(nf).unwrap().size == data.len() as u64 => {
                    let mut b = vec![0u8; data.len()];
                    r.read_at(nf, 0, &mut b).unwrap();
                    assert!(b == data, "event {k}");
                    new += 1;
                }
                _ => old += 1,
            }
            sound(&mut r, &alloc::format!("event {k}"));
        }
    }
    std::println!(
        "raidz commit crash sweep: {} events, old {old}, new {new}",
        log.len()
    );
    assert!(old > 0 && new > 0);
}

#[test]
fn crash_sweep_raidz_rebuild_goes_on() {
    // A raidz1 member misses metadata commits (degraded), returns behind,
    // and is rebuilt in small steps; a crash at every event of the
    // rebuild (of some hundred: every seventh, others for each kind of
    // crash) remounts, goes on to the end, and every file reads back without any other.
    let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
    let files = workload(&mut v);
    let mut members = closed(v);
    let absent = members.pop().unwrap();
    let mut d = writable(members);
    let root = d.root().unwrap();
    d.mkdir(root, b"degraded", 0o755).unwrap();
    let mut base = closed(d);
    base.push(absent);
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut v = Volume::mount_pool(tap(&base, &log), false, T0).unwrap();
    assert_eq!(states(&v)[3], MemberState::Rebuilding);
    loop {
        if v.rebuild(24).unwrap().done {
            break;
        }
    }
    drop(v);
    let log = log.borrow().clone();
    let mut images = 0;
    for flushed_only in [false, true] {
        for k in (3 * usize::from(flushed_only)..=log.len()).step_by(7) {
            let m = crash_members(&base, &log, k, flushed_only);
            let mut r = Volume::mount_pool(m, false, T0)
                .unwrap_or_else(|e| panic!("event {k}/{}: {e:?}", log.len()));
            rebuild(&mut r);
            assert!(all_online(&r), "event {k}");
            verify(&mut r, &files);
            sound(&mut r, &alloc::format!("event {k}"));
            let mut r = Volume::mount_pool(without(&closed(r), k % 3), true, T0).unwrap();
            verify(&mut r, &files);
            images += 1;
        }
    }
    std::println!(
        "raidz rebuild crash sweep: {} events, {images} images",
        log.len()
    );
}

/// RAID-Z pool fuzzing: mutate one block of a member (a data column, a
/// parity block, a node copy, a slot or a label), sometimes on two
/// members, then mount, check, read, scrub, write. Any outcome but a panic
/// or a hang is acceptable.
#[test]
fn fuzz_mutated_raidz_members_never_panic() {
    let mut v = rz(&[8192; 4], PROFILE_RAIDZ2);
    workload(&mut v);
    let size = 8192u64;
    let base: Vec<MemoryDisk> = closed(v);
    let iters: u32 = std::env::var("NXFS_POOL_FUZZ_ITERS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(1000);
    let seed: u64 = std::env::var("NXFS_FUZZ_SEED")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0x7a11);
    let mut rng = super::tests::Rng(seed | 1);
    let (mut mounted, mut refused) = (0u32, 0u32);
    for iter in 0..iters {
        let mut imgs = base.clone();
        let hits = 1 + rng.below(2) as usize;
        for _ in 0..hits {
            let m = rng.below(4) as usize;
            let p = match rng.below(10) {
                0 => label_blocks(size)[rng.below(3) as usize],
                1 => slot_blocks(size, rng.below(RING_SLOTS))[rng.below(2) as usize],
                _ => FIRST_DATA_BLOCK + rng.below(size - TAIL_BLOCKS - FIRST_DATA_BLOCK),
            };
            let mut b = [0u8; BLOCK_SIZE];
            imgs[m].read_block(p, &mut b).unwrap();
            for _ in 0..1 + rng.below(4) {
                let pos = rng.below(BLOCK_SIZE as u64) as usize;
                b[pos] ^= 1 << rng.below(8);
            }
            if rng.below(2) == 0 {
                // Keep a node's or slot's CRC valid to reach deeper checks.
                if b[0..4] == super::node::NODE_MAGIC {
                    let c = crate::storage::crc32c(&b[8..]);
                    b[4..8].copy_from_slice(&c.to_le_bytes());
                } else {
                    let c = crate::storage::crc32c(&b[..BLOCK_SIZE - 4]);
                    b[BLOCK_SIZE - 4..].copy_from_slice(&c.to_le_bytes());
                }
            }
            imgs[m].write_block(p, &b).unwrap();
        }
        let rw = iter % 2 == 0;
        let Ok(mut v) = Volume::mount_pool(imgs, !rw, T0) else {
            refused += 1;
            continue;
        };
        mounted += 1;
        let _ = v.check();
        super::crash_tests::exercise(&mut v);
        let _ = v.scrub();
        if rw
            && !v.store.is_read_only()
            && let Ok(root) = v.root()
        {
            if let Ok(f) = v.create(root, b"fz", 0o644) {
                let _ = v.write_at(f, 0, &[5u8; 20_000]);
            }
            let _ = v.rebuild(u64::MAX);
            let _ = v.check();
        }
    }
    std::println!(
        "raidz pool fuzz: {iters} mutated pools (seed {seed:#x}), mounted {mounted}, refused {refused}"
    );
    assert!(mounted > 0);
}

/// The auditor's sequence. A 3-block row (raidz1 over 4
/// members: 3 data columns), its middle block overwritten, then the first
/// block: the extent's refcount must follow the mapping items, and the
/// third block must stay readable.
#[test]
fn raidz_middle_overwrite_keeps_refcounts_and_data() {
    for punch in [false, true] {
        let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
        let root = v.root().unwrap();
        let f = v.create(root, b"rzfile", 0o644).unwrap();
        let mut want = vec![0xAAu8; 4096];
        want.extend_from_slice(&[0xBB; 4096]);
        want.extend_from_slice(&[0xCC; 4096]);
        v.write_at(f, 0, &want).unwrap();
        clean(&mut v);
        if punch {
            v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 4096, 4096)
                .unwrap();
            want[4096..8192].fill(0);
        } else {
            v.write_at(f, 4096, &[0xDD; 4096]).unwrap();
            want[4096..8192].fill(0xDD);
        }
        clean(&mut v);
        v.write_at(f, 0, &[0xEE; 4096]).unwrap();
        want[..4096].fill(0xEE);
        clean(&mut v);
        let mut got = vec![0u8; want.len()];
        v.read_at(f, 0, &mut got).unwrap();
        assert!(got == want, "punch {punch}");
        v.write_at(f, 8192, &[0x11; 4096]).unwrap();
        want[8192..].fill(0x11);
        clean(&mut v);
        let mut v = Volume::mount_pool(closed(v), false, T0).unwrap();
        clean(&mut v);
        let r = v.root().unwrap();
        let f = v.lookup(r, b"rzfile").unwrap();
        v.read_at(f, 0, &mut got).unwrap();
        assert!(got == want, "punch {punch}, after remount");
    }
}

/// Random overwrites, hole punches, zero ranges and
/// truncates of multi-row raidz1/raidz2 files (single- and multi-row
/// extents, every column), in per-call and batched mode. After every
/// operation fsck is clean and the file reads back as the model; again
/// after remount.
#[test]
fn raidz_partial_overwrite_punch_and_zero_keep_the_pool_consistent() {
    const BS: u64 = 4096;
    for (sizes, profile) in [
        (&[8192usize, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192, 8192][..], PROFILE_RAIDZ2),
    ] {
        for batched in [false, true] {
            let mut rng = super::tests::Rng(0xC2_0002 ^ sizes.len() as u64 ^ (batched as u64) << 8);
            let mut v = rz(sizes, profile);
            if batched {
                // Out of reach: only the explicit syncs below commit, so
                // up to 6 operations share one transaction (with
                // a small threshold the batches were one operation long).
                v.set_durability(Durability::Batched {
                    max_dirty_nodes: 1 << 20,
                })
                .unwrap();
            }
            let root = v.root().unwrap();
            let f = v.create(root, b"f", 0o644).unwrap();
            let mut model: Vec<u8> = (0..20 * BS as usize).map(|i| (i % 251) as u8).collect();
            v.write_at(f, 0, &model).unwrap();
            v.sync().unwrap();
            let mut window_gen = v.store.generation();
            for step in 0..120 {
                let blocks = (model.len() as u64).div_ceil(BS).max(1);
                let b0 = rng.below(blocks);
                let n = 1 + rng.below(6.min(blocks - b0 + 1));
                let (off, len) = (b0 * BS, n * BS);
                let end = (off + len) as usize;
                match rng.below(5) {
                    0 | 1 => {
                        let fill = (step as u8).wrapping_mul(37) | 1;
                        let data = vec![fill; len as usize];
                        v.write_at(f, off, &data).unwrap();
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[off as usize..end].fill(fill);
                    }
                    2 => {
                        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, off, len)
                            .unwrap();
                        let e = end.min(model.len());
                        if (off as usize) < e {
                            model[off as usize..e].fill(0);
                        }
                    }
                    3 => {
                        v.fallocate(f, FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE, off, len)
                            .unwrap();
                        let e = end.min(model.len());
                        if (off as usize) < e {
                            model[off as usize..e].fill(0);
                        }
                    }
                    _ => {
                        let sz = rng.below(24 * BS);
                        v.truncate(f, sz).unwrap();
                        model.resize(sz as usize, 0);
                    }
                }
                if batched {
                    assert_eq!(
                        v.store.generation(),
                        window_gen,
                        "no commit inside a batch window"
                    );
                }
                if batched && step % 6 == 5 {
                    v.sync().unwrap();
                    assert!(v.store.generation() <= window_gen + 1);
                    window_gen = v.store.generation();
                }
                if !batched || step % 6 == 5 {
                    let r = v.check();
                    assert!(r.ok(), "{profile} {sizes:?} step {step}: {:#?}", r.problems);
                }
                let mut got = vec![0u8; model.len()];
                v.read_at(f, 0, &mut got).unwrap();
                assert!(
                    got == model,
                    "{profile} {sizes:?} batched {batched} step {step}"
                );
            }
            v.sync().unwrap();
            clean(&mut v);
            let mut v = Volume::mount_pool(closed(v), false, T0).unwrap();
            clean(&mut v);
            let r = v.root().unwrap();
            let f = v.lookup(r, b"f").unwrap();
            let mut got = vec![0u8; model.len()];
            v.read_at(f, 0, &mut got).unwrap();
            assert!(got == model, "{profile} {sizes:?} after remount");
            v.truncate(f, 0).unwrap();
            clean(&mut v);
        }
    }
}

/// A raidz write that fails after writing some columns of
/// a row is rolled back (batched: to the call's savepoint; per call: the
/// transaction aborts). The row's buffered parity must go with it: a later
/// one-block write and commit leave the row's padding columns zero and its
/// parity that of the new block alone.
#[test]
fn raidz_rolled_back_write_leaves_no_buffered_parity() {
    for batched in [true, false] {
        let left = Rc::new(Cell::new(-1i64));
        let devs: Vec<FailWrites> = (0..4)
            .map(|_| FailWrites {
                inner: MemoryDisk::new(8192),
                left: left.clone(),
                // (Another error would cost the pool a member.)
                error: crate::storage::ENOSPC,
            })
            .collect();
        let mut v = pool_on(devs, PROFILE_RAIDZ1);
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1 << 20,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.sync().unwrap();
        // The third data column write of a three-block write fails.
        left.set(2);
        let mut data = vec![0xAAu8; 4096];
        data.extend_from_slice(&[0xBB; 4096]);
        data.extend_from_slice(&[0xCC; 4096]);
        assert!(v.write_at(f, 0, &data).is_err(), "batched {batched}");
        left.set(-1);
        v.write_at(f, 0, &[0x11; 4096]).unwrap();
        v.sync().unwrap();
        clean(&mut v);
        let disk = v
            .extent_maps()
            .data_extents
            .keys()
            .copied()
            .find(|&s| v.store.dev.rz_pos(s).is_some())
            .unwrap();
        let z = v.store.dev.rz_pos(disk).unwrap();
        sound(&mut v, &alloc::format!("batched {batched}"));
        let mut b = [0u8; BLOCK_SIZE];
        for blk in v.store.dev.rz_row_blocks(&z) {
            v.store.dev.read_block(blk, &mut b).unwrap();
            let want = if blk == disk { 0x11 } else { 0 };
            assert!(
                b.iter().all(|&x| x == want),
                "batched {batched}: block {blk} of the row holds {:#x}, want {want:#x}",
                b[0]
            );
        }
    }
}

/// The free-space rebuild charges per-kind use zone by zone.
/// An extent at the last block of a metadata chunk and a data extent at the
/// first row of the next (data) chunk coalesce into one range; the rebuild
/// must still charge each to its own kind, so a later truncate of the data
/// file does not underflow the data counter.
#[test]
fn free_space_rebuild_charges_kinds_across_a_chunk_boundary() {
    let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    let f = v.create(root, b"data", 0o644).unwrap();
    v.write_at(f, 0, &[5u8; 3 * 4096]).unwrap();
    let (ds, _) = raidz_extents(&mut v)[0];
    let z = v.store.dev.rz_pos(ds).unwrap();
    assert_eq!(z.row, 0, "the file starts the data chunk");
    let last_meta = ds - 1;
    assert_ne!(
        v.store.zones().kind_of(last_meta),
        v.store.zones().kind_of(ds),
        "block {last_meta} is in the metadata chunk"
    );
    let meta = ExtentItem {
        refcount: 1,
        crc: 0,
        flags: EXT_META,
        generation: 0,
        backref: BackRef::Meta {
            owner: super::format::EXTENT_TREE,
            level: 0,
        },
    };
    v.store.begin().unwrap();
    v.store
        .rebuild_free_space(&[(last_meta, 1)], false)
        .unwrap();
    v.store.add_extent_item(&(last_meta, 1, meta)).unwrap();
    v.store.commit((2000, 0)).unwrap();
    v.truncate(f, 0)
        .unwrap_or_else(|e| panic!("truncate after the rebuild: {e:?}"));
}

/// Scrubbing a healthy raidz1 pool with one member
/// absent cannot check parity; those rows are not bad and nothing is
/// "healed".
#[test]
fn degraded_raidz_scrub_reports_no_bad_rows_on_a_healthy_pool() {
    let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
    let files = workload(&mut v);
    let mut v = mount_degraded(without(&closed(v), 3));
    verify(&mut v, &files);
    let s = v.scrub().unwrap();
    assert_eq!((s.bad, s.healed, s.unrecoverable), (0, 0, 0), "{s:?}");
}

/// Batched, RAID-Z1 and RAID-Z2: a sequence that once went wrong.
/// Punch a whole row (the extent splits), punch the middle block of the
/// right piece (a partial row: one more reference), punch the left row,
/// sync, then overwrite; every live block reads back and fsck is clean
/// (it was a leak, then a use-after-free).
#[test]
fn raidz_batched_split_and_partial_punch_keep_refcounts() {
    for (sizes, profile) in [
        (&[8192usize, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192, 8192][..], PROFILE_RAIDZ2),
    ] {
        const BS: u64 = 4096;
        let mut v = rz(sizes, profile);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let mut model: Vec<u8> = (0..12 * BS as usize)
            .map(|i| (i / 4096) as u8 + 1)
            .collect();
        v.write_at(f, 0, &model).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 1000,
        })
        .unwrap();
        let ph = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
        for (off, len) in [(3 * BS, 3 * BS), (7 * BS, BS), (0, 3 * BS)] {
            v.fallocate(f, ph, off, len).unwrap();
            model[off as usize..(off + len) as usize].fill(0);
        }
        v.sync().unwrap();
        let r = v.check();
        assert!(r.ok(), "{profile}: {:#?}", r.problems);
        v.write_at(f, 6 * BS, &[0xEE; 4096]).unwrap();
        model[6 * 4096..7 * 4096].fill(0xEE);
        v.sync().unwrap();
        let r = v.check();
        assert!(r.ok(), "{profile} after overwrite: {:#?}", r.problems);
        let mut got = vec![0u8; model.len()];
        v.read_at(f, 0, &mut got).unwrap();
        assert!(got == model, "{profile}");
    }
}

/// When a commit failed after taking its transaction (a node write or flush error, or NoSpace at the commit
/// check), `Store::commit` returned without `txn_discard`, so the failed
/// transaction's buffered RAID-Z rows stayed in the pool and the next commit
/// wrote their parity (an older guard was incomplete). The rows of a
/// failed commit are dropped as `abort` drops them, and the pool stays
/// consistent.
#[test]
fn raidz_failed_commit_leaves_no_buffered_rows() {
    for batched in [false, true] {
        for fail_at in 0..4i64 {
            let left = Rc::new(Cell::new(-1i64));
            let devs: Vec<FailWrites> = (0..4)
                .map(|_| FailWrites {
                    inner: MemoryDisk::new(8192),
                    left: left.clone(),
                    error: -5,
                })
                .collect();
            let mut v = pool_on(devs, PROFILE_RAIDZ1);
            if batched {
                v.set_durability(Durability::Batched {
                    max_dirty_nodes: 1 << 20,
                })
                .unwrap();
            }
            let root = v.root().unwrap();
            let f = v.create(root, b"f", 0o644).unwrap();
            v.sync().unwrap();
            // One block: a partial row, buffered until the commit's flush.
            // The commit's node writes fail.
            left.set(fail_at);
            let wrote = v.write_at(f, 0, &[0xAA; 4096]);
            // A completed call is lost only if the write returned success.
            let lost = batched && wrote.is_ok();
            let r = wrote.and_then(|_| v.sync());
            assert!(
                r.is_err(),
                "batched {batched} fail_at {fail_at}: commit failed"
            );
            left.set(-1);
            assert_eq!(
                v.store.dev.pending_rows(),
                0,
                "batched {batched} fail_at {fail_at}: rows of the failed commit stay buffered"
            );
            if v.store.needs_remount() {
                continue; // nothing more is written in this session
            }
            if batched {
                // The failed batch is gone; start a new one.
                let _ = v.sync();
            }
            // After a lost call `sync` keeps reporting it, and nothing new is
            // accepted that could be lost too.
            match v.create(root, b"g", 0o644) {
                Ok(g) => {
                    assert!(!lost);
                    v.write_at(g, 0, &[0x11; 4096]).unwrap();
                    v.sync().unwrap();
                }
                Err(e) => {
                    assert!(lost && e == NxfsError::Io, "{e:?}");
                    assert!(v.sync().is_err());
                }
            }
            assert!(!v.batch_pending());
            let members = v.into_devices().into_iter().map(|d| d.inner).collect();
            let mut m = Volume::mount_pool(members, false, T0).unwrap();
            let r = m.check();
            assert!(r.ok(), "{:#?}", r.problems);
            assert_eq!(m.scrub().unwrap().unrecoverable, 0);
        }
    }
}

/// Issue #4 (finding 3): a RAID-Z row freed in two halves, in separate
/// commits, must still come back whole. Each punch alone frees nothing of
/// the row (whole rows only); once both halves are gone the row's blocks
/// must be released, not leaked, and fsck must agree.
#[test]
fn raidz_row_punched_in_two_halves_is_not_leaked() {
    for (sizes, profile) in [
        (&[8192usize, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192, 8192][..], PROFILE_RAIDZ2),
    ] {
        let mut v = rz(sizes, profile);
        let root = v.root().unwrap();
        v.sync().unwrap();
        let base = v.statfs().1;
        let f = v.create(root, b"rows", 0o644).unwrap();
        let (s, _) = {
            v.write_at(f, 0, &vec![6u8; 8 * BLOCK_SIZE]).unwrap();
            v.sync().unwrap();
            raidz_extents(&mut v)[0]
        };
        let d = v.store.dev.rz_geometry(s).unwrap().2;
        assert!(d >= 2, "a row of at least two data columns");
        let bs = BLOCK_SIZE as u64;
        // Row 0: first half, commit; second half, commit.
        let half = d / 2;
        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, half * bs)
            .unwrap();
        v.sync().unwrap();
        clean(&mut v);
        v.fallocate(
            f,
            FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
            half * bs,
            (d - half) * bs,
        )
        .unwrap();
        v.sync().unwrap();
        clean(&mut v);
        // The rest of the file still reads back.
        let mut b = vec![0u8; BLOCK_SIZE];
        v.read_at(f, d * bs, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 6));
        v.read_at(f, 0, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 0));
        v.unlink(root, b"rows").unwrap();
        v.sync().unwrap();
        clean(&mut v);
        assert!(
            v.statfs().1 <= base + 2,
            "profile {profile}: every row comes back ({} over base)",
            v.statfs().1 - base
        );
        let mut v = Volume::mount_pool(closed(v), true, T0).unwrap();
        clean(&mut v);
    }
}

#[test]
fn replace_a_raidz_member_rebuilds_its_columns_and_parity() {
    for (sizes, profile, gone) in [
        (&[8192usize, 8192, 8192, 8192][..], PROFILE_RAIDZ1, 2usize),
        (&[7000, 8192, 10000, 12000, 14000][..], PROFILE_RAIDZ2, 1),
    ] {
        let mut v = rz(sizes, profile);
        let files = workload(&mut v);
        let mut v = writable(without(&closed(v), gone));
        v.replace_member(gone as u16, MemoryDisk::new(sizes[gone] + 200), [0x77; 16])
            .unwrap();
        rebuild(&mut v);
        assert!(all_online(&v));
        verify(&mut v, &files);
        sound(&mut v, "replaced");
        // The rebuilt member serves reconstruction: drop another member.
        let m = closed(v);
        for other in (0..sizes.len()).filter(|m| *m != gone) {
            let mut d = Volume::mount_pool(without(&m, other), false, T0).unwrap();
            verify(&mut d, &files);
        }
    }
}

#[test]
fn lz4_works_on_mirror_and_raidz_pools() {
    for (sizes, profile) in [
        (&[8192usize, 8192][..], PROFILE_MIRROR2),
        (&[8192, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
    ] {
        let devs = sizes.iter().map(|&s| MemoryDisk::new(s)).collect();
        let mut v = pool_with(devs, profile, WITH_LZ4);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        let f = v.create(d, b"z", 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        v.sync().unwrap();
        let data: Vec<u8> = (0..300_000usize).map(|x| (x / 997) as u8).collect();
        let used0 = v.statfs().1;
        v.write_at(f, 0, &data).unwrap();
        v.sync().unwrap();
        // 74 blocks of data; compressed, a small fraction (plus metadata).
        let used = v.statfs().1 - used0;
        assert!(used < 37, "{profile}: the write used {used} blocks");
        let check = |v: &mut Volume<Pool<MemoryDisk>>| {
            let root = v.root().unwrap();
            let d = v.lookup(root, b"d").unwrap();
            let f = v.lookup(d, b"z").unwrap();
            let mut b = vec![0u8; data.len()];
            assert_eq!(v.read_at(f, 0, &mut b).unwrap(), data.len());
            assert!(b == data);
        };
        check(&mut v);
        sound(&mut v, "compressed");
        // Remount, and read with a member missing.
        let members = closed(v);
        let mut v = Volume::mount_pool(members, false, T0).unwrap();
        check(&mut v);
        let mut v = Volume::mount_pool(without(&closed(v), 0), false, T0).unwrap();
        check(&mut v);
    }
    // An option that there is not.
    let devs = [8192usize, 8192]
        .iter()
        .map(|&s| MemoryDisk::new(s))
        .collect();
    let shape = PoolShape::of(PROFILE_MIRROR2, GROUP).unwrap();
    let r = Volume::format_pool(devs, &shape, UUID, HKEY, T0, 1 << 40);
    assert!(matches!(r, Err(NxfsError::Invalid)));
}

#[test]
fn raidz_scrub_counts_and_heals_io_error_on_unchecksummed_column() {
    #[derive(Clone)]
    struct ReadFaultDisk {
        inner: MemoryDisk,
        bad_block: Rc<Cell<Option<u64>>>,
    }

    impl BlockDevice for ReadFaultDisk {
        fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
            if self.bad_block.get() == Some(b) {
                return Err(-5);
            }
            self.inner.read_block(b, buf)
        }
        fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
            self.inner.write_block(b, buf)?;
            if self.bad_block.get() == Some(b) {
                self.bad_block.set(None);
            }
            Ok(())
        }
        fn total_blocks(&self) -> u64 {
            self.inner.total_blocks()
        }
        fn flush(&mut self) -> core::result::Result<(), i32> {
            self.inner.flush()
        }
    }

    // 3-member RAID-Z1 (d = 2 data columns per row): a 1-block file occupies
    // column 0 (checksummed) and leaves column 1 as unchecksummed padding.
    let mut v = rz(&[8192, 8192, 8192], PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    let f = v.create(root, b"one", 0o644).unwrap();
    v.write_at(f, 0, &[0x42u8; BLOCK_SIZE]).unwrap();
    v.sync().unwrap();
    let (s, l) = raidz_extents(&mut v)[0];
    assert_eq!(l, 2, "one full 2-column RAID-Z1 row");
    let pad_b = s + 1;
    let (pad_m, pad_p) = places(&v, pad_b)[0];
    let (par_m, par_p) = parity_place(&v, s, 0);
    let base = closed(v);

    let wrap = |faults: &[Option<u64>; 3]| {
        let cells: Vec<Rc<Cell<Option<u64>>>> =
            faults.iter().map(|&f| Rc::new(Cell::new(f))).collect();
        let devs: Vec<ReadFaultDisk> = base
            .iter()
            .enumerate()
            .map(|(i, d)| ReadFaultDisk {
                inner: d.clone(),
                bad_block: cells[i].clone(),
            })
            .collect();
        (devs, cells)
    };

    // Read-only scrub counts the I/O error on the unchecksummed padding column.
    let mut faults = [None; 3];
    faults[pad_m] = Some(pad_p);
    let (devs, _) = wrap(&faults);
    let mut ro = Volume::mount_pool(devs, true, T0).unwrap();
    let rep = ro.scrub().unwrap();
    assert_eq!(
        (rep.bad, rep.healed, rep.unrecoverable),
        (1, 0, 0),
        "ro scrub: {rep:?}"
    );

    // Read-write scrub counts, rebuilds from parity, and heals the column.
    let (devs, cells) = wrap(&faults);
    let mut rw = Volume::mount_pool(devs, false, T0).unwrap();
    let rep = rw.scrub().unwrap();
    assert_eq!(
        (rep.bad, rep.healed, rep.unrecoverable),
        (1, 1, 0),
        "rw scrub: {rep:?}"
    );
    assert_eq!(cells[pad_m].get(), None, "bad padding block was rewritten");
    let rep2 = rw.scrub().unwrap();
    assert_eq!(
        (rep2.bad, rep2.healed, rep2.unrecoverable),
        (0, 0, 0),
        "second scrub: {rep2:?}"
    );
    let root = rw.root().unwrap();
    let f = rw.lookup(root, b"one").unwrap();
    let mut buf = [0u8; BLOCK_SIZE];
    assert_eq!(rw.read_at(f, 0, &mut buf).unwrap(), BLOCK_SIZE);
    assert!(buf.iter().all(|&x| x == 0x42));
    clean(&mut rw);

    // Parity cannot be read either: neither of the two can be computed, but no data is
    // lost by it.
    faults[par_m] = Some(par_p);
    for ro in [true, false] {
        let (devs, _) = wrap(&faults);
        let mut v = Volume::mount_pool(devs, ro, T0).unwrap();
        let rep = v.scrub().unwrap();
        assert_eq!(
            (rep.unrecoverable, rep.unverifiable_mismatch),
            (0, 1),
            "{rep:?}"
        );
        clean(&mut v);
    }
}

/// The smallest pool that is accepted can hold files, and what it reports as
/// available can be written. RAID-Z2 took members so small that all chunks
/// were for metadata: `df` showed free space, and no file could be written.
#[test]
fn the_smallest_pools_hold_data() {
    for (n, profile) in [
        (2, PROFILE_MIRROR2),
        (3, PROFILE_MIRROR3),
        (3, PROFILE_RAIDZ1),
        (4, PROFILE_RAIDZ1),
        (5, PROFILE_RAIDZ1),
        (4, PROFILE_RAIDZ2),
        (5, PROFILE_RAIDZ2),
        (6, PROFILE_RAIDZ2),
        (7, PROFILE_RAIDZ2),
    ] {
        let shape = PoolShape::of(profile, GROUP).unwrap();
        let fits = |b: u64| shape.fits(&vec![b; n]);
        let least = (1..).find(|&b| fits(b)).unwrap();
        for blocks in [least, least + 1, least + 37, least + u64::from(GROUP)] {
            let mut v = rz(&vec![blocks as usize; n], profile);
            let what = alloc::format!("profile {profile}, {n} members of {blocks}");
            let avail = v.store.data_available();
            assert!(avail >= u64::from(GROUP) / 4, "{what}: {avail} available");
            let root = v.root().unwrap();
            let f = v.create(root, b"f", 0o644).unwrap();
            // Mirror pools keep room for metadata in the same space, which
            // is much of it in groups this small.
            let raidz = matches!(profile, PROFILE_RAIDZ1 | PROFILE_RAIDZ2);
            let write = if raidz { avail * 4 / 5 } else { avail / 2 };
            // (Whole rows of any width: the rest of a row that a write leaves is lost.)
            const PIECE: usize = 60;
            for b in (0..write).step_by(PIECE) {
                let at = b * BLOCK_SIZE as u64;
                let n = (write - b).min(PIECE as u64) as usize;
                let r = v.write_at(f, at, &vec![b as u8; n * BLOCK_SIZE]);
                assert_eq!(r, Ok(n * BLOCK_SIZE), "{what}: block {b} of {avail}");
            }
            clean(&mut v);
        }
    }
}

/// What a pool reports as available is what can be written: on a full pool
/// next to nothing (the system chunk is not counted), on a mirror that lost a
/// member only the chunks that still take writes, and also
/// the space of chunks not made yet, such as an added member's.
#[test]
fn available_space_of_a_pool_can_be_written() {
    const BIG: usize = 64 * BLOCK_SIZE;
    fn fill<D: BlockDevice>(v: &mut Volume<Pool<D>>, name: &[u8]) -> u64 {
        let root = v.root().unwrap();
        let f = v.create(root, name, 0o644).unwrap();
        let mut n = 0u64;
        while v.write_at(f, n * BIG as u64, &[7; BIG]) == Ok(BIG) {
            n += 1;
        }
        n * 64
    }
    /// At least 70 % of `avail` is written, and less than 64 groups' worth of
    /// it is still reported afterwards.
    fn check<D: BlockDevice>(v: &mut Volume<Pool<D>>, name: &[u8], ctx: &str) {
        let avail = v.store.data_available();
        let wrote = fill(v, name);
        let left = v.store.data_available();
        assert!(wrote <= avail, "{ctx}: {wrote} written of {avail}");
        assert!(wrote * 10 >= avail * 7, "{ctx}: {wrote} written of {avail}");
        assert!(left * 5 <= avail, "{ctx}: {left} left of {avail}");
    }
    for (n, profile) in [
        (2usize, PROFILE_MIRROR2),
        (4, PROFILE_MIRROR2),
        (3, PROFILE_RAIDZ1),
        (4, PROFILE_RAIDZ2),
    ] {
        let mut v = rz(&vec![8192; n], profile);
        check(&mut v, b"f", &alloc::format!("profile {profile} of {n}"));
        clean(&mut v);
    }
    // One of four mirror members is lost.
    let v = rz(&[8192; 4], PROFILE_MIRROR2);
    let mut v = writable(without(&closed(v), 0));
    check(&mut v, b"f", "degraded mirror");
    clean(&mut v);
}

/// The extent items over `blocks` are lost.
fn lose_extents(v: &mut Volume<Pool<MemoryDisk>>, exts: &[(u64, u64)]) {
    v.store.begin().unwrap();
    for &(s, l) in exts {
        let k = Key::new(s, T_EXTENT, l);
        v.store.delete(EXTENT_TREE, &k).unwrap();
    }
    v.store.commit((2000, 0)).unwrap();
}

/// A lost extent item comes back as whole rows, also if the file maps only
/// part of them. An item that covers less could never be freed.
#[test]
fn raidz_repair_recreates_extents_in_whole_rows() {
    const BS: u64 = BLOCK_SIZE as u64;
    for (sizes, profile) in [
        (&[8192usize, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192][..], PROFILE_RAIDZ1),
        (&[8192, 8192, 8192, 8192, 8192][..], PROFILE_RAIDZ2),
    ] {
        let mut v = rz(sizes, profile);
        let files = workload(&mut v);
        let root = v.root().unwrap();
        let one = v.create(root, b"one", 0o644).unwrap();
        v.write_at(one, 0, &[7; BLOCK_SIZE]).unwrap();
        // Two mappings that share the middle row.
        let f = v.create(root, b"punched", 0o644).unwrap();
        v.write_at(f, 0, &[6; 9 * BLOCK_SIZE]).unwrap();
        let ph = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
        v.fallocate(f, ph, 4 * BS, BS).unwrap();
        clean(&mut v);
        let used = v.statfs().1;
        let exts = raidz_extents(&mut v);
        lose_extents(&mut v, &exts);
        assert!(!v.check().ok());
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{profile} {}: {log:#?}", sizes.len());
        assert!(log.refused.is_empty(), "{log:#?}");
        assert_eq!(v.statfs().1, used);
        verify(&mut v, &files);
        v.unlink(root, b"one").unwrap();
        v.unlink(root, b"punched").unwrap();
        clean(&mut v);
        assert!(v.statfs().1 < used);
    }
}

/// The rest of the row belongs to something else: no item is made up, and
/// the row stays allocated.
#[test]
fn raidz_repair_refuses_a_row_that_is_not_free() {
    let mut v = rz(&[8192, 8192, 8192, 8192], PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 2 * BLOCK_SIZE]).unwrap();
    let (s, l) = raidz_extents(&mut v)[0];
    assert_eq!(l, 3);
    let (k, item) = v.store.extent_containing(s).unwrap();
    let mut item = ExtentItem::decode(&k, &item).unwrap();
    (item.flags, item.backref) = (
        EXT_META,
        BackRef::Meta {
            owner: 256,
            level: 0,
        },
    );
    lose_extents(&mut v, &[(s, l)]);
    v.store.begin().unwrap();
    let k = Key::new(s + 2, T_EXTENT, 1);
    v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    v.store.commit((2000, 0)).unwrap();
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.refused.iter().any(|r| r.contains("kept allocated")),
        "{log:#?}"
    );
    assert!(!log.actions.iter().any(|a| a.contains("recreated")));
    for (a, n) in v.store.free_runs().unwrap() {
        assert!(a >= s + 2 || a + n <= s, "{a} + {n}");
    }
}

/// A member that is being rebuilt still has old blocks. Scrub does not take
/// them for bad parity, and does not rewrite the members that are current.
#[test]
fn raidz_scrub_of_a_member_that_is_rebuilt_finds_nothing_bad() {
    for (n, profile) in [(3usize, PROFILE_RAIDZ1), (5, PROFILE_RAIDZ2)] {
        let mut v = rz(&vec![8192; n], profile);
        let files = workload(&mut v);
        let new = MemoryDisk::new(8192);
        v.replace_member(1, new, [0x77; 16]).unwrap();
        let members = closed(v);
        for ro in [true, false] {
            let ctx = alloc::format!("{profile}, read-only {ro}");
            let mut v = Volume::mount_pool(members.clone(), ro, T0).unwrap();
            // (Only a mount for writing goes on with it.)
            let state = [MemberState::Rebuilding, MemberState::Behind][usize::from(ro)];
            assert_eq!(states(&v)[1], state, "{ctx}");
            let r = v.scrub().unwrap();
            assert_eq!(
                (r.bad, r.healed, r.unrecoverable),
                (0, 0, 0),
                "{ctx}: {r:?}"
            );
            verify(&mut v, &files);
            if ro {
                continue;
            }
            rebuild(&mut v);
            sound(&mut v, &ctx);
        }
    }
}
