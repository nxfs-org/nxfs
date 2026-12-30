// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a mount finds is not always durable, or not all there: slots and labels
//! that are in a cache only, that cannot be read, or that are torn. And parity that
//! cannot be read.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::format::*;
use super::fs::*;
use super::pool::{MemberState, Pool};
use super::pool_test_help::*;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const T0: (u64, u32) = (1000, 0);
const FLUSH: u64 = u64::MAX;

#[derive(Default)]
pub(super) struct Faults {
    /// Sectors that cannot be read until they are written.
    pub(super) bad: BTreeSet<u64>,
    /// Sectors that cannot be read once.
    once: BTreeSet<u64>,
    /// This flush from now on fails (1: the next one).
    fail_flush: u32,
    /// With this error (0: 5).
    flush_error: i32,
    /// Sectors that take nothing: a write is accepted, and the next flush fails, once.
    pub(super) broken: BTreeSet<u64>,
    /// The next write to this block is torn: its last 512 bytes stay old.
    tear: Option<u64>,
    dirty: BTreeSet<u64>,
    /// The blocks written, in order, and `FLUSH`.
    log: Vec<u64>,
}

/// A disk whose reads come from a cache, as those of a page cache or of a
/// drive's write cache do.
#[derive(Clone)]
pub(super) struct Disk {
    pub(super) cache: Rc<RefCell<MemoryDisk>>,
    durable: Rc<RefCell<MemoryDisk>>,
    pub(super) faults: Rc<RefCell<Faults>>,
}

impl Disk {
    pub(super) fn new(blocks: usize) -> Self {
        Self::over(MemoryDisk::new(blocks))
    }

    pub(super) fn over(disk: MemoryDisk) -> Self {
        Self {
            cache: Rc::new(RefCell::new(disk.clone())),
            durable: Rc::new(RefCell::new(disk)),
            faults: Rc::default(),
        }
    }

    /// Another disk with what is durable on this one.
    fn after_power_cut(&self) -> Self {
        let d = self.durable.borrow().clone();
        Self {
            cache: Rc::new(RefCell::new(d.clone())),
            durable: Rc::new(RefCell::new(d)),
            faults: Rc::default(),
        }
    }
}

impl BlockDevice for Disk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        let mut f = self.faults.borrow_mut();
        if f.bad.contains(&b) || f.once.remove(&b) {
            return Err(5);
        }
        drop(f);
        self.cache.borrow().read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        let mut f = self.faults.borrow_mut();
        f.bad.remove(&b);
        f.dirty.insert(b);
        f.log.push(b);
        if f.tear == Some(b) {
            let mut torn = [0u8; BLOCK_SIZE];
            self.durable.borrow().read_block(b, &mut torn)?;
            torn[..BLOCK_SIZE - 512].copy_from_slice(&buf[..BLOCK_SIZE - 512]);
            self.durable.borrow_mut().write_block(b, &torn)?;
        }
        self.cache.borrow_mut().write_block(b, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.cache.borrow().total_blocks()
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        let mut f = self.faults.borrow_mut();
        f.log.push(FLUSH);
        let dirty = core::mem::take(&mut f.dirty);
        if f.fail_flush > 0 {
            f.fail_flush -= 1;
            if f.fail_flush == 0 {
                // As Linux does it: the pages stay in the cache, as clean ones.
                return Err(if f.flush_error == 0 { 5 } else { f.flush_error });
            }
        }
        let mut r = Ok(());
        for b in dirty {
            if f.broken.contains(&b) {
                r = Err(5);
                continue;
            }
            let mut buf = [0u8; BLOCK_SIZE];
            self.cache.borrow().read_block(b, &mut buf)?;
            self.durable.borrow_mut().write_block(b, &buf)?;
        }
        r
    }
}

type PoolVol = Volume<Pool<Disk>>;

fn pool(profile: u8, n: usize) -> (Vec<Disk>, PoolVol) {
    let disks: Vec<Disk> = (0..n).map(|_| Disk::new(SIZE)).collect();
    let v = pool_on(disks.clone(), profile);
    (disks, v)
}

/// Where each member has the slot of commit `generation`.
fn slot_at(generation: u64) -> [u64; 2] {
    slot_blocks(SIZE as u64, generation % RING_SLOTS)
}

pub(super) fn save<D: BlockDevice>(v: &mut Volume<D>, name: &str, data: &[u8]) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    assert_eq!(v.write_at(f, 0, data).unwrap(), data.len());
    f
}

pub(super) fn load<D: BlockDevice>(v: &mut Volume<D>, name: &str, len: usize) -> Result<Vec<u8>> {
    let root = v.root()?;
    let f = v.lookup(root, name.as_bytes())?;
    let mut b = vec![0u8; len];
    let n = v.read_at(f, 0, &mut b)?;
    b.truncate(n);
    Ok(b)
}

/// The blocks that hold the data of `f`.
fn data_blocks<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Vec<u64> {
    let maps = v.extent_maps();
    let mine = maps.data_extents.iter().filter(
        |(_, (_, br))| matches!(br, super::store::BackRef::Data { ino, .. } if *ino == f.ino),
    );
    mine.flat_map(|(&s, &(l, _))| s..s + l).collect()
}

/// `fsync` says ok on a volume that was mounted from a slot which is only in the
/// cache: its flush had failed.
#[test]
fn fsync_after_a_remount_covers_the_slot_that_was_mounted() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    save(&mut v, "old", b"old");
    v.sync().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let f = save(&mut v, "new", b"new");
    // Nodes and data are flushed; the slot is not.
    disk.faults.borrow_mut().fail_flush = 2;
    assert!(v.fsync(f).is_err());
    drop(v);
    // The way out that the documents give: mount again.
    let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"new").unwrap();
    v.fsync(f).expect("fsync");
    let mut v = Volume::mount(disk.after_power_cut(), false, T0).unwrap();
    assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()), "fsync said ok");
}

