// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A pointer proves its node (FORMAT 4 and 5): the CRC in it is that of the
//! node, so a perfect node that is not the right one is refused. Each test
//! puts such a node on the device, or lets one node have two parents.

use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::node::{HEADER_LEN, INTERNAL_ENTRY};
use super::pool_test_help::*;
use super::relink::relink_disk;
use crate::error::NxfsError;
use crate::format::node::seal_node;
use crate::storage::{BlockDevice, MemoryDisk};

const BLOCKS: usize = 8192;
const NOW: (u64, u32) = (5000, 0);

fn read(d: &MemoryDisk, block: u64) -> [u8; BLOCK] {
    let mut b = [0; BLOCK];
    d.read_block(block, &mut b).unwrap();
    b
}

/// The same node with other contents, and right in itself.
fn change(d: &mut MemoryDisk, block: u64, change: impl FnOnce(&mut [u8; BLOCK])) {
    let mut b = read(d, block);
    change(&mut b);
    seal_node(&mut b);
    d.write_block(block, &b).unwrap();
}

fn name(i: u32) -> Vec<u8> {
    alloc::format!("a file with the number {i:05}").into_bytes()
}

/// A volume whose first subvolume has a tree of two levels or more.
fn with_files(count: u32) -> Volume<MemoryDisk> {
    let mut v = vol(BLOCKS, 2048);
    let root = v.root().unwrap();
    for i in 0..count {
        let f = v.create(root, &name(i), 0o644).unwrap();
        v.write_at(f, 0, &i.to_le_bytes()).unwrap();
    }
    v.sync().unwrap();
    v
}

fn all_there(v: &mut Volume<MemoryDisk>, numbers: impl Iterator<Item = u32>) {
    let root = v.root().unwrap();
    for i in numbers {
        let f = v.lookup(root, &name(i)).unwrap();
        let mut b = [0; 4];
        assert_eq!(v.read_at(f, 0, &mut b), Ok(4), "{i}");
        assert_eq!(u32::from_le_bytes(b), i);
    }
}

/// The leaf with the inode of the root folder: never the root of its tree.
fn first_leaf(v: &mut Volume<MemoryDisk>) -> u64 {
    let mut found = None;
    v.store
        .walk(FIRST_SUBVOL, &mut |block, n| {
            if n.is_leaf() && n.low == Key::MIN {
                found = Some(block);
            }
            Ok(())
        })
        .unwrap();
    let block = found.unwrap();
    assert_ne!(block, v.store.root_of(FIRST_SUBVOL).unwrap().block);
    block
}

/// The volume is mounted, its first folder cannot be read, and `check` names
/// the node.
fn leaf_is_damaged(d: MemoryDisk, block: u64) {
    let mut v = Volume::mount(d, false, NOW).unwrap();
    let found = v.root().and_then(|r| v.lookup(r, &name(0)));
    assert_eq!(found.err(), Some(NxfsError::Corrupted));
    let r = v.check();
    let named = alloc::format!("damaged node {block} ");
    let problems = &r.problems;
    assert!(problems.iter().any(|p| p.contains(&named)), "{problems:#?}");
}

/// The last commit was reported, but one of its nodes never arrived: the
/// block still has the node of before, with a perfect CRC. (Its generation is
/// older here; in the next test nothing but the CRC can tell.)
#[test]
fn a_write_that_was_lost_is_found() {
    let before = with_files(200).unmount().unwrap();
    let mut v = Volume::mount(before.clone(), false, NOW).unwrap();
    let root = v.root().unwrap();
    v.setattr(root, Some(0o700), None, None, None, None)
        .unwrap();
    v.sync().unwrap();
    let block = first_leaf(&mut v);
    let mut d = v.unmount().unwrap();
    d.write_block(block, &read(&before, block)).unwrap();
    leaf_is_damaged(d, block);
}

/// Same address, generation, level, owner, limits, and a right CRC: only the
/// pointer knows that it is another node.
#[test]
fn a_perfect_node_that_the_pointer_does_not_name_is_refused() {
    let mut v = with_files(200);
    let block = first_leaf(&mut v);
    let mut d = v.unmount().unwrap();
    // A reserved byte: this version does not look at it.
    change(&mut d, block, |b| b[51] ^= 1);
    leaf_is_damaged(d.clone(), block);
    // With the CRC in all pointers up to the slot it is the right one again.
    relink_disk(&mut d, BLOCKS as u64);
    let mut v = Volume::mount(d, false, NOW).unwrap();
    let root = v.root().unwrap();
    v.lookup(root, &name(0)).unwrap();
}

/// The same with the root of the only subvolume: it is damaged, but no older commit is
/// shown for it (FORMAT 3.3, step 5).
#[test]
fn a_root_that_the_pointer_does_not_name_is_refused() {
    let mut v = with_files(3);
    let block = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    let mut d = v.unmount().unwrap();
    change(&mut d, block, |b| b[BLOCK - 1] ^= 1);
    let mut v = Volume::mount(d, false, NOW).unwrap();
    assert!(v.mounted_fallback().is_none());
    let seen = v.root().and_then(|r| v.lookup(r, &name(0)));
    assert_eq!(seen.err(), Some(NxfsError::Corrupted));
    assert!(!v.check().ok());
}

