// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Checksums in windows (FORMAT 7.4): those that a lost extent has left behind,
//! and items that cannot be decoded, cost no newer data anything, through writes,
//! partial frees and repair.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool_test_help::*;
use super::tests::Rng;
use crate::error::NxfsError;
use crate::format::items::window::Checksums;
use crate::storage::{BlockDevice, MemoryDisk, crc32c};

const WRONG: u32 = 0x5a5a_5a5a;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;

/// Put checksums that match no data into the tree, for runs `(start, blocks)`.
fn leave<D: BlockDevice>(v: &mut Volume<D>, runs: &[(u64, u64)]) {
    v.store.begin().unwrap();
    for &(s, n) in runs {
        v.csum_insert(s, &vec![WRONG; n as usize]).unwrap();
    }
    v.store.commit((2, 0)).unwrap();
}

/// An item that cannot be decoded for the window of `b`.
fn spoil<D: BlockDevice>(v: &mut Volume<D>, b: u64) {
    let k = Key::new(Checksums::start(b), T_CSUM, 0);
    v.store.insert(CSUM_TREE, k, &[1; 47]).unwrap();
}

fn disk_start<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> u64 {
    let map = Key::new(f.ino, T_EXTENT_DATA, 0);
    let val = v.store.get(SV, &map).unwrap().unwrap();
    FileExtent::decode(&val).unwrap().disk_start
}

/// Blocks of `f` that cannot be read one by one or hold other data.
fn bad_blocks<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef, n: u64, byte: u8) -> Vec<u64> {
    let mut bad = Vec::new();
    for b in 0..n {
        let mut buf = [0u8; BLOCK];
        let got = v.read_at(f, b * BLOCK as u64, &mut buf);
        if got != Ok(BLOCK) || buf.iter().any(|&x| x != byte) {
            bad.push(b);
        }
    }
    bad
}

/// Checksums of free blocks beside those of a file: `check` names them, repair
/// takes them away, and the file keeps its own.
#[test]
fn repair_removes_checksums_without_data() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 13 * BLOCK]).unwrap();
    let s = disk_start(&mut v, f);
    let free = v.store.free_runs().unwrap();
    let near = free.iter().find(|r| r.0 >= s + 13).unwrap();
    leave(&mut v, &[(near.0, near.1.min(300))]);
    let r = v.check();
    let named = |p: &alloc::string::String| p.contains("csum for unreferenced");
    assert!(r.problems.iter().any(named), "{r:#?}");
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert!(log.refused.is_empty(), "{log:#?}");
    assert_eq!(bad_blocks(&mut v, f, 13, 7), [0u64; 0]);
    clean(&mut v);
}

/// Checksums of blocks that can have none: a node of the volume, a node of a file
/// tree, a preallocated block. And items of other types. All of it goes, but only
/// when nothing is hidden: another program may know what it is for.
#[test]
fn repair_removes_checksums_that_can_not_be() {
    for hidden in [false, true] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[7; 13 * BLOCK]).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        v.fallocate(g, 0, 0, 9 * BLOCK as u64).unwrap();
        v.write_at(g, 3 * BLOCK as u64, &[7; BLOCK]).unwrap();
        let room = disk_start(&mut v, g);
        let nodes = [EXTENT_TREE, FIRST_SUBVOL].map(|t| v.store.root_ptr_shared(t).unwrap().block);
        leave(
            &mut v,
            &[(nodes[0], 1), (nodes[1], 1), (room, 3), (room + 4, 5)],
        );
        let odd = [52, 200].map(|ty| Key::new(Checksums::start(room), ty, 0));
        v.store.begin().unwrap();
        for k in odd {
            v.store.insert(CSUM_TREE, k, &[1; 36]).unwrap();
        }
        let hide = Key::new(200, T_ROOT_ITEM, 0);
        if hidden {
            v.store.insert(ROOT_TREE, hide, b"junk").unwrap();
        }
        v.store.commit((2, 0)).unwrap();
        let sum = |v: &Volume<MemoryDisk>, b: u64| v.csum_get(b).unwrap().is_some();
        if hidden {
            let log = v.repair(RepairOptions::default()).unwrap();
            assert!(!log.after.ok());
            assert!(sum(&v, nodes[0]) || sum(&v, nodes[1]), "{log:#?}");
            assert!(sum(&v, room) && sum(&v, room + 8), "{log:#?}");
            for k in odd {
                assert!(v.store.get(CSUM_TREE, &k).unwrap().is_some());
            }
        }
        let log = v
            .repair(RepairOptions {
                drop_tree: hidden.then_some(200),
                ..RepairOptions::default()
            })
            .unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
        let said = |what: &str| log.actions.iter().any(|a| a.contains(what));
        assert!(said("checksums of") && said("2 checksum items"), "{log:#?}");
        for b in [room, room + 2, room + 4, room + 8] {
            assert!(!sum(&v, b));
        }
        assert!(sum(&v, room + 3));
        assert_eq!(bad_blocks(&mut v, f, 13, 7), [0u64; 0]);
        let mut got = [0; BLOCK];
        v.read_at(g, 3 * BLOCK as u64, &mut got).unwrap();
        assert!(got == [7; BLOCK]);
        clean(&mut v);
    }
}