/// The state after a daemon was killed between the write of the slot and its
/// flush: the newest slot of `disks` is in their caches only.
fn slot_in_cache_only(disks: &[Disk], total: u64, generation: u64, old: &[Vec<[u8; BLOCK]>]) {
    for (d, old) in disks.iter().zip(old) {
        for (b, was) in slot_blocks(total, generation % RING_SLOTS).iter().zip(old) {
            d.durable.borrow_mut().write_block(*b, was).unwrap();
            d.faults.borrow_mut().dirty.insert(*b);
        }
    }
}

/// What `disks` have in the ring's place for `generation`.
fn slot_of(disks: &[Disk], total: u64, generation: u64) -> Vec<Vec<[u8; BLOCK]>> {
    let read = |d: &Disk, b| {
        let mut buf = [0u8; BLOCK];
        d.read_block(b, &mut buf).unwrap();
        buf
    };
    disks
        .iter()
        .map(|d| {
            slot_blocks(total, generation % RING_SLOTS)
                .map(|b| read(d, b))
                .to_vec()
        })
        .collect()
}

/// The same without any error: the daemon was killed after the slot was written
/// and before it was flushed.
#[test]
fn fsync_after_a_killed_daemon_covers_the_slot_that_was_mounted() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    save(&mut v, "old", b"old");
    v.sync().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let (total, next) = (v.store.committed.total_blocks, v.store.generation() + 1);
    let old = slot_of(core::slice::from_ref(&disk), total, next);
    save(&mut v, "new", b"new");
    v.commit_batch().unwrap();
    assert_eq!(v.store.generation(), next);
    drop(v);
    slot_in_cache_only(core::slice::from_ref(&disk), total, next, &old);
    let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"new").unwrap();
    v.fsync(f).expect("fsync");
    let mut v = Volume::mount(disk.after_power_cut(), false, T0).unwrap();
    assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()), "fsync said ok");
}

/// The same in a mirror.
#[test]
fn fsync_after_a_killed_daemon_covers_the_slot_of_a_pool() {
    let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
    save(&mut v, "old", b"old");
    v.sync().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let next = v.store.generation() + 1;
    let old = slot_of(&disks, SIZE as u64, next);
    save(&mut v, "new", b"new");
    v.commit_batch().unwrap();
    assert_eq!(v.store.generation(), next);
    drop(v);
    slot_in_cache_only(&disks, SIZE as u64, next, &old);
    let mut v = mount(disks.clone(), false);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"new").unwrap();
    v.fsync(f).expect("fsync");
    let after = disks.iter().map(Disk::after_power_cut).collect();
    let mut v = mount(after, false);
    assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()), "fsync said ok");
}

/// The slot is in the cache only and cannot be written again: `fsync` must not say
/// that what it holds is durable.
#[test]
fn fsync_after_a_failed_renewal_does_not_say_ok() {
    // The flush of what is in the cache; then one for each copy of the slot. If one of
    // them fails, the next slot does it.
    for flush in 1..4 {
        let disk = Disk::new(4096);
        let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
        save(&mut v, "old", b"old");
        v.sync().unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 1000,
        })
        .unwrap();
        let (total, next) = (v.store.committed.total_blocks, v.store.generation() + 1);
        let old = slot_of(core::slice::from_ref(&disk), total, next);
        save(&mut v, "new", b"new");
        v.commit_batch().unwrap();
        drop(v);
        slot_in_cache_only(core::slice::from_ref(&disk), total, next, &old);
        disk.faults.borrow_mut().fail_flush = flush;
        let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
        assert_eq!(v.is_read_only(), flush == 1, "flush {flush}");
        assert_eq!(v.needs_remount(), flush == 1, "flush {flush}");
        assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()), "reads go on");
        let root = v.root().unwrap();
        let f = v.lookup(root, b"new").unwrap();
        if flush > 1 {
            v.fsync(f).unwrap();
            assert_eq!(v.store.generation(), next + 1);
            let mut v = Volume::mount(disk.after_power_cut(), false, T0).unwrap();
            assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()));
            assert_eq!(v.store.generation(), next + 1);
            continue;
        }
        assert_eq!(v.fsync(f), Err(NxfsError::Io));
        assert_eq!(v.sync(), Err(NxfsError::Io));
        drop(v);
        // The next mount writes it again, and then it is true.
        let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
        let root = v.root().unwrap();
        let f = v.lookup(root, b"new").unwrap();
        v.fsync(f).unwrap();
        let mut v = Volume::mount(disk.after_power_cut(), false, T0).unwrap();
        assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()));
    }
}

/// The same in a mirror of which no member can be written.
#[test]
fn fsync_after_a_failed_renewal_of_a_pool_does_not_say_ok() {
    // The flush of what is in the cache; then one for each copy of the slot. If one of
    // them fails, the next slot does it.
    for flush in 1..4 {
        let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        drop(v);
        for d in &disks {
            d.faults.borrow_mut().fail_flush = flush;
        }
        let mut v = mount(disks.clone(), false);
        assert_eq!(v.is_read_only(), flush == 1, "flush {flush}");
        assert_eq!(v.needs_remount(), flush == 1, "flush {flush}");
        assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
        assert_eq!(v.sync().is_ok(), flush > 1);
        drop(v);
        let mut v = mount(disks.clone(), false);
        v.sync().unwrap();
    }
}

