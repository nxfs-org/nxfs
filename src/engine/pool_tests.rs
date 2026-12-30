// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Pools with single and mirror profiles on the real engine: files, damage, members
//! that are away, power cuts, replacement (`POOLS.md`).

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::format::*;
use super::fs::*;
use super::pool::{MemberState, Pool, PoolError, PoolShape};
use super::pool_test_help::*;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const T0: (u64, u32) = (1000, 0);

/// A member device that logs physical writes.
struct LogDisk {
    inner: MemoryDisk,
    writes: Rc<RefCell<Vec<u64>>>,
}

impl BlockDevice for LogDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.writes.borrow_mut().push(b);
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.inner.flush()
    }
}

fn pool(sizes: &[usize], profile: u8) -> Volume<Pool<MemoryDisk>> {
    pool_on(sizes.iter().map(|&s| MemoryDisk::new(s)).collect(), profile)
}

/// The system chunks have a stripe that ends behind its member.
#[test]
fn hostile_system_chunk_physical_range_is_rejected() {
    use crate::format::records::Records;
    use crate::format::registry::RECORD_SYSTEM_CHUNKS;
    use crate::format::slot::SlotRef;
    let mut members = closed(pool(&[8192, 8192], PROFILE_MIRROR2));
    for member in &mut members {
        super::relink::change_slots(member, 8192, &|b| {
            let mut records = Records::read(&SlotRef::over(&b[..]).unwrap()).unwrap();
            let mut data = records.get(RECORD_SYSTEM_CHUNKS).unwrap().data.clone();
            // The first block of the first stripe of the first chunk.
            let at = 8 + 24 + 8 + 2;
            assert!(get_u64(&data, at) >= FIRST_DATA_BLOCK);
            put_u64(&mut data, at, 8192);
            records.set(RECORD_SYSTEM_CHUNKS, data);
            records.write(b).unwrap();
        });
    }
    assert!(Volume::mount_pool(members, true, T0).is_err());
}

/// Files of known content across several groups.
pub(super) fn workload<D: BlockDevice>(v: &mut Volume<D>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let mut files = Vec::new();
    for i in 0..6u8 {
        let name = alloc::format!("f{i}").into_bytes();
        let f = v.create(d, &name, 0o644).unwrap();
        let data: Vec<u8> = (0..(40_000 + 70_000 * usize::from(i)))
            .map(|x| (x as u8) ^ i)
            .collect();
        v.write_at(f, 0, &data).unwrap();
        files.push((name, data));
    }
    let f0 = v.lookup(d, b"f0").unwrap();
    v.set_xattr(f0, b"user.x", &[7u8; 9000], 0).unwrap();
    files
}

pub(super) fn verify<D: BlockDevice>(v: &mut Volume<D>, files: &[(Vec<u8>, Vec<u8>)]) {
    let root = v.root().unwrap();
    let d = v.lookup(root, b"d").unwrap();
    for (name, data) in files {
        let f = v.lookup(d, name).unwrap();
        let mut b = vec![0u8; data.len()];
        assert_eq!(v.read_at(f, 0, &mut b).unwrap(), data.len());
        assert!(b == *data, "content of {name:?}");
    }
}

fn clean<D: BlockDevice>(v: &mut Volume<D>) {
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// The commit the pool fell back to is whole; that it is not the newest one
/// is the only finding.
fn clean_fallback<D: BlockDevice>(v: &mut Volume<D>) {
    let r = v.check();
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    assert!(r.problems[0].contains("damaged trees"), "{:#?}", r.problems);
}

#[test]
fn mirror_pools_round_trip_in_any_member_order() {
    for (sizes, profile) in [
        (&[8192usize, 8192][..], PROFILE_MIRROR2),
        (&[8192, 8192, 8192][..], PROFILE_MIRROR3),
        (&[7000, 8192, 12000][..], PROFILE_MIRROR2),
        (&[8192][..], PROFILE_SINGLE),
    ] {
        let mut v = pool(sizes, profile);
        let files = workload(&mut v);
        clean(&mut v);
        verify(&mut v, &files);
        let mut members = closed(v);
        // Each member carries its own device id and the pool's identity.
        for (i, m) in members.iter().enumerate() {
            let mut b = [0u8; BLOCK_SIZE];
            m.read_block(16, &mut b).unwrap();
            let l = Label::decode(&b, 16).unwrap();
            assert_eq!(usize::from(l.device_id), i);
            assert_eq!(l.volume_uuid, UUID);
            assert_eq!(l.format_blocks, sizes[i] as u64);
        }
        members.reverse();
        let mut v = Volume::mount_pool(members, false, T0).unwrap();
        assert!(all_online(&v));
        verify(&mut v, &files);
        clean(&mut v);
        // Still writable after the remount.
        let root = v.root().unwrap();
        let f = v.create(root, b"after", 0o644).unwrap();
        v.write_at(f, 0, &[1u8; 30_000]).unwrap();
        clean(&mut v);
    }
}

#[test]
fn mixed_size_members_are_never_written_outside_their_windows() {
    // A chunk's stripes lie inside each member's data window, and
    // no stripe extends past the smallest member that holds it.
    let sizes = [7000usize, 8192, 12000];
    let logs: Vec<Rc<RefCell<Vec<u64>>>> = sizes
        .iter()
        .map(|_| Rc::new(RefCell::new(Vec::new())))
        .collect();
    let devs: Vec<LogDisk> = sizes
        .iter()
        .zip(&logs)
        .map(|(&s, l)| LogDisk {
            inner: MemoryDisk::new(s),
            writes: l.clone(),
        })
        .collect();
    let mut v = pool_on(devs, PROFILE_MIRROR2);
    let files = workload(&mut v);
    // Fill most of the space.
    let root = v.root().unwrap();
    let big = v.create(root, b"big", 0o644).unwrap();
    let mut off = 0u64;
    while v.write_at(big, off, &vec![3u8; 64 * 4096]).is_ok() {
        off += 64 * 4096;
    }
    verify(&mut v, &files);
    clean(&mut v);
    let chunks: Vec<ChunkItem> = v.store.dev.chunks.values().cloned().collect();
    for (i, &size) in sizes.iter().enumerate() {
        let size = size as u64;
        let mine: Vec<(u64, u64)> = chunks
            .iter()
            .flat_map(|c| {
                c.stripes
                    .iter()
                    .filter(move |s| usize::from(s.0) == i)
                    .map(move |s| (s.1, s.1 + c.len))
            })
            .collect();
        for &(a, z) in &mine {
            assert!(
                a >= FIRST_DATA_BLOCK && z <= size - TAIL_BLOCKS,
                "stripe ({a},{z}) on member {i}"
            );
        }
        for &p in logs[i].borrow().iter() {
            let system = p < FIRST_DATA_BLOCK || (p >= size - TAIL_BLOCKS && p < size);
            let striped = mine.iter().any(|&(a, z)| p >= a && p < z);
            assert!(
                system || striped,
                "member {i}: write to physical block {p} outside its regions"
            );
        }
    }
}

#[test]
fn invalid_pool_configurations_are_refused() {
    let format = |n: usize, profile: u8, uuid: [u8; 16]| {
        let shape = PoolShape::of(profile, GROUP).unwrap();
        Volume::format_pool(disks(n), &shape, uuid, HKEY, T0, 0)
    };
    for (n, profile) in [
        (1, PROFILE_MIRROR2),
        (2, PROFILE_MIRROR3),
        (2, PROFILE_RAIDZ1),
        (3, PROFILE_RAIDZ2),
        (17, PROFILE_MIRROR2),
        (0, PROFILE_SINGLE),
    ] {
        let r = format(n, profile, UUID);
        assert!(r.is_err(), "profile {profile} on {n} members");
    }
    assert!(format(2, PROFILE_MIRROR2, [0; 16]).is_err());
    // Members of two different pools, and the same member twice.
    let a = closed(new_pool(2, PROFILE_MIRROR2));
    let b = closed(format(2, PROFILE_MIRROR2, [9; 16]).unwrap());
    let mixed = vec![a[0].clone(), b[1].clone()];
    assert!(Volume::mount_pool(mixed, false, T0).is_err());
    let twice = vec![a[0].clone(), a[0].clone()];
    assert!(Volume::mount_pool(twice, false, T0).is_err());
}

#[test]
fn two_member_mirror_with_one_missing_mounts_read_only_and_reads_everything() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let all = closed(v);
    for keep in 0..2 {
        let mut d = Volume::mount_pool(vec![all[keep].clone()], false, T0).unwrap();
        assert!(
            d.store.is_read_only(),
            "no chunk keeps full redundancy: read-only (POOLS 5.2)"
        );
        let st = states(&d);
        assert_eq!(st[keep], MemberState::Online);
        assert_eq!(st[1 - keep], MemberState::Missing);
        verify(&mut d, &files);
        clean(&mut d);
    }
}

/// A chunk that takes metadata has a stripe on member `m`.
pub(super) fn holds_metadata(v: &Volume<Pool<MemoryDisk>>, m: usize) -> bool {
    let mut meta = v.store.dev.chunks.values();
    meta.any(|c| c.flags & CHUNK_METADATA != 0 && c.stripes.iter().any(|s| usize::from(s.0) == m))
}

#[test]
fn degraded_three_member_mirror_writes_only_to_fully_present_chunks() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    // The one that has no metadata: with another one away, it would be read-only.
    let away = (0..3).find(|&m| !holds_metadata(&v, m)).unwrap();
    let mut members = closed(v);
    let absent = members.remove(away);
    let mut d = Volume::mount_pool(members, false, T0).unwrap();
    assert!(!d.store.is_read_only());
    assert_eq!(states(&d)[away], MemberState::Missing);
    verify(&mut d, &files);
    let root = d.root().unwrap();
    let f = d.create(root, b"degraded", 0o644).unwrap();
    let data: Vec<u8> = (0..300_000).map(|x| (x % 251) as u8).collect();
    d.write_at(f, 0, &data).unwrap();
    clean(&mut d);
    // No new block landed in a chunk with a stripe on that member.
    let blocked = super::pool::PoolHooks::blocked(&d.store.dev);
    assert!(!blocked.is_empty());
    let maps = d.extent_maps();
    for (&s, &(l, br)) in &maps.data_extents {
        if matches!(br, super::store::BackRef::Data { ino, .. } if ino == f.ino) {
            assert!(
                !blocked.iter().any(|&(a, n)| s < a + n && a < s + l),
                "extent ({s},{l}) in a blocked chunk"
            );
        }
    }
    // It returns: it missed commits, so it is behind and rebuilt.
    let mut members = closed(d);
    members.push(absent);
    let mut back = Volume::mount_pool(members, false, T0).unwrap();
    assert_eq!(states(&back)[away], MemberState::Rebuilding);
    verify(&mut back, &files);
    let fd = back.lookup(root, b"degraded").unwrap();
    let mut b = vec![0u8; data.len()];
    back.read_at(fd, 0, &mut b).unwrap();
    assert!(b == data, "data written while it was absent");
    clean(&mut back);
}