/// Leftovers on the padding of RAID-Z rows: no file reads them, but scrub
/// and rebuild do.
#[test]
fn repair_clears_leftovers_on_raidz_padding() {
    for (members, profile) in [(4, PROFILE_RAIDZ1), (5, PROFILE_RAIDZ2)] {
        let mut v = new_pool(members, profile);
        let root = v.root().unwrap();
        let mut files = Vec::new();
        for i in 0..20u8 {
            let f = v.create(root, &[b'a' + i], 0o644).unwrap();
            v.write_at(f, 0, &[i + 1; 2 * BLOCK]).unwrap();
            files.push(f);
        }
        let mut padding = Vec::new();
        for &f in &files {
            let s = disk_start(&mut v, f);
            let (k, _) = v.store.extent_containing(s).unwrap();
            padding.extend((s + 2..k.objectid + k.offset).map(|b| (b, 1)));
        }
        assert!(!padding.is_empty());
        leave(&mut v, &padding);
        assert_ne!(v.scrub().unwrap().unrecoverable, 0);
        assert_ne!(bad_copies(&mut v).len(), 0);
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert_eq!(bad_copies(&mut v).len(), 0);
        let mut devs = closed(v);
        devs[1] = emptied(&devs[1]);
        v = mount(devs, false);
        assert_eq!(rebuild(&mut v).lost, 0);
        for (i, f) in files.iter().enumerate() {
            assert_eq!(bad_blocks(&mut v, *f, 2, i as u8 + 1), [0u64; 0]);
        }
        sound(&mut v, "rebuilt");
    }
}

/// Files written over leftovers on RAID-Z: the padding of their rows gets
/// none of them, so scrub and rebuild work with no repair at all.
#[test]
fn raidz_writes_clear_leftovers_on_their_padding() {
    let mut v = new_pool(4, PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    // (So that there is a chunk for data.)
    let f = v.create(root, b"first", 0o644).unwrap();
    v.write_at(f, 0, &[1; BLOCK]).unwrap();
    let mut runs = v.store.free_runs().unwrap();
    runs.retain(|r| v.store.dev.rz_pos(r.0).is_some());
    for r in &mut runs {
        r.1 = r.1.min(600);
    }
    assert!(!runs.is_empty());
    leave(&mut v, &runs);
    for i in 0..20u8 {
        let f = v.create(root, &[b'a' + i], 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 2 * BLOCK]).unwrap();
    }
    assert_eq!(bad_copies(&mut v).len(), 0);
    let mut devs = closed(v);
    devs[1] = emptied(&devs[1]);
    let mut v = mount(devs, false);
    assert_eq!(rebuild(&mut v).lost, 0);
    assert_eq!(bad_copies(&mut v).len(), 0);
}

/// Leftovers under a preallocated extent, part of it written, then the rest
/// freed piece by piece: the written part keeps its checksums, and the freed
/// parts leave none.
#[test]
fn partial_frees_take_only_their_own_checksums() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, 40 * BLOCK as u64).unwrap();
    let s = disk_start(&mut v, f);
    leave(&mut v, &[(s, 40)]);
    let at = |b: u64| b * BLOCK as u64;
    v.write_at(f, at(10), &[7; 8 * BLOCK]).unwrap();
    for (b, n) in [(18, 22), (0, 10), (10, 3)] {
        v.fallocate(f, PUNCH, at(b), at(n)).unwrap();
        for i in 13..18 {
            let mut buf = [0u8; BLOCK];
            assert_eq!(v.read_at(f, at(i), &mut buf), Ok(BLOCK), "block {i}");
            assert!(buf.iter().all(|&x| x == 7));
        }
    }
    clean(&mut v);
    for b in (0..13).chain(18..40) {
        assert_eq!(v.csum_get(s + b), Ok(None), "block {b}");
    }
}