/// One copy of the newest slot is damaged. It is written before the good one: a
/// power cut can leave the sector unreadable that is being written.
#[test]
fn the_damaged_slot_copy_is_written_before_the_good_one() {
    for damaged in 0..2 {
        let disk = Disk::new(4096);
        let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        let at = slot_blocks(4096, v.store.generation() % RING_SLOTS);
        drop(v);
        for d in [&disk.cache, &disk.durable] {
            let bad = [0xa5; BLOCK];
            d.borrow_mut().write_block(at[damaged], &bad).unwrap();
        }
        disk.faults.borrow_mut().log.clear();
        let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
        assert!(v.check().ok());
        let log = disk.faults.borrow().log.clone();
        let first = log.iter().find(|b| at.contains(b));
        assert_eq!(first, Some(&at[damaged]), "writes: {log:?}");
    }
}

/// The same for each member of a mirror.
#[test]
fn the_damaged_slot_copy_of_a_member_is_written_before_the_good_one() {
    for damaged in [[0, 0], [0, 1], [1, 0], [1, 1]] {
        let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        let at = slot_at(v.store.generation());
        drop(v);
        for (m, d) in disks.iter().enumerate() {
            let bad = [0xa5; BLOCK];
            let b = at[damaged[m]];
            d.cache.borrow_mut().write_block(b, &bad).unwrap();
            d.durable.borrow_mut().write_block(b, &bad).unwrap();
            d.faults.borrow_mut().log.clear();
        }
        let mut v = mount(disks.clone(), false);
        assert!(v.check().ok());
        for (m, d) in disks.iter().enumerate() {
            let log = d.faults.borrow().log.clone();
            let first = log.iter().find(|b| at.contains(b));
            assert_eq!(first, Some(&at[damaged[m]]), "member {m}: {log:?}");
            assert!(one_after_the_other(&log, at), "member {m}: {log:?}");
        }
    }
}

/// Both copies of the newest slot cannot be read for a moment (a bus reset): what
/// was synced must not be given up for the commit before.
#[test]
fn an_unreadable_newest_slot_does_not_roll_the_volume_back() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    save(&mut v, "old", b"old");
    v.sync().unwrap();
    let f = save(&mut v, "new", b"new");
    v.fsync(f).unwrap();
    let newest = slot_blocks(disk.total_blocks(), v.store.generation() % RING_SLOTS);
    drop(v);
    disk.faults.borrow_mut().bad.extend(newest);
    if let Ok(mut v) = Volume::mount(disk.clone(), false, T0)
        && !v.is_read_only()
    {
        save(&mut v, "more", b"more");
        v.sync().unwrap();
    }
    disk.faults.borrow_mut().bad.clear();
    let mut v = Volume::mount(disk, false, T0).unwrap();
    assert_eq!(load(&mut v, "new", 3), Ok(b"new".to_vec()), "it was synced");
}

/// fsck has to name a commit slot copy that cannot be read, as it does for a label.
#[test]
fn fsck_reports_a_slot_copy_that_cannot_be_read() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    save(&mut v, "a", b"a");
    v.sync().unwrap();
    let newest = slot_blocks(disk.total_blocks(), v.store.generation() % RING_SLOTS);
    disk.faults.borrow_mut().bad.insert(newest[1]);
    let r = v.check();
    assert!(!r.ok() || !r.notes.is_empty(), "{r:?}");
}

/// A volume smaller than its device, and power lost while the first receive
/// writes the labels: the primary label is torn, the backup is whole.
#[test]
fn a_label_that_is_written_again_and_torn_leaves_a_volume_that_mounts() {
    for extra in [0, 1000] {
        let disk = Disk::new(4096);
        let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        // The device is larger than the volume (an enlarged partition).
        let mut large = MemoryDisk::new(4096 + extra);
        for b in 0..4096 {
            let mut buf = [0u8; BLOCK_SIZE];
            disk.durable.borrow().read_block(b, &mut buf).unwrap();
            large.write_block(b, &buf).unwrap();
        }
        let disk = Disk {
            cache: Rc::new(RefCell::new(large.clone())),
            durable: Rc::new(RefCell::new(large)),
            faults: Rc::default(),
        };
        for place in super::format::label_blocks(4096) {
            // Power is lost before one of the flushes of a mount.
            for flush in 1..8 {
                let disk = disk.after_power_cut();
                for d in [&disk.cache, &disk.durable] {
                    d.borrow_mut().write_block(place, &[7; BLOCK]).unwrap();
                }
                disk.faults.borrow_mut().tear = Some(place);
                disk.faults.borrow_mut().fail_flush = flush;
                let _ = Volume::mount(disk.clone(), false, T0);
                let v = Volume::mount(disk.after_power_cut(), false, T0);
                let mut v = v.unwrap_or_else(|e| panic!("{extra} blocks more: {e:?}"));
                assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
                assert!(v.check().ok(), "the label is not mended");
            }
        }
    }
}

/// A parity sector that cannot be read is not a clean one: the scrub has to
/// count it and write it again, or the next lost disk takes the data with it.
#[test]
fn scrub_restores_a_parity_that_cannot_be_read() {
    let (disks, mut v) = pool(PROFILE_RAIDZ1, 3);
    let data = vec![9u8; BLOCK];
    let f = save(&mut v, "a", &data);
    v.sync().unwrap();
    let b = data_blocks(&mut v, f)[0];
    let (pm, at) = parity_place(&v, b, 0);
    disks[pm].faults.borrow_mut().bad.insert(at);
    let first = v.scrub().unwrap();
    let second = v.scrub().unwrap();
    let dm = places(&v, b)[0].0;
    drop(v);
    // The disk with the data dies.
    let mut v = mount(without(&disks, dm), true);
    assert_eq!(
        load(&mut v, "a", BLOCK),
        Ok(data),
        "scrubs before: {first:?}, {second:?}"
    );
}