#[test]
fn fsck_checks_the_device_tree() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    workload(&mut v);
    clean(&mut v);
    let r = v.check();
    assert!(r.trees >= 5, "the device tree is walked: {} trees", r.trees);
    // A chunk with a stripe on a member that does not exist, and one that is damaged.
    let c = v.store.dev.chunks.last_key_value().unwrap().1.clone();
    let members = closed(v);
    let mut other = c.clone();
    other.stripes[1].0 = 9;
    let mut short = c.encode();
    short.truncate(9);
    for bad in [other.encode(), short] {
        let mut v = mount(members.clone(), false);
        v.store.begin().unwrap();
        v.store.insert(DEVICE_TREE, c.key(), &bad).unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok());
    }
}

#[test]
fn fsck_checks_the_labels_of_all_members() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    workload(&mut v);
    let base = closed(v);
    let at = label_blocks(8192);
    let reported = |members: Vec<MemoryDisk>, what: &str| {
        let mut v = Volume::mount_pool(members, true, T0).unwrap();
        assert_eq!(states(&v), [MemberState::Online; 2]);
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains("label")),
            "{what}: {:#?}",
            r.problems
        );
    };
    for m in 0..2 {
        for b in at {
            let mut members = base.clone();
            flip(&mut members[m], b, 40);
            reported(members, "damaged");
            // The CRC is right, and it says something else.
            let mut members = base.clone();
            let mut l = [0u8; BLOCK_SIZE];
            members[m].read_block(b, &mut l).unwrap();
            l[72] ^= 1; // the time
            let crc = crate::storage::crc32c(&l[..BLOCK_SIZE - 4]);
            put_u32(&mut l, BLOCK_SIZE - 4, crc);
            members[m].write_block(b, &l).unwrap();
            reported(members, "another time");
            // The one of the other member.
            let mut members = base.clone();
            base[1 - m].read_block(b, &mut l).unwrap();
            members[m].write_block(b, &l).unwrap();
            if b != at[0] {
                reported(members, "of another member");
            }
        }
    }
}

// ---------------------------------------------------------------------
// Copies, scrub, rebuild, crashes
// ---------------------------------------------------------------------

fn flip(d: &mut MemoryDisk, p: u64, at: usize) {
    let mut b = [0u8; BLOCK_SIZE];
    d.read_block(p, &mut b).unwrap();
    b[at] ^= 0x5a;
    d.write_block(p, &b).unwrap();
}

/// First data extent's start and the first subvolume tree's root node.
fn data_and_node(v: &mut Volume<Pool<MemoryDisk>>) -> (u64, u64) {
    let maps = v.extent_maps();
    let (&s, _) = maps.data_extents.iter().next().unwrap();
    let node = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    (s, node)
}

#[test]
fn a_corrupted_copy_is_never_served_and_scrub_heals_it() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let (s, node) = data_and_node(&mut v);
    let (pd, pn) = (
        v.store.dev.place_on(0, s).unwrap(),
        v.store.dev.place_on(0, node).unwrap(),
    );
    let mut members = closed(v);
    flip(&mut members[0], pd, 100);
    flip(&mut members[0], pn, 200);
    let mut v = Volume::mount_pool(members, false, T0).unwrap();
    verify(&mut v, &files);
    clean(&mut v);
    assert!(
        v.store.corrected_reads() >= 2,
        "reads fell back to the good copy"
    );
    let r = v.scrub().unwrap();
    assert!(
        r.bad >= 2 && r.healed == r.bad && r.unrecoverable == 0,
        "{r:?}"
    );
    let r2 = v.scrub().unwrap();
    assert_eq!((r2.bad, r2.healed, r2.unrecoverable), (0, 0, 0), "{r2:?}");
    // Both copies of one data block damaged: the read fails, never
    // returning unverified bytes, and scrub reports it.
    let p1 = v.store.dev.place_on(1, s).unwrap();
    let mut members = closed(v);
    flip(&mut members[0], pd, 300);
    flip(&mut members[1], p1, 300);
    let mut v = Volume::mount_pool(members, false, T0).unwrap();
    let r = v.scrub().unwrap();
    assert_eq!(r.unrecoverable, 1, "{r:?}");
    let root = v.root().unwrap();
    let d = v.lookup(root, b"d").unwrap();
    let mut failed = false;
    for (name, data) in &files {
        let f = v.lookup(d, name).unwrap();
        let mut b = vec![0u8; data.len()];
        failed |= matches!(v.read_at(f, 0, &mut b), Err(NxfsError::Corrupted));
    }
    assert!(failed, "the doubly damaged block is reported, not returned");
}

#[test]
fn a_rebuild_restores_redundancy_and_an_outdated_member_is_never_trusted() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let mut files = workload(&mut v);
    let mut members = closed(v);
    let absent = members.pop().unwrap();
    let mut d = writable(members);
    let root = d.root().unwrap();
    let dd = d.lookup(root, b"d").unwrap();
    for i in 0..4u8 {
        let name = alloc::format!("g{i}").into_bytes();
        let f = d.create(dd, &name, 0o644).unwrap();
        let data: Vec<u8> = (0..120_000usize)
            .map(|x| (x as u8).wrapping_mul(i + 3))
            .collect();
        d.write_at(f, 0, &data).unwrap();
        files.push((name, data));
    }
    // Overwrite part of an old file while member 2 is absent.
    let f1 = d.lookup(dd, b"f1").unwrap();
    d.write_at(f1, 0, &[0xeeu8; 50_000]).unwrap();
    let mut new1 = files[1].1.clone();
    new1[..50_000].fill(0xee);
    files[1].1 = new1;
    let mut members = closed(d);
    members.push(absent);
    // Without a rebuild, member 2 cannot stand in for member 0: chunks on members
    // {0, 2} have no current copy.
    assert!(
        Volume::mount_pool(without(&members, 0), false, T0).is_err(),
        "outdated copies are not trusted"
    );
    let mut v = Volume::mount_pool(members, false, T0).unwrap();
    assert_eq!(states(&v)[2], MemberState::Rebuilding);
    let mut calls = 0;
    loop {
        calls += 1;
        let p = v.rebuild(8).unwrap();
        if p.done {
            break;
        }
        assert!(calls < 10_000);
    }
    assert!(
        calls > 2,
        "the rebuild ran in bounded steps ({calls} calls)"
    );
    assert!(all_online(&v));
    verify(&mut v, &files);
    clean(&mut v);
    let members = closed(v);
    let mut v = Volume::mount_pool(without(&members, 0), false, T0).unwrap();
    assert_eq!(states(&v)[2], MemberState::Online, "member 2 is current");
    verify(&mut v, &files);
    clean(&mut v);
}

/// All reads from the data region of a member fail.
struct NoData(MemoryDisk, bool);

impl BlockDevice for NoData {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if self.1 && b >= FIRST_DATA_BLOCK && b < self.0.total_blocks() - TAIL_BLOCKS {
            return Err(-5);
        }
        self.0.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.0.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.0.total_blocks()
    }
}

#[test]
fn member_read_errors_are_served_from_the_other_copy() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let members = closed(v);
    for fails in 0..2 {
        let devs = members.iter().enumerate();
        let devs = devs.map(|(m, d)| NoData(d.clone(), m == fails)).collect();
        let mut v = Volume::mount_pool(devs, false, T0).unwrap();
        verify(&mut v, &files);
        clean(&mut v);
    }
}

/// Pool crash harness: members share one ordered event log.
#[derive(Clone)]
pub(super) enum Ev {
    W(usize, u64, alloc::boxed::Box<[u8; BLOCK_SIZE]>),
    F(usize),
}

pub(super) struct TapDisk {
    id: usize,
    img: MemoryDisk,
    log: Rc<RefCell<Vec<Ev>>>,
}

impl BlockDevice for TapDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.img.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.log
            .borrow_mut()
            .push(Ev::W(self.id, b, alloc::boxed::Box::new(*buf)));
        self.img.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.img.total_blocks()
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.log.borrow_mut().push(Ev::F(self.id));
        Ok(())
    }
}

pub(super) fn tap(base: &[MemoryDisk], log: &Rc<RefCell<Vec<Ev>>>) -> Vec<TapDisk> {
    base.iter()
        .enumerate()
        .map(|(id, d)| TapDisk {
            id,
            img: d.clone(),
            log: log.clone(),
        })
        .collect()
}

/// Member images after a crash at event `k`: Prefix applies every write
/// before `k`; FlushedOnly only those each member flushed before `k`.
pub(super) fn crash_members(
    base: &[MemoryDisk],
    log: &[Ev],
    k: usize,
    flushed_only: bool,
) -> Vec<MemoryDisk> {
    let mut imgs: Vec<MemoryDisk> = base.to_vec();
    let last_flush: Vec<Option<usize>> = (0..base.len())
        .map(|m| {
            log[..k]
                .iter()
                .rposition(|e| matches!(e, Ev::F(x) if *x == m))
        })
        .collect();
    for (i, e) in log[..k].iter().enumerate() {
        if let Ev::W(m, b, d) = e
            && (!flushed_only || last_flush[*m].is_some_and(|f| i < f))
        {
            imgs[*m].write_block(*b, d).unwrap();
        }
    }
    imgs
}

pub(super) fn small_workload<D: BlockDevice>(
    v: &mut Volume<D>,
    tag: u8,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let root = v.root().unwrap();
    let d = match v.lookup(root, b"d") {
        Ok(d) => d,
        Err(_) => v.mkdir(root, b"d", 0o755).unwrap(),
    };
    let mut files = Vec::new();
    for i in 0..3u8 {
        let name = alloc::format!("s{tag}-{i}").into_bytes();
        let f = v.create(d, &name, 0o644).unwrap();
        let data: Vec<u8> = (0..20_000usize).map(|x| (x as u8) ^ i ^ tag).collect();
        v.write_at(f, 0, &data).unwrap();
        files.push((name, data));
    }
    files
}