/// Random writes and frees over random leftovers and spoiled items, against a
/// model.
#[test]
fn new_checksums_always_win_over_leftovers() {
    let mut rng = Rng(0x9e37);
    for run in 0..200 {
        let mut v = vol(4096, 1024);
        let (base, len) = *v
            .store
            .free_runs()
            .unwrap()
            .iter()
            .max_by_key(|r| r.1)
            .unwrap();
        assert!(len > 700);
        let span = 600;
        v.store.begin().unwrap();
        for _ in 0..rng.below(20) {
            let (s, n) = (rng.below(span), 1 + rng.below(256));
            if rng.below(12) == 0 {
                spoil(&mut v, base + s);
            } else {
                v.csum_insert(base + s, &vec![WRONG; n as usize]).unwrap();
            }
        }
        // Some(None): there must be none. None: what was left, or nothing.
        let mut right = vec![None; span as usize + 300];
        for step in 0..60u32 {
            let s = rng.below(span);
            let n = 1 + rng.below(if step % 3 == 0 { 280 } else { 9 });
            let there = s as usize..(s + n) as usize;
            if rng.below(3) > 0 {
                let crcs: Vec<u32> = (0..n).map(|i| crc32c(&[step as u8, i as u8])).collect();
                v.csum_insert(base + s, &crcs).unwrap();
                for (b, c) in there.zip(crcs) {
                    right[b] = Some(Some(c));
                }
            } else {
                v.store.csum_clear(base + s, n).unwrap();
                right[there].fill(Some(None));
            }
            for (b, c) in right.iter().enumerate() {
                if let Some(c) = c {
                    let got = v.csum_get(base + b as u64);
                    assert_eq!(got, Ok(*c), "run {run} step {step} block {b}");
                }
            }
        }
        v.store.commit((2, 0)).unwrap();
    }
}

/// An item that cannot be decoded, on free blocks, does not make writes fail.
#[test]
fn writes_replace_spoiled_items() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    v.store.begin().unwrap();
    for (s, len) in v.store.free_runs().unwrap() {
        for b in (s..s + len).step_by(100) {
            spoil(&mut v, b);
        }
    }
    v.store.commit((2, 0)).unwrap();
    for i in 0..80u8 {
        let f = v.create(root, &[b'n', b'A' + i], 0o644).unwrap();
        let n = 1 + u64::from(i % 7);
        v.write_at(f, 0, &vec![i; n as usize * BLOCK]).unwrap();
        assert_eq!(bad_blocks(&mut v, f, n, i), [0u64; 0], "file {i}");
    }
}

/// An item that cannot be decoded costs the blocks of its window their
/// checksums, and nothing else: they can be written and freed, and repair
/// computes them again if it may trust the data.
#[test]
fn a_spoiled_item_stops_neither_writes_nor_frees_nor_repair() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 20 * BLOCK]).unwrap();
    let s = disk_start(&mut v, f);
    let same = |b: &u64| Checksums::start(s + b) == Checksums::start(s);
    let lost: Vec<u64> = (0..20).filter(same).collect();
    v.store.begin().unwrap();
    spoil(&mut v, s);
    v.store.commit((2, 0)).unwrap();
    assert_eq!(bad_blocks(&mut v, f, 20, 7), lost);
    let r = v.check();
    assert!(r.problems.iter().any(|p| p.contains("malformed")), "{r:#?}");
    let log = v.repair(RepairOptions::default()).unwrap();
    let removed = |a: &alloc::string::String| a.contains("cannot be decoded");
    assert!(log.actions.iter().any(removed), "{log:#?}");
    assert!(!log.after.ok());
    assert_eq!(bad_blocks(&mut v, f, 20, 7), lost);
    let trust = RepairOptions {
        trust_data: true,
        ..RepairOptions::default()
    };
    assert!(v.repair(trust).unwrap().after.ok());
    assert_eq!(bad_blocks(&mut v, f, 20, 7), [0u64; 0]);

    v.store.begin().unwrap();
    spoil(&mut v, s);
    v.store.commit((3, 0)).unwrap();
    v.write_at(f, 0, &[7; 20 * BLOCK]).unwrap();
    assert_eq!(bad_blocks(&mut v, f, 20, 7), [0u64; 0]);
    let s = disk_start(&mut v, f);
    v.store.begin().unwrap();
    spoil(&mut v, s);
    v.store.commit((4, 0)).unwrap();
    v.unlink(root, b"f").unwrap();
    v.sync().unwrap();
    clean(&mut v);
}

