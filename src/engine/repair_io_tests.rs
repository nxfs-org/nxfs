// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair on a device with read errors that come and go. A block that cannot
//! be read is not damaged: nothing may be decided from it.

use alloc::collections::BTreeSet;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::pool::{Pool, PoolError};
use super::pool_test_help::*;
use super::tests::Rng;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk, crc32c};

/// Which reads fail.
#[derive(Default)]
pub(super) struct Faults {
    /// Reads so far.
    pub(super) reads: u64,
    /// These reads, by number.
    pub(super) nth: BTreeSet<u64>,
    /// Reads of these blocks, as often as given.
    pub(super) blocks: Vec<(u64, u64)>,
    /// One read in so many.
    odds: u64,
    rng: u64,
}

#[derive(Clone)]
pub(super) struct Flaky {
    pub(super) inner: MemoryDisk,
    pub(super) faults: Rc<RefCell<Faults>>,
}

impl Flaky {
    pub(super) fn new(inner: MemoryDisk) -> Self {
        Flaky {
            inner,
            faults: Rc::default(),
        }
    }
}

impl BlockDevice for Flaky {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        let mut f = self.faults.borrow_mut();
        f.reads += 1;
        let n = f.reads;
        if f.nth.contains(&n) {
            return Err(-5);
        }
        if let Some(x) = f.blocks.iter_mut().find(|x| x.0 == b && x.1 > 0) {
            x.1 -= 1;
            return Err(-5);
        }
        if f.odds > 0 {
            let mut rng = Rng(f.rng);
            let hit = rng.below(f.odds) == 0;
            f.rng = rng.0;
            if hit {
                return Err(-5);
            }
        }
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn discard(&mut self, start: u64, count: u64) -> core::result::Result<(), i32> {
        self.inner.discard(start, count)
    }
}

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// Nothing but `repair` reclaims, and nodes are read again and again.
fn opts() -> MountOptions {
    MountOptions {
        reclaim_on_request: true,
        cache_limit: 4,
        ..MountOptions::default()
    }
}

type Files = Vec<(u64, InodeRef, u8)>;

fn content(x: u8) -> Vec<u8> {
    alloc::vec![x; 2 * BLOCK]
}