/// raidz2: one parity is wrong, the other cannot be read.
#[test]
fn scrub_restores_a_wrong_parity_beside_an_unreadable_one() {
    let (mut disks, mut v) = pool(PROFILE_RAIDZ2, 4);
    let data = vec![9u8; BLOCK];
    let f = save(&mut v, "a", &data);
    v.sync().unwrap();
    let b = data_blocks(&mut v, f)[0];
    let (pm, at) = parity_place(&v, b, 0);
    disks[pm].write_block(at, &[0x55; BLOCK]).unwrap();
    disks[pm].flush().unwrap();
    let (qm, at) = parity_place(&v, b, 1);
    disks[qm].faults.borrow_mut().bad.insert(at);
    let first = v.scrub().unwrap();
    let dm = places(&v, b)[0].0;
    drop(v);
    let mut v = mount(without(&disks, dm), true);
    assert_eq!(
        load(&mut v, "a", BLOCK),
        Ok(data),
        "scrub before: {first:?}"
    );
}

/// A column is wrong, and what could give it back fails to read once, at that very
/// moment. The scrub took the column for lost and made the parity fit it: then it
/// was.
#[test]
fn a_scrub_does_not_lose_data_to_one_failed_read() {
    for (profile, n) in [(PROFILE_RAIDZ1, 3), (PROFILE_RAIDZ2, 4)] {
        let (mut disks, mut v) = pool(profile, n);
        let data = [[9u8; BLOCK], [8; BLOCK]].concat();
        let f = save(&mut v, "a", &data);
        v.sync().unwrap();
        let blocks = data_blocks(&mut v, f);
        let (m, at) = places(&v, blocks[0])[0];
        disks[m].write_block(at, &[0x55; BLOCK]).unwrap();
        disks[m].flush().unwrap();
        let parities = if profile == PROFILE_RAIDZ1 { 1 } else { 2 };
        for k in 0..parities {
            let (m, at) = parity_place(&v, blocks[0], k);
            disks[m].faults.borrow_mut().once.insert(at);
        }
        // (It is read again before the block counts as lost.)
        let r = v.scrub().unwrap();
        assert_eq!((r.bad, r.healed, r.unrecoverable), (1, 1, 0), "{r:?}");
        let r = v.scrub().unwrap();
        assert_eq!(r.bad, 0, "{r:?}");
        assert_eq!(load(&mut v, "a", 2 * BLOCK), Ok(data));
        sound(&mut v, "healed");
    }
}

/// To put a parity right, a scrub writes the parity, and no data that is good.
#[test]
fn a_scrub_writes_no_good_data() {
    let (mut disks, mut v) = pool(PROFILE_RAIDZ2, 4);
    let data = [[9u8; BLOCK], [8; BLOCK]].concat();
    let f = save(&mut v, "a", &data);
    v.sync().unwrap();
    let b = data_blocks(&mut v, f)[0];
    let (m, at) = parity_place(&v, b, 0);
    disks[m].write_block(at, &[0x55; BLOCK]).unwrap();
    disks[m].flush().unwrap();
    for d in &disks {
        d.faults.borrow_mut().log.clear();
    }
    let r = v.scrub().unwrap();
    assert_eq!((r.bad, r.healed, r.unrecoverable), (1, 1, 0), "{r:?}");
    for (i, d) in disks.iter().enumerate() {
        let (p, q) = (parity_place(&v, b, 0), parity_place(&v, b, 1));
        let ours = |x: &u64| [p, q].contains(&(i, *x)) || *x == FLUSH;
        let log = &d.faults.borrow().log;
        assert!(log.iter().all(ours), "disk {i}: {log:?}");
    }
}

/// raidz2: the padding beside a block cannot be read, and the first parity is wrong.
/// Nothing proves what the padding was (it is never taken as zeros), but afterwards the
/// row fits again, and the block stands the loss of any two disks.
#[test]
fn a_wrong_parity_beside_unreadable_padding_leaves_a_row_that_fits() {
    let (mut disks, mut v) = pool(PROFILE_RAIDZ2, 4);
    let data = vec![9u8; BLOCK];
    let f = save(&mut v, "a", &data);
    v.sync().unwrap();
    let b = data_blocks(&mut v, f)[0];
    let z = v.store.dev.rz_pos(b).unwrap();
    let row = v.store.dev.rz_row_blocks(&z);
    let pad = places(&v, *row.iter().find(|&&x| x != b).unwrap())[0];
    let (m, at) = parity_place(&v, b, 0);
    disks[m].write_block(at, &[0x55; BLOCK]).unwrap();
    disks[m].flush().unwrap();
    disks[pad.0].faults.borrow_mut().bad.insert(pad.1);
    let r = v.scrub().unwrap();
    assert_eq!(r.unrecoverable, 0, "{r:?}");
    assert!(disks[pad.0].faults.borrow().bad.is_empty());
    sound(&mut v, "scrubbed");
    drop(v);
    for (a, b) in (0..4).flat_map(|b| (0..b).map(move |a| (a, b))) {
        let mut v = mount(without(&without(&disks, b), a), true);
        assert_eq!(load(&mut v, "a", BLOCK), Ok(data.clone()), "{a} {b}");
    }
}