#[test]
fn crash_sweep_pool_commit_on_a_mirror() {
    // A write on a healthy mirror pool, crashed at every event: each image
    // mounts with all members (a member that missed the last commit comes
    // back behind and is rebuilt), holds the old or the new file, and is
    // fsck-clean.
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = small_workload(&mut v, 0);
    let base = closed(v);
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut v = Volume::mount_pool(tap(&base, &log), false, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"new", 0o644).unwrap();
    let data = vec![0x77u8; 30_000];
    v.write_at(f, 0, &data).unwrap();
    drop(v);
    let log = log.borrow().clone();
    let (mut old, mut new, mut stale) = (0, 0, 0);
    for k in 0..=log.len() {
        for flushed_only in [false, true] {
            let m = crash_members(&base, &log, k, flushed_only);
            let mut r = Volume::mount_pool(m, false, T0).unwrap_or_else(|e| {
                panic!(
                    "event {k}/{} flushed_only {flushed_only}: mount {e:?}",
                    log.len()
                )
            });
            stale += usize::from(!all_online(&r));
            rebuild(&mut r);
            assert!(all_online(&r));
            verify(&mut r, &files);
            let root = r.root().unwrap();
            match r.lookup(root, b"new") {
                Ok(nf) => {
                    let a = r.getattr(nf).unwrap();
                    if a.size == data.len() as u64 {
                        let mut b = vec![0u8; data.len()];
                        r.read_at(nf, 0, &mut b).unwrap();
                        assert!(b == data, "event {k}");
                        new += 1;
                    } else {
                        assert_eq!(a.size, 0, "event {k}: a committed state");
                        old += 1;
                    }
                }
                Err(_) => old += 1,
            }
            clean(&mut r);
        }
    }
    std::println!(
        "pool commit crash sweep: {} events, old {old}, new {new}, a member behind at mount {stale}",
        log.len()
    );
    assert!(old > 0 && new > 0);
}

/// Pool fuzzing (POOLS.md 12): mutate one block of a member (label,
/// commit slot, or a node copy, the device tree included; CRCs recomputed,
/// half of the node mutations structure-aware), sometimes the same node on
/// both members, then open, mount, check, read and write. Any outcome but a
/// panic or a hang is acceptable.
#[test]
fn fuzz_mutated_pool_members_never_panic() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    small_workload(&mut v, 0);
    let mut nodes: Vec<super::format::TreePtr> = Vec::new();
    for t in super::fsck::tree_ids(&mut v.store).unwrap() {
        v.store
            .walk(t, &mut |b, n| {
                nodes.push(super::format::TreePtr::open(
                    b,
                    0,
                    n.level,
                    crate::format::registry::NODE_PLAIN,
                ));
                Ok(())
            })
            .unwrap();
    }
    let dev_root = v.store.root_of(DEVICE_TREE).unwrap().block;
    assert!(nodes.iter().any(|p| p.block == dev_root));
    let places: Vec<[u64; 2]> = nodes
        .iter()
        .map(|p| {
            [
                v.store.dev.place_on(0, p.block).unwrap(),
                v.store.dev.place_on(1, p.block).unwrap(),
            ]
        })
        .collect();
    let uuid = v.store.label.volume_uuid;
    let base = closed(v);
    // Generations as written, for structure-aware re-encoding.
    let info: Vec<super::format::TreePtr> = nodes
        .iter()
        .zip(&places)
        .map(|(p, pl)| {
            let mut b = [0u8; BLOCK_SIZE];
            base[0].read_block(pl[0], &mut b).unwrap();
            super::format::TreePtr::open(
                p.block,
                get_u64(&b, 40),
                p.level,
                crate::format::registry::NODE_PLAIN,
            )
        })
        .collect();
    let size = base[0].total_blocks();
    let iters: u32 = std::env::var("NXFS_POOL_FUZZ_ITERS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(1500);
    let seed: u64 = std::env::var("NXFS_FUZZ_SEED")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0x9001);
    let mut rng = super::tests::Rng(seed | 1);
    let (mut mounted, mut refused) = (0u32, 0u32);
    for iter in 0..iters {
        let mut imgs = base.clone();
        let m = rng.below(2) as usize;
        let pick = rng.below(10);
        // (member, physical block, kind: 0 node / 1 slot / 2 label, both)
        let (phys, kind, idx) = if pick < 6 {
            let i = rng.below(places.len() as u64) as usize;
            (places[i][m], 0, i)
        } else if pick < 9 {
            let s = rng.below(RING_SLOTS);
            (slot_blocks(size, s)[rng.below(2) as usize], 1, 0)
        } else {
            (label_blocks(size)[rng.below(3) as usize], 2, 0)
        };
        let both = kind == 0 && rng.below(4) == 0;
        let mut b = [0u8; BLOCK_SIZE];
        imgs[m].read_block(phys, &mut b).unwrap();
        let structural = kind == 0
            && rng.below(2) == 0
            && super::crash_tests::mutate_items(&mut b, &uuid, &mut rng, &info, size);
        if !structural {
            for _ in 0..1 + rng.below(4) {
                let pos = 8 + rng.below(BLOCK_SIZE as u64 - 16) as usize;
                b[pos] = match rng.below(3) {
                    0 => 0xff,
                    1 => 0,
                    _ => b[pos] ^ (1 << rng.below(8)),
                };
            }
            if kind == 0 {
                let c = crate::storage::crc32c(&b[8..]);
                b[4..8].copy_from_slice(&c.to_le_bytes());
            } else {
                let c = crate::storage::crc32c(&b[..BLOCK_SIZE - 4]);
                b[BLOCK_SIZE - 4..].copy_from_slice(&c.to_le_bytes());
            }
        }
        imgs[m].write_block(phys, &b).unwrap();
        if both {
            imgs[1 - m].write_block(places[idx][1 - m], &b).unwrap();
            let slots: Vec<u64> = (0..RING_SLOTS).flat_map(|s| slot_blocks(size, s)).collect();
            let mut pool = Mirror {
                members: &mut imgs,
                nodes: nodes.iter().map(|p| p.block).zip(places.clone()).collect(),
            };
            super::relink::relink(&mut pool, &slots);
        }
        let rw = iter % 2 == 0;
        let Ok(mut v) = Volume::mount_pool(imgs, !rw, T0) else {
            refused += 1;
            continue;
        };
        mounted += 1;
        let _ = v.check();
        super::crash_tests::exercise(&mut v);
        if rw
            && !v.store.is_read_only()
            && let Ok(root) = v.root()
        {
            if let Ok(f) = v.create(root, b"fz", 0o644) {
                let _ = v.write_at(f, 0, &[5u8; 9000]);
            }
            let _ = v.scrub();
            let _ = v.rebuild(u64::MAX);
            let _ = v.check();
        }
    }
    std::println!(
        "pool fuzz: {iters} mutated pools (seed {seed:#x}), mounted {mounted}, refused {refused}"
    );
    assert!(mounted > 0 && refused > 0);
}

/// Two members that are copies of each other, for `relink`: the nodes at their
/// places, any other block at the same place on both.
struct Mirror<'a> {
    members: &'a mut [MemoryDisk],
    nodes: std::collections::BTreeMap<u64, [u64; 2]>,
}

impl super::relink::Blocks for Mirror<'_> {
    fn get(&mut self, block: u64) -> Option<[u8; BLOCK_SIZE]> {
        let at = self.nodes.get(&block).map_or(block, |p| p[0]);
        super::relink::Blocks::get(&mut self.members[0], at)
    }
    fn set(&mut self, block: u64, b: &[u8; BLOCK_SIZE]) {
        let at = self.nodes.get(&block).copied().unwrap_or([block; 2]);
        for (m, at) in self.members.iter_mut().zip(at) {
            m.write_block(at, b).unwrap();
        }
    }
}

/// A header-valid node at physical block `p`: (self address, generation).
fn node_at(d: &MemoryDisk, p: u64) -> Option<(u64, u64)> {
    let mut b = [0u8; BLOCK_SIZE];
    d.read_block(p, &mut b).ok()?;
    let ok = b[0..4] == super::node::NODE_MAGIC
        && u32::from_le_bytes(b[4..8].try_into().unwrap()) == crate::storage::crc32c(&b[8..]);
    ok.then(|| {
        (
            u64::from_le_bytes(b[24..32].try_into().unwrap()),
            u64::from_le_bytes(b[40..48].try_into().unwrap()),
        )
    })
}

/// One mirror copy of a live node replaced by a
/// valid node of an older generation at the same address (what an older
/// use of the block leaves behind: right magic, checksum, address, volume
/// and owner). Scrub must count it bad and heal it from the current copy;
/// a second scrub finds nothing.
#[test]
fn scrub_heals_a_stale_mirror_node_copy() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    workload(&mut v);
    let root_node = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    let mut members = closed(v);
    let m1 = &mut members[1];
    let p = (0..m1.total_blocks())
        .find(|&p| node_at(m1, p).is_some_and(|(a, _)| a == root_node))
        .expect("member 1 holds a copy of the root node");
    let mut b = [0u8; BLOCK_SIZE];
    m1.read_block(p, &mut b).unwrap();
    let g = u64::from_le_bytes(b[40..48].try_into().unwrap());
    assert!(g > 1);
    b[40..48].copy_from_slice(&(g - 1).to_le_bytes());
    let crc = crate::storage::crc32c(&b[8..]);
    b[4..8].copy_from_slice(&crc.to_le_bytes());
    m1.write_block(p, &b).unwrap();
    let mut v = Volume::mount_pool(members, false, T0).unwrap();
    let s = v.scrub().unwrap();
    assert!(
        s.bad >= 1 && s.healed >= 1,
        "stale copy found and healed: {s:?}"
    );
    let s = v.scrub().unwrap();
    assert_eq!((s.bad, s.unrecoverable), (0, 0), "{s:?}");
    clean(&mut v);
}

/// A member whose labels are all destroyed counts
/// as missing; the two-member mirror still opens from the other member.
#[test]
fn a_member_with_no_valid_label_counts_as_missing() {
    let v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let mut members = closed(v);
    for b in label_blocks(8192) {
        members[0].write_block(b, &[0u8; BLOCK_SIZE]).unwrap();
    }
    let v = Volume::mount_pool(members, true, T0);
    assert_eq!(
        states(&v.unwrap()),
        [MemberState::Missing, MemberState::Online]
    );
}