/// A block whose data does not match keeps its checksum: repair never hides
/// that a write was lost.
#[test]
fn repair_does_not_hide_a_lost_write() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 8 * BLOCK]).unwrap();
    let s = disk_start(&mut v, f);
    let mut dev = v.into_dev();
    dev.write_block(s + 3, &[9; BLOCK]).unwrap();
    let mut v = Volume::mount(dev, false, (3, 0)).unwrap();
    for trust_data in [false, true] {
        let opts = RepairOptions {
            trust_data,
            ..RepairOptions::default()
        };
        assert!(!v.repair(opts).unwrap().after.ok());
        assert_eq!(bad_blocks(&mut v, f, 8, 7), [3]);
    }
}

fn again(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    Volume::mount(v.unmount().unwrap(), false, (3, 0)).unwrap()
}

/// A checksum tree that does not exist is an empty one (FORMAT 5), with and
/// without a root item. The first data makes it.
#[test]
fn a_volume_needs_no_checksum_tree() {
    for item_too in [true, false] {
        let mut v = vol(4096, 1024);
        v.store.test_remove_csum_tree(item_too).unwrap();
        assert_eq!(v.store.committed.counts.nodes[3], 0);
        clean(&mut v);
        let mut v = again(v);
        assert!(!v.store.has_csum_tree().unwrap());
        assert!(v.store.volume_nodes().unwrap().complete);
        assert_eq!(v.store.csum_get(100), Ok(None));
        assert_eq!(
            v.store.csum_run(100, 101, &mut Vec::new()),
            Err(NxfsError::Corrupted)
        );
        let root = v.root().unwrap();
        let empty = v.create(root, b"empty", 0o644).unwrap();
        v.fallocate(empty, 0, 0, 5 * BLOCK as u64).unwrap();
        v.sync().unwrap();
        v.unlink(root, b"empty").unwrap();
        v.sync().unwrap();
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
        assert!(!v.store.has_csum_tree().unwrap());
        // A boot reader needs none either.
        let mut sc = crate::engine::boot::BootScratch::default();
        let dev = v.unmount().unwrap();
        let boot = crate::engine::boot::BootVolume::open(&dev, &mut sc).unwrap();
        assert!(boot.lookup(b"/", &mut sc).unwrap().is_dir());

        let mut v = Volume::mount(dev, false, (3, 0)).unwrap();
        let root = v.root().unwrap();
        // What a call that is taken back has made is gone again.
        v.store.begin().unwrap();
        v.csum_insert(300, &[WRONG]).unwrap();
        v.store.abort();
        assert!(!v.store.has_csum_tree().unwrap());
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[7; 13 * BLOCK]).unwrap();
        v.sync().unwrap();
        assert!(v.store.has_csum_tree().unwrap());
        assert_eq!(v.store.committed.counts.nodes[3], 1);
        clean(&mut v);
        let mut v = again(v);
        assert_eq!(bad_blocks(&mut v, f, 13, 7), [0u64; 0]);
        clean(&mut v);
    }
}

/// Data without any checksum tree is damage, which the check names and which is
/// never read as if it were good.
#[test]
fn data_without_a_checksum_tree_is_not_read() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 3 * BLOCK]).unwrap();
    v.sync().unwrap();
    let s = disk_start(&mut v, f);
    v.store.begin().unwrap();
    v.store.csum_clear(s, 3).unwrap();
    v.store.commit((2, 0)).unwrap();
    v.store.test_remove_csum_tree(true).unwrap();
    let mut v = again(v);
    assert_eq!(bad_blocks(&mut v, f, 3, 7), [0, 1, 2]);
    assert!(!v.check().ok());
    // New data is good, and old data can go.
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &[8; 3 * BLOCK]).unwrap();
    v.unlink(root, b"f").unwrap();
    v.sync().unwrap();
    assert_eq!(bad_blocks(&mut v, g, 3, 8), [0u64; 0]);
    clean(&mut v);
}