/// The slot that cannot be read stays so: the mount is read-only and says why, and
/// so does fsck. An older slot that cannot be read changes nothing, except the oldest
/// one: the next commit may have taken its place.
#[test]
fn a_mount_without_the_newest_slot_is_read_only() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    for i in 0..5 {
        save(&mut v, &alloc::format!("f{i}"), b"data");
        v.sync().unwrap();
    }
    let newest = v.store.generation();
    drop(v);
    for back in 0..RING_SLOTS {
        let at = slot_blocks(4096, (newest + RING_SLOTS - back) % RING_SLOTS);
        disk.faults.borrow_mut().bad = at.into();
        let mut v = Volume::mount(disk.clone(), true, T0).unwrap();
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains("unreadable")),
            "{back}: {r:?}"
        );
        let unread = match back {
            0 => Some(newest),
            b if b == RING_SLOTS - 1 => Some(newest + 1),
            _ => None,
        };
        assert_eq!(v.mounted_fallback(), unread);
        drop(v);
        disk.faults.borrow_mut().bad = at.into();
        let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
        assert_eq!(v.is_read_only(), unread.is_some(), "{back}");
        let name = if back == 0 { "f3" } else { "f4" };
        assert_eq!(load(&mut v, name, 4), Ok(b"data".to_vec()));
    }
}

/// The same with one copy each on the members of a mirror: any of them will do.
#[test]
fn one_copy_of_the_newest_slot_in_a_pool_will_do() {
    let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    for bad in [[0, 0], [0, 1], [1, 0], [1, 1]] {
        let newest = slot_at(v.store.generation());
        drop(v);
        for (d, bad) in disks.iter().zip(bad) {
            d.faults.borrow_mut().bad = [newest[bad]].into();
        }
        v = mount(disks.clone(), false);
        assert!(!v.is_read_only() && all_online(&v), "{bad:?}");
        assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
        assert!(disks.iter().all(|d| d.faults.borrow().bad.is_empty()));
        sound(&mut v, "mounted");
    }
    // A member of which no copy can be read could have a newer commit that nobody sees:
    // it counts as missing until it can be read again.
    for good in 0..4 {
        let newest = slot_at(v.store.generation());
        drop(v);
        for (m, d) in disks.iter().enumerate() {
            let bad = (0..2).filter(|c| 2 * m + c != good).map(|c| newest[c]);
            d.faults.borrow_mut().bad = bad.collect();
        }
        assert!(mount(disks.clone(), false).is_read_only());
        v = mount_degraded(disks.clone());
        assert!(!v.is_read_only(), "{good}");
        assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
        assert_eq!(states(&v)[good / 2], MemberState::Online);
        assert_eq!(states(&v)[1 - good / 2], MemberState::Missing);
        drop(v);
        for d in &disks {
            d.faults.borrow_mut().bad.clear();
        }
        v = mount(disks.clone(), false);
        rebuild(&mut v);
        assert!(all_online(&v));
        sound(&mut v, "rebuilt");
    }
}

/// The slot cannot be written again: nothing else is written then.
#[test]
fn a_mount_that_cannot_write_the_slot_again_is_read_only() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    let generation = v.store.generation();
    drop(v);
    // What is in the cache; or neither place.
    for broken in [false, true] {
        let at = slot_blocks(4096, generation % RING_SLOTS);
        match broken {
            false => disk.faults.borrow_mut().fail_flush = 1,
            true => disk.faults.borrow_mut().broken.extend(at),
        }
        disk.faults.borrow_mut().log.clear();
        let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
        assert!(v.is_read_only(), "broken {broken}");
        assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
        let log = disk.faults.borrow().log.clone();
        let other = |b: &u64| *b != FLUSH && !(broken && at.contains(b));
        assert!(!log.iter().any(other), "writes: {log:?}");
    }
    disk.faults.borrow_mut().broken.clear();
    assert!(!Volume::mount(disk, false, T0).unwrap().is_read_only());
}

/// A label copy of a member that cannot be read is written again.
#[test]
fn an_unreadable_label_of_a_member_is_healed() {
    let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    drop(v);
    for b in label_blocks(SIZE as u64) {
        disks[1].faults.borrow_mut().bad.insert(b);
        let mut v = mount(disks.clone(), false);
        assert!(disks[1].faults.borrow().bad.is_empty());
        assert!(v.check().ok());
    }
}

/// The reader for the boot loader finds the volume behind a torn label, too.
#[test]
fn the_boot_reader_uses_the_backup_of_a_torn_label() {
    use super::boot::{BootScratch, BootVolume};
    let mut large = MemoryDisk::new(6000);
    let mut v = Volume::format(MemoryDisk::new(4096), UUID, HKEY, T0).unwrap();
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    let small = v.into_dev();
    let mut buf = [0u8; BLOCK];
    for b in 0..4096 {
        small.read_block(b, &mut buf).unwrap();
        large.write_block(b, &buf).unwrap();
    }
    large.read_block(16, &mut buf).unwrap();
    buf[BLOCK - 512..].fill(0);
    large.write_block(16, &buf).unwrap();
    let mut sc = BootScratch::new();
    assert!(BootVolume::open(&large, &mut sc).is_ok());
    // Without the backup there is nothing to go by.
    let mut without = large.clone();
    without.write_block(48, &[0; BLOCK]).unwrap();
    let engine = Volume::mount(without.clone(), true, T0).err();
    assert_eq!(engine, Some(NxfsError::Corrupted));
    assert_eq!(BootVolume::open(&without, &mut sc).err(), engine);
    let mut v = Volume::mount(large, false, T0).unwrap();
    assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
    assert!(v.check().ok());
}

