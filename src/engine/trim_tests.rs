// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `Volume::trim`: the device is told about all free blocks, and about no others. The
//! memory disk zeroes what it is told, so that a wrong block shows in the data.

use alloc::format;
use alloc::vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool_test_help::new_pool;
use super::store::BackRef;
use crate::error::NxfsError;
use crate::format::slot::slot_blocks;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

/// Trims in as many calls as it takes. Returns the number of blocks.
fn trim(v: &mut Vol, from: u64, to: u64, min: u64) -> u64 {
    let (mut at, mut all) = (from, 0);
    while at < to {
        let (next, blocks) = v.trim(at, to, min).unwrap();
        assert!(next > at, "{next} after {at}");
        (at, all) = (next, all + blocks);
    }
    all
}

/// 60 files of 1 to 20 blocks; every third is deleted again.
fn fill(v: &mut Vol) {
    let root = v.root().unwrap();
    for i in 0..60u8 {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![i + 1; (1 + usize::from(i) % 20) * BLOCK])
            .unwrap();
    }
    for i in (0..60).step_by(3) {
        v.unlink(root, format!("f{i}").as_bytes()).unwrap();
    }
}

fn check_files(v: &mut Vol) {
    let root = v.root().unwrap();
    for i in (0..60u8).filter(|i| i % 3 != 0) {
        let f = v.lookup(root, format!("f{i}").as_bytes()).unwrap();
        let mut got = vec![0; (1 + usize::from(i) % 20) * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut got).unwrap(), got.len());
        assert!(got.iter().all(|&b| b == i + 1), "file {i}");
    }
}

fn never() -> MountOptions {
    MountOptions {
        discards: Discards::Never,
        ..MountOptions::default()
    }
}

#[test]
fn trim_tells_all_free_blocks_and_no_others() {
    let mut v = vol(8192, 1024);
    fill(&mut v);
    let mut v = Volume::mount_with(v.unmount().unwrap(), false, (2000, 0), &never()).unwrap();
    v.store.dev.record_discards(true);
    let total = v.statfs().0;
    let blocks = trim(&mut v, 0, 8192, 1);
    let log = v.store.dev.discard_log.clone();
    assert_eq!(blocks, log.iter().map(|r| r.1).sum::<u64>());
    // Free, and not needed by one of the last commits.
    let held = v.store.test_held_ranges().clone();
    let mut free = 0;
    for (s, n) in v.store.free_runs().unwrap() {
        for b in s..s + n {
            let told = log.iter().any(|r| (r.0..r.0 + r.1).contains(&b));
            assert_eq!(told, !held.contains_any(b, b + 1), "block {b}");
            free += u64::from(told);
        }
    }
    assert_eq!(free, blocks);
    assert!(blocks > total / 2 && blocks < total);
    check_files(&mut v);
    clean(&mut v);
    let mut v = Volume::mount(v.unmount().unwrap(), false, (3000, 0)).unwrap();
    check_files(&mut v);
    clean(&mut v);
}

#[test]
fn trim_keeps_to_the_range_and_the_least_length() {
    let mut v = vol(8192, 1024);
    fill(&mut v);
    let mut v = Volume::mount_with(v.unmount().unwrap(), false, (2000, 0), &never()).unwrap();
    v.store.dev.record_discards(true);
    trim(&mut v, 1500, 2700, 7);
    let log = core::mem::take(&mut v.store.dev.discard_log);
    assert!(!log.is_empty());
    for &(s, n) in &log {
        assert!(s >= 1500 && s + n <= 2700 && n >= 7, "{s}+{n}");
    }
    assert_eq!(v.trim(5000, 5000, 1).unwrap(), (5000, 0));
    assert_eq!(v.trim(9000, u64::MAX, 1).unwrap(), (u64::MAX, 0));
    assert_eq!(trim(&mut v, 0, 8192, 5000), 0);
    assert!(v.store.dev.discard_log.is_empty());
    check_files(&mut v);
}

/// Blocks of an open batch are in no bitmap yet, and what it has deleted is still needed
/// if the machine stops before the commit.
#[test]
fn trim_within_an_open_batch_keeps_both_its_blocks_and_those_of_the_last_commit() {
    let mut v = vol(8192, 1024);
    fill(&mut v);
    v.sync().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 100_000,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"new", 0o644).unwrap();
    v.write_at(f, 0, &vec![0xaa; 300 * BLOCK]).unwrap();
    for i in (1..60).step_by(3) {
        v.unlink(root, format!("f{i}").as_bytes()).unwrap();
    }
    assert!(v.store.in_txn());
    assert!(trim(&mut v, 0, 8192, 1) > 0);
    assert!(v.store.in_txn(), "nothing is committed for it");
    // The machine stops here.
    let mut old = Volume::mount(v.store.dev.clone(), false, (3000, 0)).unwrap();
    check_files(&mut old);
    clean(&mut old);
    // It does not.
    v.sync().unwrap();
    let mut got = vec![0; 300 * BLOCK];
    assert_eq!(v.read_at(f, 0, &mut got).unwrap(), got.len());
    assert!(got.iter().all(|&b| b == 0xaa));
    clean(&mut v);
}