/// When every copy of the newest commit's
/// device-tree root is damaged, the pool opens from the newest older
/// commit whose device tree reads, and the store settles on that history:
/// every file of that commit is readable and fsck is clean.
#[test]
fn pool_opens_from_an_older_commit_when_the_newest_device_tree_is_lost() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let d = &mut v;
    let root = d.root().unwrap();
    let f = d.create(root, b"while-away", 0o644).unwrap();
    d.write_at(f, 0, &[4u8; 30_000]).unwrap();
    v.sync().unwrap();
    let before = v.store.committed.device_tree;
    // The start of a move rewrites the device tree.
    while v.store.dev.moves.is_empty() {
        v.remove_member(2, 1).unwrap();
    }
    let dt = v.store.committed.device_tree;
    assert_ne!(dt, before, "the move rewrote the device tree");
    let mut members = closed(v);
    let mut hit = 0;
    for m in &mut members {
        for p in 0..m.total_blocks() {
            if node_at(m, p).is_some_and(|(a, g)| a == dt.block && g == dt.generation) {
                m.write_block(p, &[0u8; BLOCK_SIZE]).unwrap();
                hit += 1;
            }
        }
    }
    assert!(
        hit >= 2,
        "every copy of the device-tree root destroyed ({hit})"
    );
    let mut v =
        Volume::mount_pool(members, true, T0).unwrap_or_else(|e| panic!("pool refused: {e:?}"));
    assert!(v.store.committed.device_tree != dt);
    verify(&mut v, &files);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"while-away").unwrap();
    let mut b = vec![0u8; 30_000];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b == vec![4u8; 30_000]);
    clean_fallback(&mut v);
}

/// A member that fails every write while `fail` is set, but for the first
/// `through`.
#[derive(Clone)]
struct Faulty {
    inner: MemoryDisk,
    fail: Rc<core::cell::Cell<bool>>,
    through: u32,
}

impl BlockDevice for Faulty {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if self.fail.get() {
            self.through = self.through.checked_sub(1).ok_or(-5)?;
        }
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

/// The commit that ends a rebuild fails (members 0 and 1
/// refuse writes; the copy to member 2 succeeded). `rebuild` returns the
/// error, and no session goes on with a member of which no slot says so. Once the fault
/// is gone, the rebuild finishes (after a remount if the failed commit
/// requires one): fsck clean, files intact.
#[test]
fn failed_final_commit_of_a_rebuild_can_be_done_again() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let mut members = closed(v);
    let absent = members.pop().unwrap();
    let mut d = writable(members);
    let root = d.root().unwrap();
    let f = d.create(root, b"while-away", 0o644).unwrap();
    d.write_at(f, 0, &[6u8; 30_000]).unwrap();
    let mut members = closed(d);
    members.push(absent);
    let flags: Vec<Rc<core::cell::Cell<bool>>> = (0..3)
        .map(|_| Rc::new(core::cell::Cell::new(false)))
        .collect();
    let devs: Vec<Faulty> = members
        .into_iter()
        .zip(&flags)
        .map(|(m, fl)| Faulty {
            inner: m,
            fail: fl.clone(),
            through: 0,
        })
        .collect();
    let mut v = Volume::mount_pool(devs, false, T0).unwrap();
    assert_eq!(states(&v)[2], MemberState::Rebuilding);
    v.rebuild(1).unwrap(); // the cursor is committed
    flags[0].set(true);
    flags[1].set(true);
    let r = v.rebuild(u64::MAX);
    assert!(r.is_err(), "the final commit failed: {r:?}");
    // (Everything is on it. But the pool does not go on as if that were known.)
    assert!(v.store.needs_remount() || states(&v)[2] != MemberState::Online);
    flags[0].set(false);
    flags[1].set(false);
    let mut v = if v.store.needs_remount() {
        let back = v.into_devices();
        Volume::mount_pool(back, false, T0).unwrap()
    } else {
        v
    };
    rebuild(&mut v);
    assert!(all_online(&v));
    let away = |v: &mut Volume<Pool<Faulty>>| {
        let root = v.root().unwrap();
        let f = v.lookup(root, b"while-away").unwrap();
        let mut b = vec![0u8; 30_000];
        v.read_at(f, 0, &mut b).unwrap();
        assert!(b == vec![6u8; 30_000]);
    };
    verify(&mut v, &files);
    away(&mut v);
    clean(&mut v);
    let back = closed(v);
    let mut v = Volume::mount_pool(back, false, T0).unwrap();
    assert!(all_online(&v));
    verify(&mut v, &files);
    away(&mut v);
    clean(&mut v);
}

/// Every member's labels are intact but of a future
/// format version: "not supported", as for a single device.
#[test]
fn pool_of_a_future_format_is_not_supported() {
    let mut members = closed(pool(&[8192, 8192], PROFILE_MIRROR2));
    for m in &mut members {
        for b in label_blocks(8192) {
            let mut buf = [0u8; BLOCK_SIZE];
            m.read_block(b, &mut buf).unwrap();
            buf[8..10].copy_from_slice(&99u16.to_le_bytes());
            let crc = crate::storage::crc32c(&buf[..BLOCK_SIZE - 4]);
            buf[BLOCK_SIZE - 4..].copy_from_slice(&crc.to_le_bytes());
            m.write_block(b, &buf).unwrap();
        }
    }
    let r = Volume::mount_pool(members, true, T0).map(|_| ());
    assert_eq!(r.unwrap_err().plain(), NxfsError::NotSupported);
}

/// A degraded two-way mirror whose only surviving copy of
/// a live, non-root leaf is stale (a valid node of an older generation at
/// the same address). With no current copy to compare against, scrub must
/// still find it, against the parent pointer: bad and unrecoverable.
#[test]
fn degraded_mirror_scrub_finds_a_stale_leaf_copy() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let root = v.root().unwrap();
    for i in 0..120u32 {
        let f = v
            .create(root, alloc::format!("file-{i:04}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 300]).unwrap();
    }
    v.sync().unwrap();
    let sv_root = v.store.root_of(FIRST_SUBVOL).unwrap();
    let mut live = Vec::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |b, _| {
            live.push(b);
            Ok(())
        })
        .unwrap();
    assert!(
        sv_root.level >= 1,
        "the subvolume tree has leaves under its root"
    );
    let mut members = closed(v);
    // A live leaf of the subvolume on member 1 (not the root).
    let m1 = &mut members[1];
    let mut pick = None;
    for p in 0..m1.total_blocks() {
        let mut b = [0u8; BLOCK_SIZE];
        m1.read_block(p, &mut b).unwrap();
        if let Some((a, g)) = node_at(m1, p)
            && live.contains(&a)
            && a != sv_root.block
            && u64::from_le_bytes(b[32..40].try_into().unwrap()) == FIRST_SUBVOL
            && b[48] == 0
            && g > 1
        {
            pick = Some((p, b, g));
        }
    }
    let (p, mut b, g) = pick.expect("a subvolume leaf on member 1");
    b[40..48].copy_from_slice(&(g - 1).to_le_bytes());
    let crc = crate::storage::crc32c(&b[8..]);
    b[4..8].copy_from_slice(&crc.to_le_bytes());
    m1.write_block(p, &b).unwrap();
    let mut v = Volume::mount_pool(without(&members, 0), true, T0).unwrap();
    let s = v.scrub().unwrap();
    assert!(
        s.bad >= 1 && s.unrecoverable >= 1,
        "the stale only copy is found: {s:?}"
    );
}

/// The newest commit's device tree reads, but
/// does not fit the members. The pool shows the commit before, and the store mounts that
/// same commit, read-only, even when read-write is asked for. (Before, it mounted the
/// rejected commit read-write, and later commits carried the bad device tree forward
/// until the pool no longer opened.)
#[test]
fn pool_fallback_commit_is_the_mounted_commit_and_read_only() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    v.sync().unwrap();
    let good_gen = v.store.generation();
    let (_, c) = v.store.dev.chunks.last_key_value().unwrap();
    let (key, mut bad) = (c.key(), c.clone());
    bad.stripes[1].1 = 8192 - TAIL_BLOCKS;
    v.store.begin().unwrap();
    v.store.insert(DEVICE_TREE, key, &bad.encode()).unwrap();
    v.store.commit((2000, 0)).unwrap();
    assert!(v.store.generation() > good_gen);
    let mut v = Volume::mount_pool(v.into_devices(), false, T0).unwrap();
    assert_eq!(
        v.store.generation(),
        good_gen,
        "the commit the pool accepted"
    );
    assert!(v.is_read_only(), "an older-commit fallback is read-only");
    verify(&mut v, &files);
    let root = v.root().unwrap();
    assert_eq!(
        v.create(root, b"new", 0o644).map(|_| ()),
        Err(NxfsError::ReadOnly)
    );
    let mut v = Volume::mount_pool(v.into_devices(), true, T0).unwrap();
    verify(&mut v, &files);
}

/// On a pool: members refuse writes while a committed orphan
/// awaits mount-time reclamation, after they got the slot
/// again. The pool mounts read-write with the orphan pending; after the fault clears, reclamation finishes.
#[test]
fn pool_mount_time_reclamation_refused_does_not_fail_the_mount() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let root = v.root().unwrap();
    let f = v.create(root, b"orphan", 0o644).unwrap();
    v.write_at(f, 0, &[3u8; 40_000]).unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"orphan").unwrap();
    let members = v.into_devices(); // crash with the handle open
    let fail = Rc::new(core::cell::Cell::new(true));
    let devs: Vec<Faulty> = members
        .into_iter()
        .map(|m| {
            Faulty {
                inner: m,
                fail: fail.clone(),
                // Two copies of the slot.
                through: 2,
            }
        })
        .collect();
    let mut v =
        Volume::mount_pool(devs, false, T0).unwrap_or_else(|e| panic!("pool mount failed: {e:?}"));
    assert!(v.deferred_reclaim_errors >= 1);
    assert!(!v.is_read_only());
    let r = v.check();
    assert!(
        r.ok() && r.pending.iter().any(|p| p.contains("orphan")),
        "{:?}",
        r.pending
    );
    fail.set(false);
    v.reclaim(u64::MAX).unwrap();
    let r = v.check();
    assert!(r.ok() && r.pending.is_empty(), "{:?}", r.pending);
}

/// A member that zeroes discarded blocks and counts discard calls.
#[derive(Clone)]
struct ZeroOnDiscard {
    inner: MemoryDisk,
    calls: Rc<core::cell::Cell<u64>>,
}

impl BlockDevice for ZeroOnDiscard {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn discard(&mut self, start: u64, count: u64) -> core::result::Result<(), i32> {
        self.calls.set(self.calls.get() + 1);
        for b in start..start + count {
            self.inner.write_block(b, &[0u8; BLOCK_SIZE])?;
        }
        Ok(())
    }
}