/// Between the writes of the two blocks of `at` in `log` is a flush, and one is
/// after the last.
fn one_after_the_other(log: &[u64], at: [u64; 2]) -> bool {
    let mut last = None;
    for &b in log {
        if at.contains(&b) {
            if last.is_some_and(|l| l != b) {
                return false;
            }
            last = Some(b);
        } else if b == FLUSH {
            last = None;
        }
    }
    last.is_none()
}

/// The slot that is the newest already is the only one that has the newest commit:
/// its copies are written one after the other.
#[test]
fn the_newest_slot_is_written_again_one_copy_after_the_other() {
    let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    let at = slot_at(v.store.generation());
    drop(v);
    for d in &disks {
        d.faults.borrow_mut().log.clear();
    }
    let _v = mount(disks.clone(), false);
    for d in &disks {
        let log = d.faults.borrow().log.clone();
        assert!(at.iter().all(|b| log.contains(b)), "{log:?}");
        assert!(one_after_the_other(&log, at), "{log:?} {at:?}");
    }
}

/// Labels are not changed any more: a mount writes the damaged ones of each member
/// again, and no good one.
#[test]
fn only_the_damaged_labels_of_a_member_are_written() {
    let at = label_blocks(SIZE as u64);
    for good in [[0, 0], [0, 1], [1, 2], [2, 0]] {
        let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        drop(v);
        for (d, k) in disks.iter().zip(good) {
            for b in at.iter().filter(|&&b| b != at[k]) {
                for disk in [&d.cache, &d.durable] {
                    let bad = [0xa5; BLOCK];
                    disk.borrow_mut().write_block(*b, &bad).unwrap();
                }
            }
            d.faults.borrow_mut().log.clear();
        }
        let mut v = mount(disks.clone(), false);
        for (m, d) in disks.iter().enumerate() {
            let log = d.faults.borrow().log.clone();
            let wrote: Vec<u64> = log.into_iter().filter(|b| at.contains(b)).collect();
            assert_eq!(wrote.len(), 2, "member {m}: {wrote:?}");
            assert!(!wrote.contains(&at[good[m]]), "member {m}: {wrote:?}");
        }
        assert!(v.check().ok());
    }
}

type Written = Vec<(u64, [u8; BLOCK_SIZE])>;

/// A disk whose power goes after `left` writes and flushes: the sector that is being
/// written cannot be read after that, and what was in the cache is there or not.
#[derive(Clone)]
pub(super) struct CutDisk {
    durable: Rc<RefCell<MemoryDisk>>,
    bad: Rc<RefCell<BTreeSet<u64>>>,
    cache: Rc<RefCell<Written>>,
    pub(super) left: Rc<core::cell::Cell<Option<u32>>>,
}

impl CutDisk {
    fn new(blocks: usize) -> Self {
        Self::over(MemoryDisk::new(blocks))
    }

    pub(super) fn over(disk: MemoryDisk) -> Self {
        Self {
            durable: Rc::new(RefCell::new(disk)),
            bad: Rc::default(),
            cache: Rc::default(),
            left: Rc::default(),
        }
    }

    pub(super) fn fork(&self) -> Self {
        let d = Self::new(0);
        *d.durable.borrow_mut() = self.durable.borrow().clone();
        *d.bad.borrow_mut() = self.bad.borrow().clone();
        d
    }

    fn step(&self) -> core::result::Result<(), i32> {
        match self.left.get() {
            Some(0) => Err(5),
            Some(n) => {
                self.left.set(Some(n - 1));
                Ok(())
            }
            None => Ok(()),
        }
    }

    pub(super) fn restart(&self, arrived: bool) {
        let cache = core::mem::take(&mut *self.cache.borrow_mut());
        let mut bad = self.bad.borrow_mut();
        let n = cache.len();
        for (i, (b, data)) in cache.into_iter().enumerate() {
            if i + 1 == n {
                bad.insert(b);
            } else if arrived {
                bad.remove(&b);
                self.durable.borrow_mut().write_block(b, &data).unwrap();
            }
        }
        self.left.set(None);
    }
}

impl BlockDevice for CutDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if let Some((_, data)) = self.cache.borrow().iter().rev().find(|x| x.0 == b) {
            *buf = *data;
            return Ok(());
        }
        if self.bad.borrow().contains(&b) {
            return Err(5);
        }
        self.durable.borrow().read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.step()?;
        self.cache.borrow_mut().push((b, *buf));
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        self.durable.borrow().total_blocks()
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.step()?;
        for (b, data) in self.cache.borrow_mut().drain(..) {
            self.bad.borrow_mut().remove(&b);
            self.durable.borrow_mut().write_block(b, &data)?;
        }
        Ok(())
    }
}

/// Two power cuts in a row, each at any write: the volume mounts, can be written, and
/// has what was synced.
#[test]
fn two_power_cuts_in_a_row_leave_a_writable_volume() {
    let disk = CutDisk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    drop(v);
    for arrived in [false, true] {
        for (first, second) in (1..40).flat_map(|a| (1..40).map(move |b| (a, b))) {
            let d = disk.fork();
            for (n, cut) in [first, second].into_iter().enumerate() {
                d.left.set(Some(cut));
                if let Ok(mut v) = Volume::mount(d.clone(), false, T0) {
                    let root = v.root().unwrap();
                    let _ = v.create(root, format!("b{n}").as_bytes(), 0o644);
                    let _ = v.sync();
                }
                d.restart(arrived);
            }
            let mut v = Volume::mount(d, false, T0).unwrap();
            assert!(!v.is_read_only(), "{arrived}: cuts at {first} and {second}");
            assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
        }
    }
}