/// The same on one member of a mirror: the right copy is used, and the other
/// one written again.
#[test]
fn a_mirror_uses_the_copy_that_the_pointer_names() {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let root = v.root().unwrap();
    v.create(root, b"file", 0o644).unwrap();
    v.sync().unwrap();
    let block = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    for member in [0, 1] {
        let at = v.store.dev.place_on(member, block).unwrap();
        let good = closed(v);
        let mut members = good.clone();
        change(&mut members[member], at, |b| b[BLOCK - 1] ^= 1);
        let mut other = mount(members, false);
        let root = other.root().unwrap();
        other.lookup(root, b"file").unwrap();
        assert_eq!(bad_copies(&mut other).len(), 1);
        let r = other.scrub().unwrap();
        assert_eq!((r.bad, r.healed, r.unrecoverable), (1, 1, 0), "{r:?}");
        let r = other.scrub().unwrap();
        assert_eq!((r.bad, r.unrecoverable), (0, 0), "{r:?}");
        assert_eq!(bad_copies(&mut other).len(), 0);
        let r = other.check();
        assert!(r.ok(), "{:#?}", r.problems);
        v = mount(good, false);
    }
}

/// `fill` in a pointer hides nothing, so the node is read; `check` says it.
#[test]
fn check_compares_fill_with_the_node() {
    let mut v = with_files(200);
    clean(&mut v);
    let root = v.store.root_of(FIRST_SUBVOL).unwrap();
    assert!(root.level > 0 && root.fill == 0, "{root:?}");
    let mut d = v.unmount().unwrap();
    let mut child = 0;
    change(&mut d, root.block, |b| {
        let at = HEADER_LEN + INTERNAL_ENTRY + KEY_LEN;
        child = get_u64(b, at);
        b[at + 22] ^= 1;
    });
    relink_disk(&mut d, BLOCKS as u64);
    let mut v = Volume::mount(d, false, NOW).unwrap();
    let r = v.check();
    // (The other one: the root can be shared, so its extent item has its CRC, too.)
    let crc = |p: &alloc::string::String| p.contains(&alloc::format!("extent {}: CRC", root.block));
    let n = r.problems.iter().filter(|p| !crc(p)).count();
    assert_eq!(n, 1, "{:#?}", r.problems);
    let named = alloc::format!("node {child} uses");
    assert!(r.problems[0].contains(&named), "{:#?}", r.problems);
    all_there(&mut v, 0..200);
}

/// A subvolume is changed and becomes the origin of a snapshot before the
/// next commit: two items in the root tree get the pointer to one new node.
#[test]
fn a_snapshot_of_what_was_just_written() {
    let mut v = with_files(100);
    let mut d = v.unmount().unwrap();
    for round in 0..4 {
        v = Volume::mount(d, false, NOW).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, &name(100 + round), 0o644).unwrap();
        v.write_at(f, 0, &(100 + round).to_le_bytes()).unwrap();
        let label = alloc::format!("s{round}");
        let id = v.snapshot(label.as_bytes(), true).unwrap();
        v.unlink(root, &name(round)).unwrap();
        v.sync().unwrap();
        clean(&mut v);
        // From the device, not from the cache.
        d = v.unmount().unwrap();
        v = Volume::mount(d, false, NOW).unwrap();
        clean(&mut v);
        all_there(&mut v, round + 1..101 + round);
        v.select_subvol(id).unwrap();
        all_there(&mut v, round..101 + round);
        d = v.unmount().unwrap();
    }
}

/// A node that two trees share can be responsible for more keys in one of
/// them, after its neighbour there was removed. Each tree reads it with its
/// own limits, in any order, with and without the cache.
#[test]
fn a_shared_node_has_the_limits_of_each_tree() {
    const COUNT: u32 = 600;
    let mut v = with_files(COUNT);
    let id = v.snapshot(b"all", true).unwrap();
    let root = v.root().unwrap();
    let stays = |i: u32| i % 60 < 5;
    for i in (0..COUNT).filter(|&i| !stays(i)) {
        v.unlink(root, &name(i)).unwrap();
    }
    v.sync().unwrap();
    for mounted_again in [false, true] {
        if mounted_again {
            v = Volume::mount(v.unmount().unwrap(), false, NOW).unwrap();
        }
        for _ in 0..2 {
            v.select_subvol(FIRST_SUBVOL).unwrap();
            all_there(&mut v, (0..COUNT).filter(|&i| stays(i)));
            let root = v.root().unwrap();
            for i in (0..COUNT).filter(|&i| !stays(i)) {
                let r = v.lookup(root, &name(i));
                assert_eq!(r.err(), Some(NxfsError::NotFound), "{i}");
            }
            v.select_subvol(id).unwrap();
            all_there(&mut v, 0..COUNT);
        }
        clean(&mut v);
    }
    // Changes in the shared nodes, and the snapshot stays as it was.
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let root = v.root().unwrap();
    for i in (0..COUNT).filter(|&i| i % 60 == 30) {
        let f = v.create(root, &name(i), 0o644).unwrap();
        v.write_at(f, 0, &i.to_le_bytes()).unwrap();
    }
    v.sync().unwrap();
    v = Volume::mount(v.unmount().unwrap(), false, NOW).unwrap();
    all_there(&mut v, (0..COUNT).filter(|&i| stays(i) || i % 60 == 30));
    v.select_subvol(id).unwrap();
    all_there(&mut v, 0..COUNT);
    clean(&mut v);
}