/// On pools: freed blocks reach the members as discards (mirror
/// stripes; RAID-Z whole rows with their parity). Members zero what they
/// are told; every file, fsck and scrub stay clean, also after remount.
#[test]
fn pool_discards_reach_the_members_and_never_hit_live_blocks() {
    for (n, profile) in [(2usize, PROFILE_MIRROR2), (4, PROFILE_RAIDZ1)] {
        let calls = Rc::new(core::cell::Cell::new(0u64));
        let devs: Vec<ZeroOnDiscard> = (0..n)
            .map(|_| ZeroOnDiscard {
                inner: MemoryDisk::new(SIZE),
                calls: calls.clone(),
            })
            .collect();
        let mut v = pool_on(devs, profile);
        let root = v.root().unwrap();
        let mut want = Vec::new();
        for i in 0..10u8 {
            let f = v
                .create(root, alloc::format!("f{i}").as_bytes(), 0o644)
                .unwrap();
            let mut data = vec![i; 50_000];
            v.write_at(f, 0, &data).unwrap();
            v.write_at(f, 8192, &vec![i ^ 0x55; 20_000]).unwrap();
            data[8192..28_192].fill(i ^ 0x55);
            want.push((f, data));
        }
        v.unlink(root, b"f9").unwrap();
        want.pop();
        v.truncate(want[0].0, 3000).unwrap();
        want[0].1.truncate(3000);
        v.sync().unwrap();
        assert!(
            calls.get() > 0,
            "profile {profile}: members received discards"
        );
        let verify_all = |v: &mut Volume<Pool<ZeroOnDiscard>>| {
            let root = v.root().unwrap();
            for (i, (_, data)) in want.iter().enumerate() {
                let f = v.lookup(root, alloc::format!("f{i}").as_bytes()).unwrap();
                let mut b = vec![0u8; data.len()];
                v.read_at(f, 0, &mut b).unwrap();
                assert!(&b == data, "profile {profile}: f{i}");
            }
            let r = v.check();
            assert!(r.ok(), "{:#?}", r.problems);
            let s = v.scrub().unwrap();
            assert_eq!((s.bad, s.unrecoverable), (0, 0), "{s:?}");
        };
        verify_all(&mut v);
        let members = closed(v);
        let mut v = Volume::mount_pool(members, false, T0).unwrap();
        verify_all(&mut v);
    }
}

/// The uuid of the device that replaces member `i`.
fn new_member_uuid(i: u8) -> [u8; 16] {
    [0x70 + i; 16]
}

#[test]
fn replace_a_missing_mirror_member_with_a_new_device() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let members = closed(v);
    // The disk died.
    let mut v = writable(without(&members, 1));
    assert_eq!(states(&v)[1], MemberState::Missing);
    v.replace_member(1, MemoryDisk::new(8192), new_member_uuid(1))
        .unwrap();
    assert_eq!(states(&v)[1], MemberState::Rebuilding);
    rebuild(&mut v);
    assert!(v.take_replaced().is_empty(), "no old device to give back");
    assert!(all_online(&v));
    verify(&mut v, &files);
    clean(&mut v);
    // The new member now holds the copies the dead one held: the pool
    // reads every file without member 0, and then without member 2.
    for gone in [0usize, 2] {
        let mut m = closed(v);
        let keep = m.remove(gone);
        let mut d = Volume::mount_pool(m, false, T0).unwrap();
        verify(&mut d, &files);
        let mut m = closed(d);
        m.insert(gone, keep);
        v = Volume::mount_pool(m, false, T0).unwrap();
        rebuild(&mut v);
    }
    clean(&mut v);
}

#[test]
fn replace_a_healthy_member_with_a_larger_device() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let mut files = workload(&mut v);
    v.replace_member(0, MemoryDisk::new(9000), new_member_uuid(0))
        .unwrap();
    // Writes go on while the new member is rebuilt.
    files.extend(small_workload(&mut v, 7));
    let mut n = 0;
    while !v.rebuild(64).unwrap().done {
        n += 1;
        assert!(n < 10_000);
        assert!(v.take_replaced().is_empty(), "it is needed until then");
    }
    assert!(n > 1, "the rebuild ran in steps");
    let old = v.take_replaced().pop().expect("the old device comes back");
    assert_eq!(old.total_blocks(), 8192);
    verify(&mut v, &files);
    clean(&mut v);
    let members = closed(v);
    assert_eq!(members.len(), 3);
    assert_eq!(members[0].total_blocks(), 9000);
    // The old device put back is no member any more, also beside the new one.
    for m in [vec![old.clone()], vec![members[0].clone(), old]] {
        let new = m.len() > 1;
        let mut m = m;
        m.extend_from_slice(&members[1..]);
        let mut d = Volume::mount_pool(m, false, T0).unwrap();
        assert_eq!(states(&d).len(), 3);
        assert_eq!(states(&d)[0] == MemberState::Online, new);
        verify(&mut d, &files);
    }
    // The new device stands in for the other members.
    let mut d = Volume::mount_pool(without(&members, 1), false, T0).unwrap();
    verify(&mut d, &files);
    clean(&mut d);
}

#[test]
fn replace_is_refused_when_it_would_lose_data_or_cannot_fit() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    // One block too small for what is on the member.
    let ends = v.store.dev.chunks.values().flat_map(|c| {
        let on = c.stripes.iter().filter(|s| s.0 == 2);
        on.map(|s| s.1 + c.len).collect::<Vec<_>>()
    });
    let least = ends.max().unwrap() + TAIL_BLOCKS;
    assert_eq!(
        v.replace_member(2, MemoryDisk::new(least as usize - 1), new_member_uuid(2))
            .err(),
        Some(NxfsError::NoSpace)
    );
    assert_eq!(
        v.replace_member(3, MemoryDisk::new(8192), new_member_uuid(3))
            .err(),
        Some(NxfsError::Invalid)
    );
    assert!(all_online(&v));
    let members = closed(v);
    let mut v = writable(without(&members, 0));
    // With member 0 gone, member 1 holds the last copy of some chunks.
    assert_eq!(
        v.replace_member(1, MemoryDisk::new(8192), new_member_uuid(1))
            .err(),
        Some(NxfsError::Io)
    );
    assert_eq!(states(&v)[1], MemberState::Online);
    verify(&mut v, &files);
    let members = closed(v);
    let mut r = Volume::mount_pool(members, true, T0).unwrap();
    assert_eq!(
        r.replace_member(0, MemoryDisk::new(8192), new_member_uuid(0))
            .err(),
        Some(NxfsError::ReadOnly)
    );
}

#[test]
fn an_unlabelled_replacement_is_missing_and_the_replace_can_be_repeated() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let members = closed(v);
    let mut v = writable(without(&members, 2));
    v.replace_member(2, MemoryDisk::new(9000), new_member_uuid(2))
        .unwrap();
    let mut members = closed(v);
    // Its labels are lost.
    let mut new = members[2].clone();
    for b in label_blocks(9000) {
        new.write_block(b, &[0u8; BLOCK_SIZE]).unwrap();
    }
    members[2] = new.clone();
    let mut v = writable(members);
    assert_eq!(states(&v)[2], MemberState::Missing);
    verify(&mut v, &files);
    v.replace_member(2, new, new_member_uuid(3)).unwrap();
    rebuild(&mut v);
    assert!(all_online(&v));
    clean(&mut v);
    let m = closed(v);
    let mut d = Volume::mount_pool(without(&m, 0), false, T0).unwrap();
    verify(&mut d, &files);
}

/// Pools in which every data chunk has a stripe on every member: losing one
/// closes all of them to new allocations, and a mirror mounts read-only.
/// A replacement (after a mount with `degraded`) opens it again, for each member, and the pool is whole
/// afterwards.
#[test]
fn a_pool_with_no_spare_member_is_repaired_by_replace() {
    for (what, n, profile) in [
        ("mirror2", 2usize, PROFILE_MIRROR2),
        ("mirror3", 3, PROFILE_MIRROR3),
        ("raidz1", 3, PROFILE_RAIDZ1),
        ("raidz2", 4, PROFILE_RAIDZ2),
    ] {
        for gone in 0..n {
            let ctx = alloc::format!("{what}, member {gone}");
            let mut v = pool(&vec![SIZE; n], profile);
            let mut files = workload(&mut v);
            let mut meta = v.store.dev.chunks.values();
            let whole = meta.any(|c| {
                c.flags & CHUNK_METADATA != 0 && c.stripes.iter().all(|s| usize::from(s.0) != gone)
            });
            let members = without(&closed(v), gone);
            let r = Volume::mount_pool(members.clone(), false, T0).unwrap();
            // (The mirrored metadata of RAID-Z leaves members out.)
            assert!(!(whole && what.starts_with("mirror")), "{ctx}");
            assert_eq!(r.is_read_only(), !whole, "{ctx}");
            drop(r);
            let mut v = mount_degraded(members);
            let new = MemoryDisk::new(SIZE);
            v.replace_member(gone as u16, new, new_member_uuid(gone as u8))
                .unwrap_or_else(|e| panic!("{ctx}: replace {e:?}"));
            assert!(!v.is_read_only(), "{ctx}");
            assert_eq!(states(&v)[gone], MemberState::Rebuilding, "{ctx}");
            // Writable before the rebuild is done.
            files.extend(small_workload(&mut v, 1));
            v.sync().unwrap();
            verify(&mut v, &files);
            rebuild(&mut v);
            files.extend(small_workload(&mut v, 2));
            verify(&mut v, &files);
            sound(&mut v, &ctx);
            // The new member stands in for another one.
            let m = closed(v);
            assert_eq!(m.len(), n, "{ctx}");
            let mut d = Volume::mount_pool(without(&m, (gone + 1) % n), false, T0).unwrap();
            let away = |s: &&MemberState| **s != MemberState::Online;
            assert_eq!(states(&d).iter().filter(away).count(), 1, "{ctx}");
            verify(&mut d, &files);
        }
    }
}

/// A refused replacement writes nothing, neither to a member nor to the new device.
#[test]
fn a_refused_replace_changes_no_device() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    workload(&mut v);
    let before = closed(v).remove(0);
    let log = Rc::new(RefCell::new(Vec::new()));
    for (m, size, want) in [
        (1u16, 3000, NxfsError::NoSpace), // too small
        (2, 8192, NxfsError::Invalid),    // no such member
        (0, 8192, NxfsError::Io),         // the last copy
    ] {
        let mut taps = tap(&[before.clone(), MemoryDisk::new(size)], &log);
        let new = taps.pop().unwrap();
        let mut v = mount_degraded(taps);
        log.borrow_mut().clear();
        let r = v.replace_member(m, new, new_member_uuid(1));
        assert_eq!(r.err(), Some(want), "member {m}, {size} blocks");
        let wrote = log.borrow().iter().any(|e| matches!(e, Ev::W(..)));
        assert!(!wrote, "member {m}: something was written");
    }
}