/// A mount can still go back to each of the last four commits. (To those before the last
/// two without their bitmaps, FORMAT 8, but that is so without a trim, too.)
#[test]
fn trim_keeps_the_last_commits_complete() {
    for remount in [false, true] {
        let mut v = vol(8192, 1024);
        fill(&mut v);
        v.sync().unwrap();
        let root = v.root().unwrap();
        for i in 0..4u8 {
            let f = v
                .lookup(root, format!("f{}", 3 * i + 1).as_bytes())
                .unwrap();
            v.write_at(f, 0, &[0x80 + i; BLOCK]).unwrap();
            v.sync().unwrap();
        }
        if remount {
            v = Volume::mount_with(v.into_dev(), false, (2000, 0), &never()).unwrap();
        }
        let newest = v.store.generation();
        let mut devs = [v.store.dev.clone(), {
            assert!(trim(&mut v, 0, 8192, 1) > 0);
            v.into_dev()
        }];
        for back in 1..4 {
            let shown = devs.each_mut().map(|dev| {
                for b in slot_blocks(newest + 1 - back, 8192) {
                    dev.write_block(b, &[0; BLOCK]).unwrap();
                }
                let mut old = Volume::mount(dev.clone(), true, (3000, 0)).unwrap();
                assert_eq!(old.store.generation(), newest - back, "{remount}");
                let root = old.root().unwrap();
                for i in (0..60u8).filter(|i| i % 3 != 0) {
                    let f = old.lookup(root, format!("f{i}").as_bytes()).unwrap();
                    let mut got = vec![0; (1 + usize::from(i) % 20) * BLOCK];
                    assert_eq!(old.read_at(f, 0, &mut got).unwrap(), got.len());
                }
                old.check().problems
            });
            assert_eq!(shown[0], shown[1], "{remount}, {back}");
        }
    }
}

/// A long run counts as one, however it is told; and nothing is told after a shutdown.
#[test]
fn trim_takes_a_long_run_as_one_and_stops_after_a_shutdown() {
    let mut v = vol(70_000, 65_536);
    v.store.dev.record_discards(true);
    let longest = v.store.free_runs().unwrap().iter().map(|r| r.1).max();
    let min = longest.unwrap() / 2 + 1;
    assert!(min > 30_000);
    assert_eq!(trim(&mut v, 0, 70_000, min), longest.unwrap());
    assert_eq!(v.store.dev.discard_log.len(), 1);
    // In pieces when none of them is too short, and the volume can be used in between.
    let all = trim(&mut v, 0, 70_000, 1);
    assert_eq!(all, v.store.free_runs().unwrap().iter().map(|r| r.1).sum());
    let told = &v.store.dev.discard_log[1..];
    assert_eq!(told.iter().map(|r| r.1).sum::<u64>(), all);
    assert_eq!(told.iter().map(|r| r.1).max(), Some(32_768));
    v.store.dev.discard_log.truncate(1);
    let mut large = vol(140_000, 131_072);
    large.store.dev.record_discards(true);
    trim(&mut large, 0, 140_000, 40_000);
    let told = &large.store.dev.discard_log;
    assert!(
        told.len() > 1 && told.iter().all(|r| r.1 >= 40_000),
        "{told:?}"
    );
    v.shut_down();
    assert_eq!(v.trim(0, 70_000, 1), Err(NxfsError::Io));
    assert_eq!(v.store.dev.discard_log.len(), 1);
}

/// When the option is switched off, nothing goes on waiting for a discard.
#[test]
fn what_waits_for_a_discard_is_free_when_discards_are_switched_off() {
    let mut v = vol(8192, 1024);
    v.set_discards(Discards::OnRequest);
    fill(&mut v);
    let root = v.root().unwrap();
    for i in 0..8 {
        v.create(root, format!("n{i}").as_bytes(), 0o644).unwrap();
        v.sync().unwrap();
    }
    assert!(v.store.undiscarded_blocks() > 0);
    v.set_discards(Discards::Never);
    assert_eq!(v.store.undiscarded_blocks(), 0);
    trim(&mut v, 0, 8192, 1);
    check_files(&mut v);
    clean(&mut v);
}