/// The same for one member of a pool: each has all its slot copies after a mount.
#[test]
fn a_mount_of_a_pool_restores_unreadable_slot_copies() {
    let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
    for i in 0..5 {
        save(&mut v, &format!("f{i}"), b"data");
        v.sync().unwrap();
    }
    let all: Vec<u64> = (0..RING_SLOTS).flat_map(slot_at).collect();
    drop(v);
    for copy in 0..2 {
        disks[0].faults.borrow_mut().bad = all.iter().copied().skip(copy).step_by(2).collect();
        let v = mount(disks.clone(), false);
        assert_eq!(states(&v), [MemberState::Online; 2]);
        assert!(disks[0].faults.borrow().bad.is_empty(), "copy {copy}");
    }
}

/// A place of a ring takes nothing, and the system says so only at the flush, as it is
/// for every file and most disks: the commit goes into the next slot, and so does a
/// mount that finds this one.
#[test]
fn a_bad_slot_place_that_shows_at_the_flush_is_passed() {
    for ring in 0..2 {
        let disk = Disk::new(4096);
        let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        let newest = v.store.generation();
        let at = |g: u64| slot_blocks(4096, g % RING_SLOTS)[ring];
        // The next slot, and the one after the next.
        let bad = [at(newest + 1), at(newest + 2)];
        disk.faults.borrow_mut().broken.extend(bad);
        save(&mut v, "b", b"more");
        v.sync().unwrap();
        assert!(!v.needs_remount(), "ring {ring}");
        assert_eq!(v.store.bad_slot_places(), bad, "ring {ring}");
        // (`save` makes two commits.)
        let last = v.store.generation();
        assert_eq!(last, newest + 4);
        drop(v);
        // It is there.
        let mut m = Volume::mount(disk.after_power_cut(), false, T0).unwrap();
        assert_eq!(load(&mut m, "b", 4), Ok(b"more".to_vec()));
        assert!(!m.is_read_only() && m.check().ok(), "ring {ring}");
        drop(m);
        // The place of the newest slot, of an older one, and of a label.
        for b in [at(last), at(newest), label_blocks(4096)[1]] {
            disk.faults.borrow_mut().broken.insert(b);
            for d in [&disk.cache, &disk.durable] {
                d.borrow_mut().write_block(b, &[0xa5; BLOCK]).unwrap();
            }
            let mut v = Volume::mount(disk.clone(), false, T0).unwrap();
            assert!(!v.is_read_only() && !v.needs_remount(), "block {b}");
            save(&mut v, &format!("after {b}"), b"x");
            v.sync().unwrap();
        }
    }
}

/// A flush fails, and nobody can say why: neither place is bad, or both are.
#[test]
fn a_failed_flush_that_no_place_explains_stops_the_volume() {
    for both in [false, true] {
        let disk = Disk::new(4096);
        let mut v = Volume::format(disk.clone(), UUID, HKEY, T0).unwrap();
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        if both {
            let at = slot_blocks(4096, (v.store.generation() + 1) % RING_SLOTS);
            disk.faults.borrow_mut().broken.extend(at);
        }
        let root = v.root().unwrap();
        // (Nodes; then the slot.)
        disk.faults.borrow_mut().fail_flush = if both { 0 } else { 2 };
        let r = v.create(root, b"b", 0o644).and_then(|_| v.sync());
        assert_eq!(r, Err(NxfsError::Io), "both {both}");
        assert!(v.needs_remount(), "both {both}");
        assert!(v.store.bad_slot_places().is_empty(), "both {both}");
        drop(v);
        disk.faults.borrow_mut().broken.clear();
        let mut m = Volume::mount(disk.after_power_cut(), false, T0).unwrap();
        assert_eq!(load(&mut m, "a", 4), Ok(b"data".to_vec()));
        assert!(!m.is_read_only() && m.check().ok(), "both {both}");
    }
}

/// The same for a member of a pool: it stays, for one place says little about it.
#[test]
fn a_member_with_a_bad_slot_place_that_shows_at_the_flush_stays() {
    for ring in 0..2 {
        let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
        save(&mut v, "a", b"data");
        v.sync().unwrap();
        let newest = v.store.generation();
        let bad = [1, 2].map(|i| slot_at(newest + i)[ring]);
        disks[0].faults.borrow_mut().broken.extend(bad);
        save(&mut v, "b", b"more");
        v.sync().unwrap();
        assert_eq!(states(&v), [MemberState::Online; 2], "ring {ring}");
        // (`save` makes two commits.)
        let last = v.store.generation();
        assert_eq!(last, newest + 4);
        drop(v);
        let after = disks.iter().map(Disk::after_power_cut).collect();
        let mut m = mount(after, false);
        assert_eq!(load(&mut m, "b", 4), Ok(b"more".to_vec()));
        assert_eq!(states(&m), [MemberState::Online; 2], "ring {ring}");
        assert!(m.check().ok(), "ring {ring}");
        drop(m);
        let label = label_blocks(SIZE as u64)[1];
        for b in [slot_at(last)[ring], slot_at(newest)[ring], label] {
            disks[0].faults.borrow_mut().broken.insert(b);
            for d in [&disks[0].cache, &disks[0].durable] {
                d.borrow_mut().write_block(b, &[0xa5; BLOCK]).unwrap();
            }
            let mut v = mount(disks.clone(), false);
            assert_eq!(states(&v), [MemberState::Online; 2], "block {b}");
            save(&mut v, &format!("after {b}"), b"x");
            v.sync().unwrap();
            assert_eq!(states(&v), [MemberState::Online; 2], "block {b}");
        }
    }
}