/// With spare members the degraded pool stays writable, but only the chunks
/// without a stripe on the lost member take new blocks. Once those are full,
/// the replacement must still go through: it opens the others.
#[test]
fn a_full_degraded_pool_is_repaired_by_replace() {
    let mut with_spare = 0;
    for (what, n, profile) in [
        ("mirror2", 3usize, PROFILE_MIRROR2),
        ("mirror2", 4, PROFILE_MIRROR2),
        ("mirror3", 4, PROFILE_MIRROR3),
        ("raidz1", 4, PROFILE_RAIDZ1),
    ] {
        for gone in 0..n {
            let ctx = alloc::format!("{what} of {n}, member {gone}");
            let mut v = pool(&vec![6400; n], profile);
            let files = workload(&mut v);
            let members = without(&closed(v), gone);
            let mut v = mount(members.clone(), false);
            let spare = !v.is_read_only();
            if !spare {
                v = mount_degraded(members);
            }
            let root = v.root().unwrap();
            // Fill it with ever smaller files.
            let mut size = 4 << 20;
            let mut i = 0;
            while size >= BLOCK_SIZE {
                let name = alloc::format!("fill{i}");
                i += 1;
                let r = v
                    .create(root, name.as_bytes(), 0o644)
                    .and_then(|f| v.write_at(f, 0, &vec![i as u8; size]));
                match r.and_then(|_| v.sync()) {
                    Ok(()) => {}
                    Err(NxfsError::NoSpace) => size /= 2,
                    Err(e) => panic!("{ctx}: fill {e:?}"),
                }
            }
            // (The device tree alone needs little: a full chunk for it opens nothing.)
            let files_in = CHUNK_DATA | CHUNK_METADATA;
            let on_it = |c: &ChunkItem| c.stripes.iter().any(|s| s.0 == gone as u16);
            let mut chunks = v.pool().chunks.values();
            let opens = chunks.any(|c| c.flags & files_in != 0 && on_it(c));
            v.replace_member(
                gone as u16,
                MemoryDisk::new(6400),
                new_member_uuid(gone as u8),
            )
            .unwrap_or_else(|e| panic!("{ctx}: replace {e:?}"));
            rebuild(&mut v);
            verify(&mut v, &files);
            clean(&mut v);
            // The space of the reopened chunks is usable again. (With `degraded` they
            // were filled as well.)
            if spare && opens {
                with_spare += 1;
                let f = v.create(root, b"after", 0o644).unwrap();
                v.write_at(f, 0, &vec![9; 1 << 20]).unwrap();
                v.sync().unwrap();
            }
            let m = without(&closed(v), (gone + 1) % n);
            let mut d = Volume::mount_pool(m, false, T0).unwrap();
            verify(&mut d, &files);
        }
    }
    assert!(with_spare > 0);
}

/// Reserved space in a chunk with a stripe on the missing member can't be
/// written in place; the write takes new blocks instead of failing. Found by
/// writing into `fallocate`d files of a degraded mirror.
#[test]
fn preallocated_space_is_writable_on_a_degraded_mirror() {
    for gone in 0..3usize {
        let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
        let root = v.root().unwrap();
        const LEN: usize = 40 * BLOCK_SIZE;
        for i in 0..12 {
            let f = v
                .create(root, alloc::format!("p{i}").as_bytes(), 0o644)
                .unwrap();
            v.fallocate(f, 0, 0, LEN as u64).unwrap();
        }
        let members = without(&closed(v), gone);
        let mut v = writable(members);
        let root = v.root().unwrap();
        let mut want = Vec::new();
        for i in 0..12u8 {
            let f = v.lookup(root, alloc::format!("p{i}").as_bytes()).unwrap();
            let mut data = vec![0u8; LEN];
            // In the middle, over a block border, and the first block.
            for (at, len) in [(9 * BLOCK_SIZE + 100, 3 * BLOCK_SIZE), (0, 10)] {
                data[at..at + len].fill(i + 1);
                assert_eq!(
                    v.write_at(f, at as u64, &data[at..at + len]),
                    Ok(len),
                    "member {gone} missing, file {i}"
                );
            }
            want.push((f, data));
        }
        v.sync().unwrap();
        let mut b = vec![0u8; LEN];
        for (f, data) in &want {
            v.read_at(*f, 0, &mut b).unwrap();
            assert!(b == *data, "member {gone} missing");
        }
        clean(&mut v);
    }
}

/// A member that comes back behind takes writes at once. Until a row's parity
/// is written, the data block just put on it is the only copy, and it is
/// good: reading or rewriting a new file before the next commit works.
#[test]
fn new_files_are_readable_at_once_while_a_raidz_member_is_rebuilt() {
    for (n, profile) in [(3usize, PROFILE_RAIDZ1), (4, PROFILE_RAIDZ2)] {
        for away in 0..n {
            let ctx = alloc::format!("profile {profile}, member {away}");
            let mut v = pool(&vec![SIZE; n], profile);
            let mut files = small_workload(&mut v, 0);
            let mut members = closed(v);
            let kept = members.remove(away);
            let mut v = writable(members);
            let root = v.root().unwrap();
            v.mkdir(root, b"away", 0o755).unwrap();
            let mut members = closed(v);
            members.insert(away, kept);
            let mut v = Volume::mount_pool(members, false, T0).unwrap();
            assert_eq!(states(&v)[away], MemberState::Rebuilding, "{ctx}");
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 512,
            })
            .unwrap();
            let d = v.lookup(root, b"d").unwrap();
            for i in 0..30usize {
                let name = alloc::format!("n{i}").into_bytes();
                let f = v.create(d, &name, 0o644).unwrap();
                let mut data = vec![i as u8; 1 + (i % 5) * BLOCK_SIZE + 3000];
                assert_eq!(v.write_at(f, 0, &data), Ok(data.len()), "{ctx}: {i}");
                let mut b = vec![0u8; data.len()];
                assert_eq!(v.read_at(f, 0, &mut b), Ok(data.len()), "{ctx}: {i}");
                assert!(b == data, "{ctx}: {i}");
                // Reads the block back to change a part of it.
                data[5..7].fill(0xEE);
                assert_eq!(v.write_at(f, 5, b"\xEE\xEE"), Ok(2), "{ctx}: {i}");
                assert_eq!(v.read_at(f, 0, &mut b), Ok(data.len()), "{ctx}: {i}");
                assert!(b == data, "{ctx}: {i}");
                files.push((name, data));
            }
            v.sync().unwrap();
            verify(&mut v, &files);
            rebuild(&mut v);
            verify(&mut v, &files);
            sound(&mut v, &ctx);
            let m = without(&closed(v), (away + 1) % n);
            let mut d = Volume::mount_pool(m, false, T0).unwrap();
            verify(&mut d, &files);
        }
    }
}

/// The number of the member that `d` was made as.
fn number_of(d: &MemoryDisk) -> u16 {
    let mut b = [0u8; BLOCK_SIZE];
    d.read_block(16, &mut b).unwrap();
    Label::decode(&b, 16).unwrap().device_id
}

/// `d` in another size, as an image that was cut or made longer.
fn resized(d: &MemoryDisk, size: usize) -> MemoryDisk {
    let mut new = MemoryDisk::new(size);
    let mut b = [0u8; BLOCK_SIZE];
    for k in 0..d.total_blocks().min(size as u64) {
        d.read_block(k, &mut b).unwrap();
        new.write_block(k, &b).unwrap();
    }
    new
}

/// A member image that was cut does not make the whole pool unusable: it counts as
/// missing and is not written, and the pool goes on without it. One that was made longer
/// has all its places where they were (`format_blocks` of its label), and is used.
#[test]
fn a_member_that_was_cut_counts_as_missing() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = workload(&mut v);
    let members = closed(v);
    for i in 0..3 {
        for size in [500usize, 1024, 1100, 2000, 8000, 8191, 8193, 12000] {
            let ctx = alloc::format!("member {i} of {size}");
            let mut m = members.clone();
            m[i] = resized(&members[i], size);
            let mut v = Volume::mount_pool(m, false, T0).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            let mut want = vec![MemberState::Online; 3];
            if size < 8192 {
                want[i] = MemberState::Missing;
            }
            assert_eq!(states(&v), want, "{ctx}");
            verify(&mut v, &files);
            clean(&mut v);
            if size < 8192 {
                v = writable(closed(v));
            }
            small_workload(&mut v, 1);
            clean(&mut v);
            let mut m = closed(v);
            assert_eq!(m.len(), 3, "{ctx}: all are given back");
            if size > 8192 {
                continue;
            }
            let at = m.iter().position(|d| d.total_blocks() == size as u64);
            let (a, b) = (m.remove(at.unwrap()), resized(&members[i], size));
            let (mut x, mut y) = ([0u8; BLOCK_SIZE], [0u8; BLOCK_SIZE]);
            for k in 0..size as u64 {
                a.read_block(k, &mut x).unwrap();
                b.read_block(k, &mut y).unwrap();
                assert!(x == y, "{ctx}: block {k} was written");
            }
            // In its first size again, it is behind and is rebuilt.
            m.push(members[i].clone());
            let mut v = Volume::mount_pool(m, false, T0).unwrap();
            assert_eq!(states(&v)[i], MemberState::Rebuilding);
            rebuild(&mut v);
            sound(&mut v, &ctx);
        }
    }
}

/// Rebuild in small steps and stop one step before the end, as if interrupted; the
/// member devices back.
fn all_but_the_last_step(members: Vec<MemoryDisk>) -> Vec<MemoryDisk> {
    let mut v = Volume::mount_pool(members.clone(), false, T0).unwrap();
    let mut steps = 1;
    while !v.rebuild(8).unwrap().done {
        steps += 1;
    }
    assert!(steps > 5, "{steps} steps");
    let mut v = Volume::mount_pool(members, false, T0).unwrap();
    for _ in 1..steps {
        assert!(!v.rebuild(8).unwrap().done);
    }
    closed(v)
}

/// An interrupted replace leaves a cursor for the new device. If the old device is then
/// put back, it is no member any more: the pool goes on without both. The new one does
/// not go on at the cursor, if it missed writes meanwhile.
#[test]
fn a_replaced_device_that_is_put_back_is_no_member() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let mut files = workload(&mut v);
    for tag in 10..20 {
        files.extend(small_workload(&mut v, tag));
    }
    v.replace_member(0, MemoryDisk::new(8192), new_member_uuid(0))
        .unwrap();
    // Most of it is rebuilt, then the replace is interrupted.
    let mut devices = closed(v);
    assert_eq!(devices.len(), 4);
    let old = devices.pop().unwrap();
    let interrupted = all_but_the_last_step(devices);
    for writes in [false, true] {
        let mut members = interrupted.clone();
        let mut files = files.clone();
        let new = core::mem::replace(&mut members[0], old.clone());
        let mut v = writable(members);
        assert_eq!(states(&v)[0], MemberState::Missing);
        if writes {
            files.extend(small_workload(&mut v, 20));
        }
        verify(&mut v, &files);
        let mut members = closed(v);
        assert_eq!(members.len(), 3, "the old one is given back");
        members.push(new);
        let mut v = Volume::mount_pool(members, false, T0).unwrap();
        assert_eq!(states(&v)[0], MemberState::Rebuilding);
        if writes {
            assert_eq!(v.members()[0].cursor(), 0, "it begins again");
        }
        rebuild(&mut v);
        sound(&mut v, "rebuilt");
        let members = closed(v);
        for gone in [1usize, 2] {
            let mut d = Volume::mount_pool(without(&members, gone), false, T0).unwrap();
            verify(&mut d, &files);
        }
    }
}

