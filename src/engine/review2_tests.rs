// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Issue #4 follow-ups: the older-commit fallback on devices that zero
//! discarded blocks (frees are deferred until no slot in the ring can
//! point at them), the fallback being reported, and pending reclamation
//! running before the up-front space check fails.

use alloc::vec;

use super::format::GROUP_TREE;
use super::fs::*;
use super::fs_tests::{clean, vol};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

/// Damage the root of the group tree of the newest commit, so mount has to
/// fall back to an older slot.
fn break_newest(mut v: Volume<MemoryDisk>) -> (MemoryDisk, u64) {
    let newer = v.store.generation();
    let group_root = v.store.root_of(GROUP_TREE).unwrap().block;
    let mut dev = v.unmount().unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    dev.read_block(group_root, &mut b).unwrap();
    b[200] ^= 0xff;
    dev.write_block(group_root, &b).unwrap();
    (dev, newer)
}

#[test]
fn memory_disk_zeroes_discards_in_tests() {
    let mut d = MemoryDisk::new(8);
    d.write_block(3, &[7u8; BLOCK_SIZE]).unwrap();
    d.discard(3, 1).unwrap();
    let mut b = [1u8; BLOCK_SIZE];
    d.read_block(3, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0), "a discarded block reads zero");
    d.zero_discards(false);
    d.write_block(4, &[7u8; BLOCK_SIZE]).unwrap();
    d.discard(4, 1).unwrap();
    d.read_block(4, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 7));
}

/// Before: a commit discarded the blocks it freed at once, so on a device
/// that zeroes discards the older slots pointed at zeroed nodes and the
/// fallback found nothing to mount. Now the frees are held back while a
/// slot in the ring can still use them.
#[test]
fn fallback_to_an_older_slot_survives_zeroing_discards() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..40u32 {
        v.create(root, alloc::format!("a{i:03}").as_bytes(), 0o644)
            .unwrap();
    }
    let f = v.create(root, b"data", 0o644).unwrap();
    v.write_at(f, 0, &vec![5u8; 20_000]).unwrap();
    v.write_at(f, 0, &vec![6u8; 20_000]).unwrap();
    v.create(root, b"newer", 0o644).unwrap();
    assert!(v.store.deferred_blocks() > 0, "recent frees are held back");
    let (dev, newer) = break_newest(v);
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    assert!(v.store.generation() < newer, "fell back to an older slot");
    assert!(v.is_read_only());
    assert!(v.mounted_fallback().is_some(), "the fallback is reported");
    let r = v.check();
    // The older commit is intact; that it is not the newest one is a finding.
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    assert!(r.problems[0].contains("damaged trees"), "{:#?}", r.problems);
    assert!(r.fallback_from.is_some(), "fsck reports the fallback");
    let root = v.root().unwrap();
    let f = v.lookup(root, b"data").unwrap();
    let mut b = vec![0u8; 20_000];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 20_000);
    assert!(b.iter().all(|&x| x == 6));
}

#[test]
fn a_normal_mount_reports_no_fallback() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    v.create(root, b"x", 0o644).unwrap();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    assert_eq!(v.mounted_fallback(), None);
    assert_eq!(v.check().fallback_from, None);
}

/// The held-back frees are bounded by the ring: older ones are released
/// (and discarded) as commits go on, and space pressure releases them
/// early instead of failing.
#[test]
fn deferred_frees_stay_bounded_and_yield_under_pressure() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut peak = 0;
    for i in 0..60u8 {
        v.write_at(f, 0, &vec![i; 8 * BLOCK_SIZE]).unwrap();
        peak = peak.max(v.store.deferred_blocks());
    }
    assert!(peak < 200, "only the last few commits are held ({peak})");
    clean(&mut v);
    // Fill the volume by rewriting: reuse of freed space must keep working.
    let g = v.create(root, b"g", 0o644).unwrap();
    let chunk = vec![1u8; 64 * BLOCK_SIZE];
    let mut off = 0u64;
    loop {
        match v.write_at(g, off, &chunk) {
            Ok(_) => off += chunk.len() as u64,
            Err(NxfsError::NoSpace) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    clean(&mut v);
    v.unlink(root, b"g").unwrap();
    let h = v.create(root, b"h", 0o644).unwrap();
    v.write_at(h, 0, &vec![2u8; (off / 2) as usize]).unwrap();
    clean(&mut v);
}

/// Before: with orphans waiting (mount-time reclamation deferred), a call
/// that needed their space failed with NoSpace. Now the space check runs
/// pending reclamation first.
#[test]
fn pending_reclamation_runs_before_the_space_check_fails() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"orphan", 0o644).unwrap();
    // Most of the volume.
    let big = vec![3u8; 1300 * BLOCK_SIZE];
    v.write_at(f, 0, &big).unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"orphan").unwrap();
    let img = v.into_dev(); // crash with the handle open: a committed orphan
    let opts = MountOptions {
        defer_reclaim: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(img, false, (5000, 0), &opts).unwrap();
    assert!(v.reclaim_pending().unwrap());
    let root = v.root().unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &vec![4u8; 1000 * BLOCK_SIZE])
        .expect("the orphan's space is reclaimed, not reported full");
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

/// A device whose flush can be made to fail.
struct FailFlush {
    inner: MemoryDisk,
    fail: alloc::rc::Rc<core::cell::Cell<bool>>,
}

impl BlockDevice for FailFlush {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        if self.fail.get() {
            Err(-5)
        } else {
            self.inner.flush()
        }
    }
}

/// Issue #4 finding 2: a failed flush before the commit slot leaves the
/// device cache unknown, so the session refuses further writes.
#[test]
fn a_failed_flush_before_the_slot_needs_a_remount() {
    let fail = alloc::rc::Rc::new(core::cell::Cell::new(false));
    let dev = FailFlush {
        inner: MemoryDisk::new(4096),
        fail: fail.clone(),
    };
    let mut v =
        Volume::format_with(dev, super::tests::UUID, super::tests::HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"before", 0o644).unwrap();
    fail.set(true);
    assert_eq!(
        v.create(root, b"lost", 0o644).map(|_| ()),
        Err(NxfsError::Io)
    );
    assert!(v.needs_remount());
    fail.set(false);
    assert!(v.create(root, b"after", 0o644).is_err(), "writes refused");
    let dev = v.into_dev();
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    let root = v.root().unwrap();
    assert!(v.lookup(root, b"before").is_ok());
    assert!(v.lookup(root, b"lost").is_err());
}