/// A stripe moves to a member that cannot be spared, and one flush fails: the cache shows
/// the copies, but they are not on the disk. The next try writes them again.
#[test]
fn a_move_that_goes_on_after_a_failed_flush_does_not_trust_the_cache() {
    let mut failed = 0;
    for flush in 1..60 {
        let (disks, mut v) = pool(PROFILE_SINGLE, 2);
        let data: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i + 1; 30_000]).collect();
        for (i, d) in data.iter().enumerate() {
            save(&mut v, &format!("f{i}"), d);
        }
        v.sync().unwrap();
        disks[0].faults.borrow_mut().fail_flush = flush;
        let mut errors = 0;
        while errors < 3 {
            match v.remove_member(1, 64) {
                Ok(p) if p.done => break,
                Ok(_) => {}
                Err(_) => errors += 1,
            }
        }
        failed += usize::from(errors > 0);
        let stopped = v.needs_remount();
        drop(v);
        let after: Vec<Disk> = disks.iter().map(Disk::after_power_cut).collect();
        let mut v = mount(after, false);
        for (i, d) in data.iter().enumerate() {
            let got = load(&mut v, &format!("f{i}"), d.len());
            assert!(got.as_ref() == Ok(d), "flush {flush}, file {i}, {stopped}");
        }
        assert!(v.check().ok(), "flush {flush}");
        assert_eq!(v.scrub().unwrap().bad, 0, "flush {flush}");
    }
    assert!(failed > 3, "{failed}");
}

/// A flush of a member that is being rebuilt fails for lack of memory, and the member stays:
/// what it got since the flush before is in its cache only, and is written again.
#[test]
fn a_rebuild_that_goes_on_after_a_failed_flush_does_not_trust_the_cache() {
    for (profile, n) in [(PROFILE_MIRROR2, 2), (PROFILE_RAIDZ1, 3)] {
        let mut failed = 0;
        for flush in 1..40 {
            let (mut disks, mut v) = pool(profile, n);
            let data: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i + 1; 30_000]).collect();
            for (i, d) in data.iter().enumerate() {
                save(&mut v, &format!("f{i}"), d);
            }
            v.sync().unwrap();
            disks[1] = Disk::new(SIZE);
            v.replace_member(1, disks[1].clone(), [9; 16]).unwrap();
            {
                let mut f = disks[1].faults.borrow_mut();
                f.fail_flush = flush;
                f.flush_error = crate::storage::ENOMEM;
            }
            let mut errors = 0;
            while errors < 3 && !v.needs_remount() {
                match v.rebuild(8) {
                    Ok(p) if p.done => break,
                    Ok(_) => {}
                    Err(_) => errors += 1,
                }
            }
            let (stopped, done) = (v.needs_remount(), all_online(&v));
            failed += usize::from(errors > 0 && done && !stopped);
            drop(v);
            let after: Vec<Disk> = disks.iter().map(Disk::after_power_cut).collect();
            let mut v = mount(after, false);
            if !all_online(&v) {
                rebuild(&mut v);
            }
            let r = v.scrub().unwrap();
            assert_eq!(
                (r.bad, r.unrecoverable),
                (0, 0),
                "{profile} {flush} {stopped}"
            );
            for (i, d) in data.iter().enumerate() {
                assert!(load(&mut v, &format!("f{i}"), d.len()).as_ref() == Ok(d));
            }
        }
        assert!(failed > 3, "{profile}: {failed}");
    }
}

/// A scrub heals a copy, but its flush fails and the member stays. The next scrub must not
/// find everything right because of a cache.
#[test]
fn a_scrub_after_a_failed_flush_does_not_trust_the_cache() {
    for (profile, n) in [(PROFILE_MIRROR2, 2), (PROFILE_RAIDZ1, 3)] {
        let (disks, mut v) = pool(profile, n);
        let data = vec![7; 60_000];
        let f = save(&mut v, "f", &data);
        v.sync().unwrap();
        let bad: Vec<(usize, u64)> = data_blocks(&mut v, f)
            .iter()
            .flat_map(|&b| places(&v, b))
            .filter(|p| p.0 == 0)
            .collect();
        assert!(!bad.is_empty());
        for &(_, at) in &bad {
            for d in [&disks[0].cache, &disks[0].durable] {
                d.borrow_mut().write_block(at, &[0xEE; BLOCK]).unwrap();
            }
        }
        {
            let mut f = disks[0].faults.borrow_mut();
            f.fail_flush = 1;
            f.flush_error = crate::storage::ENOMEM;
            // (`sync` flushes nothing without a change.)
            f.log.clear();
        }
        let first = v.scrub();
        assert_eq!(first.map(|r| r.bad), Err(NxfsError::NoMem), "{profile}");
        assert!(all_online(&v) && !v.needs_remount());
        let r = v.scrub().unwrap();
        assert_eq!((r.unrecoverable, r.failed), (0, 0));
        // After that nothing is doubtful any more, and nothing is written.
        disks[0].faults.borrow_mut().log.clear();
        assert_eq!(v.scrub().unwrap().bad, 0);
        assert!(disks[0].faults.borrow().log.iter().all(|&b| b == FLUSH));
        drop(v);
        let after: Vec<Disk> = disks.iter().map(Disk::after_power_cut).collect();
        let mut v = mount(after, false);
        assert_eq!(v.scrub().unwrap().bad, 0, "{profile}");
        assert_eq!(load(&mut v, "f", data.len()), Ok(data));
    }
}