/// While a new device is being rebuilt, another one takes its place, for a session with
/// writes or also for most of a rebuild. The first one is no member any more when it
/// returns, and what was rebuilt on it helps nobody. (POOLS 12, case 16.)
#[test]
fn two_new_devices_in_one_place_are_told_apart() {
    for (profile, n) in [(PROFILE_MIRROR2, 3usize), (PROFILE_RAIDZ1, 4)] {
        for writes in [false, true] {
            let mut v = pool(&vec![SIZE; n], profile);
            let mut files = workload(&mut v);
            for tag in 10..20 {
                files.extend(small_workload(&mut v, tag));
            }
            v.replace_member(0, MemoryDisk::new(SIZE), new_member_uuid(0))
                .unwrap();
            let mut m = all_but_the_last_step(closed(v));
            let first = m.remove(0);
            let mut v = writable(m);
            v.replace_member(0, MemoryDisk::new(SIZE), new_member_uuid(1))
                .unwrap();
            let mut m = if writes {
                for tag in 20..26 {
                    files.extend(small_workload(&mut v, tag));
                }
                closed(v)
            } else {
                all_but_the_last_step(closed(v))
            };
            let second = core::mem::replace(&mut m[0], first);
            let v = Volume::mount_pool(m, false, T0).unwrap();
            assert_eq!(states(&v)[0], MemberState::Missing);
            let mut m = closed(v);
            m.push(second);
            let mut v = Volume::mount_pool(m, false, T0).unwrap();
            assert_eq!(v.members()[0].uuid, new_member_uuid(1));
            rebuild(&mut v);
            sound(&mut v, "rebuilt");
            let mut m = closed(v);
            m.retain(|d| number_of(d) != 1);
            let mut d = Volume::mount_pool(m, false, T0).unwrap();
            verify(&mut d, &files);
        }
    }
}

/// Two power cuts in a row, each while a commit's slot is being written, on
/// a pool that lacks a member: a member that missed the first slot must not
/// count as behind after the second cut. The other one lacks blocks only it
/// holds, and the pool would not open. Found by the random histories below.
#[test]
fn two_cut_off_commits_leave_the_members_current() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    let files = small_workload(&mut v, 0);
    let mut base = closed(v);
    base.truncate(2);
    let session = |devs: &[MemoryDisk], name: &[u8]| {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut v = mount_degraded(tap(devs, &log));
        let root = v.root().unwrap();
        v.create(root, name, 0o644).unwrap();
        drop(v);
        log.borrow().clone()
    };
    let first = session(&base, b"one");
    let mut behind = 0;
    for k in 0..=first.len() {
        let cut = crash_members(&base, &first, k, false);
        if newest(&cut[0]) == newest(&cut[1]) {
            continue;
        }
        behind += 1;
        let second = session(&cut, b"two");
        for k2 in 0..=second.len() {
            for flushed_only in [false, true] {
                let m = crash_members(&cut, &second, k2, flushed_only);
                let mut v = Volume::mount_pool(m, false, T0)
                    .unwrap_or_else(|e| panic!("cut at {k}, then at {k2}: {e:?}"));
                assert_eq!(
                    states(&v)[..2],
                    [MemberState::Online; 2],
                    "cut at {k}, then at {k2}"
                );
                verify(&mut v, &files);
            }
        }
    }
    assert!(behind > 0, "no crash left one member a slot behind");
}

/// The member that holds the newest slot is cut before the next mount, and is not usable
/// any more. The pool must then be exactly what it is without that device, and not the
/// chunk map of its commit with the trees of the one before. Found by a review.
#[test]
fn a_pool_whose_newest_member_is_cut_opens_as_without_it() {
    for (n, profile) in [
        (3usize, PROFILE_MIRROR2),
        (4, PROFILE_MIRROR2),
        (4, PROFILE_RAIDZ1),
    ] {
        let mut v = pool(&vec![SIZE; n], profile);
        let files = small_workload(&mut v, 0);
        let base = closed(v);
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut v = Volume::mount_pool(tap(&base, &log), false, T0).unwrap();
        small_workload(&mut v, 1);
        drop(v);
        let log = log.borrow().clone();
        let mut newest_alone = 0;
        // Cut at each event, and the case that the members' caches make: all but member
        // 1 have the last slot. One case at a time: all of them together are gigabytes.
        let cut = |k: usize| crash_members(&base, &log, k, false);
        let mut skipped = cut(log.len());
        let last = newest(&skipped[0]);
        let mut before = (0..=log.len()).rev().map(cut);
        skipped[1] = before.find(|m| newest(&m[1]) == last - 1).unwrap()[1].clone();
        for (k, m) in (0..=log.len())
            .map(cut)
            .chain(core::iter::once(skipped))
            .enumerate()
        {
            let gens: Vec<u64> = m.iter().map(newest).collect();
            let top = (0..n).max_by_key(|&i| (gens[i], n - i)).unwrap();
            if gens.iter().all(|g| *g == gens[top]) {
                continue;
            }
            newest_alone += 1;
            let ctx = alloc::format!("{n} members, profile {profile}, event {k}, member {top}");
            let mut cut = m.clone();
            cut[top] = resized(&m[top], 8000);
            let want = Volume::mount_pool(without(&m, top), true, T0);
            let v = Volume::mount_pool(cut.clone(), true, T0);
            let (want, v) = match (want, v) {
                (Ok(want), Ok(v)) => (want, v),
                // (Another member has a slot of which only that one had the next.)
                (Err(a), Err(b)) => {
                    assert_eq!(alloc::format!("{a:?}"), alloc::format!("{b:?}"), "{ctx}");
                    continue;
                }
                (a, b) => panic!("{ctx}: {:?} {:?}", a.err(), b.err()),
            };
            assert_eq!(v.store.generation(), want.store.generation(), "{ctx}");
            assert_eq!(states(&v), states(&want), "{ctx}");
            assert_eq!(v.store.dev.chunks, want.store.dev.chunks, "{ctx}");
            let mut v = Volume::mount_pool(cut, false, T0).unwrap();
            verify(&mut v, &files);
            if !v.is_read_only() {
                let root = v.root().unwrap();
                v.mkdir(root, b"later", 0o755).unwrap();
            }
            clean(&mut v);
            // Back in its size it is behind, or the pool did not change.
            let mut m2 = closed(v);
            m2.retain(|d| d.total_blocks() == SIZE as u64);
            m2.push(m[top].clone());
            let mut v = Volume::mount_pool(m2, false, T0).unwrap();
            rebuild(&mut v);
            verify(&mut v, &files);
            sound(&mut v, &ctx);
        }
        assert!(newest_alone > 0, "{n} members, profile {profile}");
    }
}

/// The newest commit finished the rebuild of member 0, but its device tree is lost: the
/// pool shows the commit before it, or the next older one that can be read, with the
/// members as they were then. Found by a review.
#[test]
fn a_fallback_to_a_commit_in_a_rebuild_shows_that_commit() {
    for n in [2usize, 3] {
        let mut v = pool(&vec![SIZE; n], PROFILE_MIRROR2);
        let files = small_workload(&mut v, 0);
        let members = closed(v);
        let mut v = mount_degraded(without(&members, 0));
        v.replace_member(0, MemoryDisk::new(SIZE), new_member_uuid(0))
            .unwrap();
        rebuild(&mut v);
        // (A rebuild changes only slots. One more commit has a device tree of its own.)
        let before = v.store.committed;
        v.replace_member(0, MemoryDisk::new(SIZE), new_member_uuid(1))
            .unwrap();
        let lost = v.store.committed.device_tree;
        assert_ne!(lost, before.device_tree);
        let head = v.store.generation();
        let mut members = v.into_devices();
        for m in &mut members {
            for p in 0..m.total_blocks() {
                if node_at(m, p) == Some((lost.block, lost.generation)) {
                    m.write_block(p, &[0u8; BLOCK_SIZE]).unwrap();
                }
            }
        }
        // Also with that commit's slots damaged.
        for damaged in 0..4 {
            let ctx = alloc::format!("{n} members, {damaged} slots");
            let mut m = members.clone();
            for m in &mut m {
                for g in 0..damaged {
                    for b in slot_blocks(SIZE as u64, (before.generation - g) % RING_SLOTS) {
                        m.write_block(b, &[0u8; BLOCK_SIZE]).unwrap();
                    }
                }
            }
            let r = Volume::mount_pool(m, false, T0);
            let mut v = r.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            assert_eq!(v.store.generation(), before.generation - damaged, "{ctx}");
            assert!(v.is_read_only(), "{ctx}");
            assert_eq!(v.mounted_fallback(), Some(head), "{ctx}");
            verify(&mut v, &files);
            clean_fallback(&mut v);
        }
    }
}

/// Two members went different ways: member 0 has commits that the pool, which went on
/// without it, does not know. That is a question for the user. After its rebuild none of
/// its slots may be left: a later fallback could take one. Found by a review.
#[test]
fn a_rebuilt_member_has_no_slot_of_another_history() {
    let mut v = pool(&[8192, 8192, 8192], PROFILE_MIRROR2);
    small_workload(&mut v, 0);
    let base = closed(v);
    let commits = |m: Vec<MemoryDisk>, tag: u8, n: usize| {
        let mut v = writable(m);
        for i in 0..n as u8 {
            small_workload(&mut v, tag + i);
        }
        v.into_devices()
    };
    let away = commits(without(&base, 1), 10, 3);
    let mut m = commits(without(&base, 0), 20, 5);
    m.insert(0, away[0].clone());
    let r = Volume::mount_pool(m.clone(), false, T0);
    assert!(matches!(r.err(), Some(PoolError::UsedInParts(_))));
    let mut b = [0u8; BLOCK_SIZE];
    m[1].read_block(16, &mut b).unwrap();
    let part = Label::decode(&b, 16).unwrap().device_uuid;
    let o = super::pool::PoolOptions {
        part: Some(part),
        ..Default::default()
    };
    let mut v = Volume::mount_pool_with(m, T0, &MountOptions::default(), &o).unwrap();
    rebuild(&mut v);
    let m = v.into_devices();
    let slot = |d: &MemoryDisk, b: u64| {
        let mut buf = [0u8; BLOCK_SIZE];
        d.read_block(b, &mut buf).unwrap();
        let s = crate::format::slot::SlotRef::over(&buf[..]).unwrap();
        (s.generation() > 0).then(|| s.commit_id())
    };
    let mut held = 0;
    for b in (0..RING_SLOTS).flat_map(|i| slot_blocks(8192, i)) {
        if let Some(s) = slot(&m[0], b) {
            assert_eq!(Some(s), slot(&m[1], b), "block {b}");
            held += 1;
        }
    }
    assert!(held > 0);
    let v = Volume::mount_pool(m, false, T0).unwrap();
    assert!(all_online(&v));
}