/// A long range that waits is discarded in parts, and all of it, also if it is most of the
/// volume. Until then its blocks are there for who finds no others.
#[test]
fn a_long_range_is_discarded_in_steps() {
    const LONG: u64 = 500_000;
    let mut v = vol(600_000, 65_536);
    v.set_discards(Discards::OnRequest);
    let root = v.root().unwrap();
    let f = v.create(root, b"long", 0o644).unwrap();
    // (Not written, and still blocks that are freed.)
    v.fallocate(f, 0, 0, LONG * BLOCK as u64).unwrap();
    v.sync().unwrap();
    let delete = |v: &mut Volume<_>, name: &[u8]| {
        v.unlink(root, name).unwrap();
        v.reclaim(1000).unwrap();
        for i in 0..8 {
            let new = [name, b"-", &[b'0' + i]].concat();
            v.create(root, &new, 0o644).unwrap();
            v.sync().unwrap();
        }
        let waiting = v.store.undiscarded_blocks();
        assert!(waiting >= LONG, "{waiting}");
        waiting
    };
    delete(&mut v, b"long");
    let f = v.create(root, b"again", 0o644).unwrap();
    v.fallocate(f, 0, 0, LONG * BLOCK as u64).unwrap();
    v.sync().unwrap();
    let waiting = v.store.undiscarded_blocks();
    assert!(waiting < 100, "{waiting}");
    clean(&mut v);

    v.store.dev.record_discards(true);
    let waiting = delete(&mut v, b"again");
    let mut left = waiting;
    while left > 0 {
        v.discard_pending(8);
        let now = v.store.undiscarded_blocks();
        assert!(now < left && left - now <= 32_768, "{left}, then {now}");
        left = now;
    }
    let told = &v.store.dev.discard_log;
    assert_eq!(told.iter().map(|r| r.1).sum::<u64>(), waiting);
    clean(&mut v);
}

/// Compressed data needs its blocks in one piece. If all such pieces wait for a discard, it
/// takes some of them, and the others go on waiting.
#[test]
fn compressed_data_takes_blocks_that_wait_for_a_discard() {
    const LONG: u64 = 100_000;
    let mut v = vol(200_000, 65_536);
    v.set_discards(Discards::OnRequest);
    let root = v.root().unwrap();
    let f = v.create(root, b"long", 0o644).unwrap();
    v.fallocate(f, 0, 0, LONG * BLOCK as u64).unwrap();
    // The rest is full, but for single blocks between others.
    let rest = v.create(root, b"rest", 0o644).unwrap();
    v.sync().unwrap();
    let free: u64 = v.store.free_runs().unwrap().iter().map(|r| r.1).sum();
    v.fallocate(rest, 0, 0, (free - 3000) * BLOCK as u64)
        .unwrap();
    v.unlink(root, b"long").unwrap();
    v.reclaim(1000).unwrap();
    for i in 0..8 {
        v.create(root, format!("n{i}").as_bytes(), 0o644).unwrap();
        v.sync().unwrap();
    }
    assert!(v.store.undiscarded_blocks() >= LONG);
    let owner = BackRef::Data {
        subvol: FIRST_SUBVOL,
        ino: rest.ino,
        offset: 0,
    };
    v.store.begin().unwrap();
    // More than what did not wait.
    for i in 0..1000 {
        let got = v.store.alloc_data_contig(8, None, owner);
        assert!(got.is_ok(), "piece {i}: {got:?}");
    }
    let waiting = v.store.undiscarded_blocks();
    assert!(waiting > LONG / 2 && waiting < LONG, "{waiting}");
    // What is longer than all that wait gets nothing, and takes none of them away.
    let got = v.store.alloc_data_contig(LONG, None, owner);
    assert_eq!(got, Err(NxfsError::NoSpace));
    assert_eq!(v.store.undiscarded_blocks(), waiting);
    v.store.abort();
    clean(&mut v);
}

/// The same in a pool: there a range that waits can go on in a chunk of another kind.
#[test]
fn compressed_data_takes_blocks_that_wait_in_a_pool() {
    // (Two data blocks in a row: the chunks have no gap between them.)
    let mut v = new_pool(3, PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![1; 200 * BLOCK]).unwrap();
    v.sync().unwrap();
    v.truncate(f, 0).unwrap();
    v.reclaim(1000).unwrap();
    for i in 0..8 {
        v.create(root, format!("n{i}").as_bytes(), 0o644).unwrap();
        v.sync().unwrap();
    }
    let both = v.store.test_all_wait();
    assert!(both > 0, "no range is in two kinds of chunks");
    let waiting = v.store.undiscarded_blocks();
    let owner = BackRef::Data {
        subvol: FIRST_SUBVOL,
        ino: f.ino,
        offset: 0,
    };
    v.store.begin().unwrap();
    let got = v.store.alloc_data_contig(6, None, owner);
    assert!(got.is_ok(), "{got:?}: {waiting} blocks wait");
    assert!(v.store.undiscarded_blocks() < waiting);
    v.store.abort();
    clean(&mut v);
}

#[test]
fn trim_needs_a_volume_that_can_be_written() {
    let mut v = vol(8192, 1024);
    fill(&mut v);
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, true, (2000, 0)).unwrap();
    v.store.dev.record_discards(true);
    assert_eq!(v.trim(0, 8192, 1), Err(NxfsError::ReadOnly));
    assert!(v.store.dev.discard_log.is_empty());
}