/// 60 files, a snapshot, and changes after it; a file of each kind.
fn sample() -> (MemoryDisk, u64, Files) {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..60u8 {
        let f = v
            .create(root, alloc::format!("f{i:02}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &content(i + 1)).unwrap();
        files.push((FIRST_SUBVOL, f, i + 1));
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    let copies: Files = files.iter().map(|&(_, f, x)| (snap, f, x)).collect();
    for x in &mut files[..10] {
        x.2 += 100;
        v.write_at(x.1, 0, &content(x.2)).unwrap();
    }
    files.extend(copies);
    (v.unmount().unwrap(), snap, files)
}

/// Those of `files` that read back as they should.
fn readable<D: BlockDevice>(v: &mut Volume<D>, files: &Files) -> Files {
    let mut out = Vec::new();
    for &(sv, f, x) in files {
        let mut b = alloc::vec![0u8; 2 * BLOCK];
        if v.getattr_in(sv, f).is_ok_and(|a| a.nlink > 0)
            && v.read_at_in(sv, f, 0, &mut b) == Ok(2 * BLOCK)
            && b == content(x)
        {
            out.push((sv, f, x));
        }
    }
    out
}

/// Repair `disk` with these faults. Without them, all files that could be read
/// before still can, and a repair that is not disturbed leaves them too.
/// Returns how the first repair ended, and the number of its reads.
/// In order, apart from the blocks that stand for what a salvage lost.
fn whole_or_marked(r: &super::fsck::Report) -> bool {
    r.problems.iter().all(|p| p.contains(": lost data, bytes "))
}

fn repair_with(
    disk: &MemoryDisk,
    files: &Files,
    ropts: RepairOptions,
    ctx: &str,
    set: impl FnOnce(&mut Faults),
) -> (Result<RepairLog>, u64) {
    let mut v = Volume::mount(disk.clone(), true, (2, 0)).unwrap();
    let before = readable(&mut v, files);
    let dev = Flaky::new(disk.clone());
    let faults = Rc::clone(&dev.faults);
    let mut v = Volume::mount_with(dev, false, (3, 0), &opts()).unwrap();
    *faults.borrow_mut() = Faults::default();
    set(&mut faults.borrow_mut());
    let r = v.repair(ropts);
    let reads = faults.borrow().reads;
    *faults.borrow_mut() = Faults::default();
    let ending = r.as_ref().map(|l| &l.refused);
    let ctx = alloc::format!("{ctx}: {ending:?}");
    let dev = v.into_dev().inner;
    let mut v = Volume::mount(dev, false, (4, 0)).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
    let after = readable(&mut v, files);
    let lost = before.iter().filter(|x| !after.contains(x)).count();
    assert_eq!(lost, 0, "{ctx}: {lost} files of {} lost", before.len());
    // (Without --salvage a damaged tree is an error.)
    if let Ok(log) = v.repair(ropts) {
        assert!(whole_or_marked(&log.after), "{ctx}: {log:#?}");
    }
    let after = readable(&mut v, files);
    let lost = before.iter().filter(|x| !after.contains(x)).count();
    assert_eq!(lost, 0, "{ctx}: {lost} files lost in the second repair");
    (r, reads)
}

fn nodes_of(disk: &MemoryDisk, tree: u64) -> (u64, Vec<u64>) {
    let mut v = Volume::mount(disk.clone(), true, (2, 0)).unwrap();
    let top = v.store.root_of(tree).unwrap().block;
    let mut leaves = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            if n.is_leaf() {
                leaves.push(b);
            }
            Ok(())
        })
        .unwrap();
    (top, leaves)
}

/// The top node of a healthy tree cannot be read for a while. Salvage took the
/// tree for one without a readable item, and freed its data.
#[test]
fn salvage_does_not_empty_a_tree_that_cannot_be_read_for_a_while() {
    let (disk, snap, files) = sample();
    let (top, leaves) = nodes_of(&disk, snap);
    for block in [top, leaves[1]] {
        for times in [1, 2, 3, 4, 5, 6, u64::MAX] {
            let ctx = alloc::format!("block {block}, {times} times");
            let _ = repair_with(&disk, &files, SALVAGE, &ctx, |f| {
                f.blocks = alloc::vec![(block, times)];
            });
        }
    }
}

/// Salvage says which block it is, and changes nothing if it meets the error
/// before it has begun; so also for a tree that needs salvage as well.
#[test]
fn salvage_stops_at_a_block_that_the_device_cannot_read() {
    let (disk, snap, files) = sample();
    let (top, leaves) = nodes_of(&disk, snap);
    for hurt in [false, true] {
        let mut disk = disk.clone();
        if hurt {
            disk.write_block(leaves[leaves.len() / 2], &[0; BLOCK_SIZE])
                .unwrap();
        }
        for block in [top, leaves[1]] {
            let dev = Flaky::new(disk.clone());
            let faults = Rc::clone(&dev.faults);
            let mut v = Volume::mount_with(dev, false, (3, 0), &opts()).unwrap();
            let before = v.store.generation();
            faults.borrow_mut().blocks = alloc::vec![(block, u64::MAX)];
            let log = v.repair(SALVAGE).unwrap();
            let why = log.stopped.as_ref().expect("stopped");
            let named = alloc::format!("the device cannot read block {block},");
            assert!(why.contains(&named) && why.contains("ddrescue"), "{why}");
            assert_eq!(v.store.generation(), before, "{log:#?}");
            assert!(!log.after.ok());
            // Without --salvage it is an error, as before.
            assert_eq!(
                v.repair(RepairOptions::default()).unwrap_err(),
                crate::error::NxfsError::Io
            );
            assert_eq!(v.store.generation(), before);
            *faults.borrow_mut() = Faults::default();
            let log = v.repair(SALVAGE).unwrap();
            assert!(log.stopped.is_none(), "{log:#?}");
            assert!(whole_or_marked(&log.after), "{log:#?}");
            assert!(readable(&mut v, &files).len() >= if hurt { 90 } else { 120 });
        }
    }
}

/// On a mirror a read error with a good copy left is none. If the copy that is
/// left is damaged, the other one may still be good: nothing is decided.
#[test]
fn salvage_of_a_mirror_needs_every_copy_to_be_damaged() {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..40u8 {
        let f = v
            .create(root, alloc::format!("f{i:02}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &content(i + 1)).unwrap();
        files.push((FIRST_SUBVOL, f, i + 1));
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    let copies: Files = files.iter().map(|&(_, f, x)| (snap, f, x)).collect();
    files.extend(copies);
    let top = v.store.root_of(snap).unwrap().block;
    let place = [0, 1].map(|m| v.store.dev.place_on(m, top).unwrap());
    let members = v.into_dev().into_devices();
    for (bad, unread, stops) in [(None, 0, false), (Some(1), 0, true), (Some(0), 1, true)] {
        let ctx = alloc::format!("damaged {bad:?}, not readable {unread}");
        let mut devs: Vec<Flaky> = Vec::new();
        let mut faults = Vec::new();
        for (m, d) in members.iter().enumerate() {
            let mut d = d.clone();
            if bad == Some(m) {
                d.write_block(place[m], &[0; BLOCK_SIZE]).unwrap();
            }
            let f = Flaky::new(d);
            faults.push(Rc::clone(&f.faults));
            devs.push(f);
        }
        let mut v = pool_mount(devs, 3).unwrap();
        faults[unread].borrow_mut().blocks = alloc::vec![(place[unread], u64::MAX)];
        let log = v.repair(SALVAGE).unwrap();
        assert_eq!(log.stopped.is_some(), stops, "{ctx}: {log:#?}");
        *faults[unread].borrow_mut() = Faults::default();
        assert_eq!(readable(&mut v, &files).len(), files.len(), "{ctx}");
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{ctx}: {log:#?}");
        assert_eq!(readable(&mut v, &files).len(), files.len(), "{ctx}");
    }
}

/// A pool with a member away, one copy of some nodes damaged, and reads that
/// fail at random. Every node has a good copy somewhere, so nothing is ever
/// rebuilt, and what could be read without that member still can.
fn run_random_pool(v: &Volume<Pool<MemoryDisk>>, nodes: &[u64], files: &Files, seed: u64) {
    let mut rng = Rng(seed | 1);
    let n = v.store.dev.members.len();
    let mut members: Vec<MemoryDisk> = v.members().iter().map(|m| m.dev.clone().unwrap()).collect();
    for _ in 0..rng.below(4) {
        let at = places(v, nodes[rng.below(nodes.len() as u64) as usize]);
        let (m, p) = at[rng.below(at.len() as u64) as usize];
        // Another one of the same node may be damaged already.
        let good = at.iter().filter(|x| {
            let mut b = [0u8; BLOCK_SIZE];
            members[x.0].read_block(x.1, &mut b).unwrap();
            b != [0; BLOCK_SIZE]
        });
        if good.count() == at.len() {
            members[m].write_block(p, &[0; BLOCK_SIZE]).unwrap();
        }
    }
    if rng.below(4) > 0 {
        members.remove(rng.below(n as u64) as usize);
    }
    let ropts = RepairOptions {
        raise_refcounts: rng.below(2) == 0,
        trust_data: rng.below(2) == 0,
        salvage: rng.below(4) > 0,
        drop_tree: None,
    };
    let odds = [0, 16, 64, 256, 1024][rng.below(5) as usize];
    let ctx = alloc::format!("seed {seed}, 1 of {odds}, {ropts:?}");
    let Ok(mut v) = Volume::mount_pool(members.clone(), true, (2, 0)) else {
        return;
    };
    let before = readable(&mut v, files);
    let devs: Vec<Flaky> = members.into_iter().map(Flaky::new).collect();
    let faults: Vec<_> = devs.iter().map(|d| Rc::clone(&d.faults)).collect();
    let mut v = pool_mount(devs, 3).unwrap();
    if v.is_read_only() {
        return;
    }
    for f in &faults {
        f.borrow_mut().odds = odds;
        f.borrow_mut().rng = rng.next() | 1;
    }
    let r = v.repair(ropts);
    for f in &faults {
        *f.borrow_mut() = Faults::default();
    }
    if let Ok(log) = &r {
        assert!(
            !log.actions.iter().any(|a| a.contains("rebuilt subvolume")),
            "{ctx}: {log:#?}"
        );
    }
    let members = v.into_dev().into_devices().into_iter().map(|f| f.inner);
    let mut v = Volume::mount_pool(members.collect(), false, (4, 0)).unwrap();
    let after = readable(&mut v, files);
    let lost = before.iter().filter(|x| !after.contains(x)).count();
    assert_eq!(lost, 0, "{ctx}: {lost} of {} lost, {r:#?}", before.len());
}

fn run_random_pools(seeds: core::ops::Range<u64>) {
    for (profile, n) in [
        (PROFILE_MIRROR2, 3),
        (PROFILE_MIRROR3, 4),
        (PROFILE_RAIDZ1, 4),
    ] {
        let (mut v, snap, files) = pool_sample(profile, n);
        let mut nodes = Vec::new();
        for tree in [FIRST_SUBVOL, snap] {
            v.store
                .walk(tree, &mut |b, _| {
                    nodes.push(b);
                    Ok(())
                })
                .unwrap();
        }
        for seed in seeds.clone() {
            run_random_pool(&v, &nodes, &files, seed.wrapping_mul(0x9E37_79B9));
        }
    }
}

#[test]
fn repair_of_a_degraded_pool_survives_random_read_errors() {
    run_random_pools(1..60);
}

/// Reads that fail at random, in a volume with damage of several kinds.
fn run_random(seed: u64) {
    let (mut disk, snap, files) = sample();
    let mut rng = Rng(seed | 1);
    if rng.below(3) > 0 {
        let tree = if rng.below(2) == 0 {
            snap
        } else {
            FIRST_SUBVOL
        };
        let (top, leaves) = nodes_of(&disk, tree);
        let b = leaves[rng.below(leaves.len() as u64) as usize];
        if b != top {
            disk.write_block(b, &[0; BLOCK_SIZE]).unwrap();
        }
    }
    let odds = 1 << (3 + rng.below(8));
    let ropts = RepairOptions {
        raise_refcounts: rng.below(2) == 0,
        trust_data: rng.below(2) == 0,
        salvage: rng.below(4) > 0,
        drop_tree: None,
    };
    let ctx = alloc::format!("seed {seed}, 1 of {odds}, {ropts:?}");
    let _ = repair_with(&disk, &files, ropts, &ctx, |f| {
        f.odds = odds;
        f.rng = rng.next() | 1;
    });
}

#[test]
fn repair_survives_random_read_errors() {
    for seed in 0..60 {
        run_random(seed * 7919 + 3);
    }
}

/// `NXFS_REPAIR_SEED` is the first seed and `NXFS_REPAIR_SEEDS` how many.
#[test]
#[ignore = "long: random read errors during a repair"]
fn repair_survives_random_read_errors_long() {
    let env = |name: &str| std::env::var(name).ok().and_then(|x| x.parse::<u64>().ok());
    let first = env("NXFS_REPAIR_SEED").unwrap_or(1 << 32);
    for seed in first..first + env("NXFS_REPAIR_SEEDS").unwrap_or(2000) {
        run_random(seed.wrapping_mul(0x9E37_79B9));
    }
    run_random_pools(first..first + env("NXFS_REPAIR_SEEDS").unwrap_or(2000) / 2);
}

/// Any one read of a repair fails, with a tree that does need salvage.
#[test]
fn repair_survives_a_read_error_at_any_point() {
    let (disk, snap, files) = sample();
    let (_, leaves) = nodes_of(&disk, snap);
    let mut hurt = disk.clone();
    hurt.write_block(leaves[leaves.len() / 2], &[0; BLOCK_SIZE])
        .unwrap();
    for (disk, ropts) in [(&hurt, SALVAGE), (&disk, RepairOptions::default())] {
        let (r, reads) = repair_with(disk, &files, ropts, "no fault", |_| {});
        r.unwrap();
        // All would take minutes; an odd step meets each step of a repair.
        let step = (reads / 150).max(1) | 1;
        let mut n = 1;
        while n <= reads {
            let ctx = alloc::format!("read {n} of {reads}, {ropts:?}");
            let _ = repair_with(disk, &files, ropts, &ctx, |f| {
                f.nth.insert(n);
            });
            n += step;
        }
    }
}

/// A pool of `n` with files, a snapshot, and changes after it.
fn pool_sample(profile: u8, n: usize) -> (Volume<Pool<MemoryDisk>>, u64, Files) {
    let mut v = new_pool(n, profile);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..50u8 {
        let f = v
            .create(root, alloc::format!("f{i:02}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &content(i + 1)).unwrap();
        files.push((FIRST_SUBVOL, f, i + 1));
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    let copies: Files = files.iter().map(|&(_, f, x)| (snap, f, x)).collect();
    for x in &mut files[..25] {
        x.2 += 100;
        v.write_at(x.1, 0, &content(x.2)).unwrap();
    }
    files.extend(copies);
    (v, snap, files)
}

/// Mount with `opts` at the time `t`, and write also without all members.
fn pool_mount<D: BlockDevice>(
    devs: Vec<D>,
    t: u64,
) -> core::result::Result<Volume<Pool<D>>, PoolError> {
    Volume::mount_pool_with(devs, (t, 0), &opts(), &DEGRADED)
}

/// The good copy of a damaged node is on a member that is missing: that is not damage
/// of every copy. Salvage emptied the snapshot and freed its data, so that the member
/// came back for nothing. Once it is back, its copy is read, although it is behind.
#[test]
fn salvage_waits_for_a_copy_on_a_missing_member() {
    let (mut v, snap, files) = pool_sample(PROFILE_MIRROR2, 3);
    let top = v.store.root_of(snap).unwrap().block;
    let at = places(&v, top);
    assert_eq!(at.len(), 2);
    let members = v.into_dev().into_devices();
    for (bad, away) in [(at[0], at[1]), (at[1], at[0])] {
        let mut m = members.clone();
        m[bad.0].write_block(bad.1, &[0; BLOCK_SIZE]).unwrap();
        let gone = m.remove(away.0);
        let mut v = pool_mount(m, 3).unwrap();
        assert!(!v.is_read_only());
        let log = v.repair(SALVAGE).unwrap();
        let why = log.stopped.expect("stopped");
        assert!(why.contains("missing or outdated"), "{why}");
        // Changes while it is away make it stale.
        let root = v.root().unwrap();
        v.mkdir(root, b"meanwhile", 0o755).unwrap();
        let mut m = v.into_dev().into_devices();
        m.push(gone);
        let mut v = pool_mount(m, 4).unwrap();
        // It is read, so there is nothing to give up.
        let whole = |v: &mut Volume<Pool<MemoryDisk>>, ctx: &str| {
            let log = v.repair(SALVAGE).unwrap();
            assert!(log.stopped.is_none(), "{ctx}: {log:#?}");
            assert_eq!(log.lost, Vec::<String>::new(), "{ctx}");
            assert_eq!(readable(v, &files).len(), files.len(), "{ctx}");
        };
        whole(&mut v, "back");
        // Nor does the start of its rebuild change that, also after new mounts.
        assert!(!v.rebuild(1).unwrap().done);
        for t in 5..8 {
            v = pool_mount(v.into_dev().into_devices(), t).unwrap();
            whole(&mut v, &alloc::format!("mount {t}"));
        }
        // The whole rebuild takes that copy: any copy with the right CRC is a good one
        // (POOLS 8). Nothing is lost.
        let m = v.into_dev().into_devices();
        let mut v = pool_mount(m.clone(), 8).unwrap();
        assert_eq!(rebuild(&mut v).lost, 0);
        assert_eq!(v.lost_blocks(), []);
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.stopped.is_none() && log.after.ok(), "{log:#?}");
        assert_eq!(readable(&mut v, &files).len(), files.len());
        // A new device was in its place for a while, and is missing now; the old one is
        // no member any more: still.
        let mut m = m;
        let old = m.remove(away.0);
        let mut v = pool_mount(m, 8).unwrap();
        let new = MemoryDisk::new(SIZE);
        v.replace_member(away.0 as u16, new, [0x77; 16]).unwrap();
        let mut m = v.into_dev().into_devices();
        m[away.0] = old;
        for t in 9..12 {
            let mut v = pool_mount(m, t).unwrap();
            assert!(v.repair(SALVAGE).unwrap().stopped.is_some(), "mount {t}");
            m = v.into_dev().into_devices();
        }
        // As it was, all of it back: everything is there.
        let mut m = members.clone();
        m[bad.0].write_block(bad.1, &[0; BLOCK_SIZE]).unwrap();
        let mut v = pool_mount(m, 5).unwrap();
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.stopped.is_none() && log.after.ok(), "{log:#?}");
        assert_eq!(readable(&mut v, &files).len(), files.len());
    }
}

/// A member is lost for good, and the other copy of a node is damaged. Salvage
/// works before the rebuild of the one that comes for it, as an empty device has no
/// copy that may be good, and after it: the rebuild goes on past that node.
#[test]
fn a_pool_with_a_lost_member_and_a_damaged_copy_can_be_put_in_order() {
    for (profile, n) in [
        (PROFILE_MIRROR2, 2),
        (PROFILE_MIRROR2, 3),
        (PROFILE_RAIDZ1, 3),
    ] {
        let (mut v, snap, files) = pool_sample(profile, n);
        let top = v.store.root_of(snap).unwrap().block;
        let at = places(&v, top);
        let members = v.into_dev().into_devices();
        for (bad, lost, rebuilt) in [(0, 1, false), (1, 0, false), (0, 1, true), (1, 0, true)] {
            let ctx = alloc::format!(
                "profile {profile}, {n} members, {bad} bad, {lost} lost, rebuilt {rebuilt}"
            );
            let (Some(&bad), lost) = (at.get(bad), at.get(lost).map_or(n - 1, |x| x.0)) else {
                continue;
            };
            if bad.0 == lost {
                continue;
            }
            let mut m = members.clone();
            m[bad.0].write_block(bad.1, &[0; BLOCK_SIZE]).unwrap();
            m[lost] = emptied(&m[lost]);
            let mut v = pool_mount(m, 3).unwrap();
            if rebuilt {
                assert!(v.rebuild(u64::MAX).unwrap().done, "{ctx}");
                assert_eq!(v.lost_blocks(), [(top, 1)], "{ctx}: nothing to test");
            }
            // Also after a new mount.
            for again in [false, true] {
                if again {
                    v = pool_mount(v.into_dev().into_devices(), 4).unwrap();
                }
                let log = v.repair(SALVAGE).unwrap();
                assert!(log.stopped.is_none(), "{ctx}, {again}: {log:#?}");
            }
            rebuild(&mut v);
            sound(&mut v, &ctx);
            // Only the snapshot whose top node was lost is empty.
            let left = readable(&mut v, &files);
            let live = files.iter().filter(|f| f.0 == FIRST_SUBVOL).count();
            assert_eq!(
                left.iter().filter(|f| f.0 == FIRST_SUBVOL).count(),
                live,
                "{ctx}"
            );
        }
    }
}

/// That no copy has the checksum cannot be told while one cannot be read, or is
/// on a missing member.
#[test]
fn a_copy_out_of_reach_leaves_checksums_undecided() {
    let (mut v, _, files) = pool_sample(PROFILE_MIRROR2, 3);
    let k = Key::new(files[0].1.ino, T_EXTENT_DATA, 0);
    let (_, item) = v.store.seek_ge(FIRST_SUBVOL, &k).unwrap().unwrap();
    let b = FileExtent::decode(&item).unwrap().disk_start;
    let new = v.store.read_data(b).unwrap();
    let old = [9u8; BLOCK];
    let at = places(&v, b);
    let mut members = v.into_dev().into_devices();
    members[at[0].0].write_block(at[0].1, &old).unwrap();
    for away in [false, true] {
        let mut devs: Vec<Flaky> = members.iter().cloned().map(Flaky::new).collect();
        let faults = Rc::clone(&devs[at[1].0].faults);
        if away {
            devs.remove(at[1].0);
        }
        let v = pool_mount(devs, 3).unwrap();
        if !away {
            assert!(v.store.no_copy_matches(b, 1).unwrap());
            assert!(!v.store.no_copy_matches(b, crc32c(&new)).unwrap());
            assert!(!v.store.no_copy_matches(b, crc32c(&old)).unwrap());
            faults.borrow_mut().blocks = alloc::vec![(at[1].1, u64::MAX)];
        }
        assert!(!v.store.no_copy_matches(b, 1).unwrap(), "away {away}");
    }
}

const TRUST: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: true,
    salvage: false,
    drop_tree: None,
};

/// Copies of a block without a checksum that differ, or that cannot all be read:
/// nothing shows which one is good. Taking the first one made the next scrub
/// write it over the others.
#[test]
fn trust_data_does_not_choose_between_copies() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fault {
        None,
        Differs,
        Unreadable,
        Missing,
    }
    for (profile, n) in [
        (PROFILE_MIRROR2, 2),
        (PROFILE_MIRROR3, 3),
        (PROFILE_RAIDZ1, 3),
        (PROFILE_RAIDZ2, 4),
    ] {
        for fault in [
            Fault::None,
            Fault::Differs,
            Fault::Unreadable,
            Fault::Missing,
        ] {
            for m in 0..n {
                let ctx = alloc::format!("profile {profile}, member {m}, {fault:?}");
                let devs = disks(n).into_iter().map(Flaky::new).collect();
                let mut v = pool_on(devs, profile);
                let root = v.root().unwrap();
                let f = v.create(root, b"a", 0o644).unwrap();
                v.write_at(f, 0, &[9; BLOCK]).unwrap();
                let maps = v.extent_maps();
                let b = *maps.data_extents.first_key_value().unwrap().0;
                v.store.begin().unwrap();
                v.store.csum_clear(b, 1).unwrap();
                v.store.commit((1, 0)).unwrap();
                let at = places(&v, b).into_iter().find(|p| p.0 == m).map(|p| p.1);
                if at.is_none() && fault != Fault::Missing {
                    continue; // parity: see below
                }
                let mut members: Vec<_> = v.into_dev().into_devices();
                if let Some(at) = at {
                    let d = &mut members[m];
                    match fault {
                        Fault::Differs => d.write_block(at, &[0xaa; BLOCK_SIZE]).unwrap(),
                        Fault::Unreadable => {
                            d.faults.borrow_mut().blocks.push((at, u64::MAX));
                        }
                        _ => {}
                    }
                }
                if fault == Fault::Missing {
                    members.remove(m);
                }
                let mut v = pool_mount(members, 3).unwrap();
                let log = v.repair(TRUST).unwrap();
                let told = |r: &alloc::string::String| r.contains(&alloc::format!("block {b}: "));
                if fault == Fault::None {
                    assert!(log.after.ok(), "{ctx}: {log:#?}");
                    assert_eq!(v.csum_get(b), Ok(Some(crc32c(&[9; BLOCK]))), "{ctx}");
                } else {
                    // (With the parity member away the data may be all there.)
                    assert!(log.refused.iter().any(told), "{ctx}: {log:#?}");
                    assert_eq!(v.csum_get(b), Ok(None), "{ctx}");
                    let _ = v.scrub();
                }
                let members = v.into_dev().into_devices();
                if fault == Fault::Differs {
                    // The other copies are as they were.
                    let v = mount(members, true);
                    let mut buf = [0u8; BLOCK_SIZE];
                    let good = (0..v.store.dev.copies(b)).any(|i| {
                        v.store.dev.read_copy(b, i, &mut buf).is_ok() && buf == [9; BLOCK_SIZE]
                    });
                    assert!(good, "{ctx}: the good copy is gone");
                }
            }
        }
    }
}