/// A disk that refuses writes missed the last slot, and is replaced for
/// that. The replace must not begin by writing to it. Found by a review.
#[test]
fn a_member_that_refuses_writes_can_be_replaced() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = small_workload(&mut v, 0);
    let base = closed(v);
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut v = Volume::mount_pool(tap(&base, &log), false, T0).unwrap();
    small_workload(&mut v, 1);
    drop(v);
    let log = log.borrow().clone();
    let mut tried = 0;
    for k in 0..=log.len() {
        let m = crash_members(&base, &log, k, false);
        if newest(&m[1]) >= newest(&m[0]) {
            continue;
        }
        tried += 1;
        let device = |inner: MemoryDisk, refuse: bool| Faulty {
            inner,
            fail: Rc::new(core::cell::Cell::new(refuse)),
            through: 0,
        };
        let devs = vec![device(m[0].clone(), false), device(m[1].clone(), true)];
        // It can still be mounted and read.
        let mut v = Volume::mount_pool(devs, false, T0).unwrap();
        verify(&mut v, &files);
        assert_eq!(states(&v), [MemberState::Online, MemberState::Missing]);
        v.replace_member(1, device(MemoryDisk::new(8192), false), new_member_uuid(1))
            .unwrap_or_else(|e| panic!("event {k}: {e:?}"));
        rebuild(&mut v);
        verify(&mut v, &files);
        sound(&mut v, "replaced");
    }
    assert!(tried > 0);
}

/// Two members are lost, as many as the profile stands: both are replaced, one after the
/// other, before anything is rebuilt.
#[test]
fn two_lost_members_are_replaced_together() {
    for (what, n, profile) in [
        ("mirror3", 3usize, PROFILE_MIRROR3),
        ("raidz2", 4, PROFILE_RAIDZ2),
        ("raidz2", 5, PROFILE_RAIDZ2),
    ] {
        for (a, b) in (0..n).flat_map(|b| (0..b).map(move |a| (a, b))) {
            let ctx = alloc::format!("{what} of {n}, members {a} and {b}");
            let mut v = pool(&vec![SIZE; n], profile);
            let files = workload(&mut v);
            let members = closed(v);
            let mut v = mount_degraded(without(&without(&members, b), a));
            for m in [a, b] {
                v.replace_member(m as u16, MemoryDisk::new(SIZE), new_member_uuid(m as u8))
                    .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            }
            rebuild(&mut v);
            sound(&mut v, &ctx);
            // The two new ones carry the pool.
            let m = closed(v);
            let mut others = (0..n).filter(|&i| i != a && i != b);
            let (x, y) = (others.next().unwrap(), others.next());
            let m = match y {
                Some(y) => without(&without(&m, y), x),
                None => without(&m, x),
            };
            let mut d = Volume::mount_pool(m, false, T0).unwrap();
            verify(&mut d, &files);
        }
    }
}

/// A power cut can leave a commit's slot on one member only. If the pool then
/// runs without that member, it commits the same generation again with other
/// contents. The member that comes back holds a slot of the pool's own
/// generation, but of the abandoned commit: it must be rebuilt, whichever
/// member it is, and nothing the pool committed may be lost (found by the
/// long pool fault matrix).
#[test]
fn a_member_with_an_abandoned_commit_of_the_same_generation_is_behind() {
    for (what, sizes, profile) in [
        ("mirror2", &[8192usize; 4][..], PROFILE_MIRROR2),
        ("raidz1", &[8192; 4], PROFILE_RAIDZ1),
        ("raidz2", &[8192; 5], PROFILE_RAIDZ2),
    ] {
        let mut writable = 0;
        for away in 0..sizes.len() {
            for change in [true, false] {
                let what = alloc::format!("{what} away={away} change={change}");
                let mut v = pool(sizes, profile);
                workload(&mut v);
                v.sync().unwrap();
                let base = v.into_devices();
                let mount = |d: Vec<MemoryDisk>| {
                    Volume::mount_pool(d, false, T0).unwrap_or_else(|e| panic!("{what}: {e:?}"))
                };

                // The abandoned commit; only member `away` keeps its slot.
                let mut v = mount(base.clone());
                let root = v.root().unwrap();
                let f = v.create(root, b"abandoned", 0o644).unwrap();
                let abandoned = v.store.generation();
                let _ = f;
                let kept = v.into_devices().swap_remove(away);

                // The pool goes on without it, up to the same generation.
                let mut v = mount(without(&base, away));
                if v.is_read_only() {
                    continue; // too few members left to commit without it
                }
                writable += 1;
                let root = v.root().unwrap();
                if change {
                    v.create(root, b"committed", 0o644).unwrap();
                    // (The fence has the generation of the abandoned one. A commit for a
                    // new chunk of the device tree can come before this one.)
                    let more = v.store.generation() - abandoned;
                    assert!(more == 1 || more == 2, "{what}: {more}");
                }
                let dev = if change {
                    v.into_dev()
                } else {
                    v.unmount().unwrap() // only the clean flag
                };
                let mut back = dev.into_devices();
                back.push(kept);

                let mut v = mount(back);
                let states = states(&v);
                assert_eq!(states[away], MemberState::Rebuilding, "{what}: {states:?}");
                let root = v.root().unwrap();
                if change {
                    v.lookup(root, b"committed")
                        .unwrap_or_else(|e| panic!("{what}: committed file lost: {e:?}"));
                    assert_eq!(
                        v.lookup(root, b"abandoned").err(),
                        Some(NxfsError::NotFound),
                        "{what}"
                    );
                }
                rebuild(&mut v);
                assert!(all_online(&v), "{what}");
                sound(&mut v, &what);
                // The rebuilt member stays current.
                assert!(all_online(&mount(closed(v))), "{what}");
            }
        }
        assert!(writable >= 2, "{what}: {writable}");
    }
}

/// Reads of the blocks in `bad` fail.
struct Unreadable(MemoryDisk, Vec<u64>);

impl BlockDevice for Unreadable {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if self.1.contains(&b) {
            return Err(-5);
        }
        self.0.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.0.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.0.total_blocks()
    }
}

/// A block without a checksum whose copies cannot be read, or are not the same, is
/// counted: nothing says which one is right, or that one is missing. That its checksum is
/// lost, if a file has data in it, is for `check`.
#[test]
fn scrub_counts_unreadable_blocks_without_a_checksum() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let root = v.root().unwrap();
    let f = v.create(root, b"data", 0o644).unwrap();
    v.write_at(f, 0, &[5; BLOCK_SIZE]).unwrap();
    let p = v.create(root, b"prealloc", 0o644).unwrap();
    v.fallocate(p, 0, 0, BLOCK_SIZE as u64).unwrap();
    let at = |v: &mut Volume<Pool<MemoryDisk>>, r: InodeRef| {
        let k = Key::new(r.ino, T_EXTENT_DATA, 0);
        let (_, item) = v.store.seek_ge(FIRST_SUBVOL, &k).unwrap().unwrap();
        FileExtent::decode(&item).unwrap().disk_start
    };
    let (data, empty) = (at(&mut v, f), at(&mut v, p));
    v.store.begin().unwrap();
    v.store.csum_clear(data, 1).unwrap();
    v.store.commit((2000, 0)).unwrap();
    let places = |b: u64| [0, 1].map(|m| v.store.dev.place_on(m, b).unwrap());
    let (data, empty) = (places(data), places(empty));
    let members = v.into_devices();
    // (blocks that cannot be read, on both members or on one) -> counts
    for (of, both, want) in [
        (data, true, (0, 0, 1)),
        (empty, true, (0, 0, 1)),
        // It gets what the other one has.
        (data, false, (1, 0, 0)),
        (empty, false, (1, 0, 0)),
    ] {
        let devs = members
            .iter()
            .enumerate()
            .map(|(m, d)| {
                let bad = if both || m == 0 { vec![of[m]] } else { vec![] };
                Unreadable(d.clone(), bad)
            })
            .collect();
        let mut v = Volume::mount_pool(devs, false, T0).unwrap();
        let r = v.scrub().unwrap();
        assert!(!r.read_only);
        assert_eq!(
            (r.bad, r.unrecoverable, r.unverifiable_mismatch),
            want,
            "both {both}: {r:?}"
        );
    }
}

/// What a power cut leaves in the rings of a pool is no finding: a member one slot
/// behind, or with one copy of the newest slot. Two good copies on one member that differ
/// are: nobody knows which one is right, so the member counts as missing (POOLS 5, step 1).
#[test]
fn fsck_of_a_pool_tells_slot_damage_from_a_power_cut() {
    let mut v = pool(&[8192, 8192], PROFILE_MIRROR2);
    let files = small_workload(&mut v, 0);
    let generation = v.store.generation();
    let members = v.into_devices();
    let ring = slot_blocks(8192, generation % RING_SLOTS);
    for m in 0..2 {
        for behind in [&ring[..], &ring[..1], &ring[1..]] {
            let mut d = members.clone();
            for &b in behind {
                // (As it was before: nothing, in so short a history.)
                d[m].write_block(b, &[0; BLOCK_SIZE]).unwrap();
            }
            for ro in [true, false] {
                let mut v = Volume::mount_pool(d.clone(), ro, T0).unwrap();
                assert_eq!(states(&v), [MemberState::Online; 2]);
                clean(&mut v);
                verify(&mut v, &files);
            }
        }
        let mut d = members.clone();
        let mut other = [0; BLOCK_SIZE];
        d[m].read_block(ring[1], &mut other).unwrap();
        let flags = get_u32(&other, 12);
        put_u32(&mut other, 12, flags ^ super::store::SLOT_CLEAN);
        crate::format::slot::seal_slot(&mut other);
        d[m].write_block(ring[1], &other).unwrap();
        let mut v = Volume::mount_pool(d, true, T0).unwrap();
        assert_eq!(states(&v)[m], MemberState::Missing);
        verify(&mut v, &files);
    }
}
