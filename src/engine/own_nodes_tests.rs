// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The nodes of the volume's own trees have no extent items (FORMAT 7): whoever
//! needs them all finds them by a walk from the slot.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool::{Pool, PoolShape};
use super::pool_test_help::*;
use super::store::{BackRef, EXT_META, ExtentItem, RangeSet};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const T: (u64, u32) = (5, 0);

fn fill<D: BlockDevice>(v: &mut Volume<D>, files: u8) {
    let root = v.root().unwrap();
    for i in 0..files {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![i; 30 * BLOCK]).unwrap();
    }
    v.sync().unwrap();
    clean(v);
}

/// The nodes as (block, tree, level).
fn nodes<D: BlockDevice>(v: &mut Volume<D>) -> Vec<(u64, u64, u8)> {
    let found = v.store.volume_nodes().unwrap();
    assert!(found.complete);
    found
        .nodes
        .iter()
        .map(|n| (n.block, n.tree, n.level))
        .collect()
}

fn root_of<D: BlockDevice>(v: &mut Volume<D>, tree: u64) -> (u64, u8) {
    let all = nodes(v).into_iter().filter(|n| n.1 == tree);
    let top = all.max_by_key(|n| n.2).unwrap();
    (top.0, top.2)
}

fn put_item(v: &mut Volume<MemoryDisk>, at: (u64, u64), item: &ExtentItem) {
    let key = Key::new(at.0, T_EXTENT, at.1);
    v.store.begin().unwrap();
    v.store.insert(EXTENT_TREE, key, &item.encode()).unwrap();
    v.store.commit(T).unwrap();
}

fn node_item(tree: u64, level: u8) -> ExtentItem {
    ExtentItem {
        refcount: 1,
        flags: EXT_META,
        generation: 1,
        backref: BackRef::Meta { owner: tree, level },
        crc: 0,
    }
}

#[test]
fn the_walk_finds_the_nodes_that_the_slot_counts() {
    let mut v = vol(8192, 1024);
    fill(&mut v, 60);
    let all = nodes(&mut v);
    let mut counts = v.store.committed.counts;
    for tree in 1..=6 {
        let there = all.iter().filter(|n| n.1 == tree).count() as u64;
        assert_eq!(*counts.of(tree).unwrap(), there, "tree {tree}");
    }
    assert!(counts.nodes[3] > 3, "{counts:?}");
    // None of them has an extent item.
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    for (k, _) in items.unwrap() {
        let inside = |n: &&(u64, u64, u8)| (k.objectid..k.objectid + k.offset).contains(&n.0);
        assert_eq!(all.iter().find(inside), None);
    }
}

/// An item that covers only such a node or a bitmap goes, and the block stays
/// in use.
#[test]
fn repair_removes_extent_items_of_blocks_that_have_none() {
    for salvage in [false, true] {
        let mut v = vol(4096, 1024);
        fill(&mut v, 40);
        let (csums, level) = root_of(&mut v, CSUM_TREE);
        let (bitmap, len) = v.store.fixed_runs().unwrap()[1];
        put_item(&mut v, (csums, 1), &node_item(CSUM_TREE, level));
        put_item(&mut v, (bitmap, len), &node_item(FIRST_SUBVOL, 0));
        let found = v.check().problems;
        assert!(found.iter().any(|p| p.contains("whose nodes have no")));
        assert!(found.iter().any(|p| p.contains("double allocation")));
        let opts = RepairOptions {
            salvage,
            ..RepairOptions::default()
        };
        let log = v.repair(opts).unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
        assert!(log.actions.iter().any(|a| a.contains("removed 2 extent")));
        assert_eq!(root_of(&mut v, CSUM_TREE).0, csums);
        let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
        clean(&mut v);
        fill_more(&mut v);
    }
}

fn fill_more(v: &mut Volume<MemoryDisk>) {
    let root = v.root().unwrap();
    let f = v.create(root, b"more", 0o644).unwrap();
    let _ = v.write_at(f, 0, &vec![3; 3000 * BLOCK]);
    v.sync().unwrap();
    clean(v);
}

/// One that covers something else, too, stops the repair: nobody knows whose
/// blocks they are.
#[test]
fn repair_stops_at_an_item_that_covers_a_node_and_more() {
    let mut v = vol(4096, 1024);
    fill(&mut v, 40);
    let (csums, _) = root_of(&mut v, CSUM_TREE);
    let item = ExtentItem {
        flags: super::store::EXT_DATA,
        backref: BackRef::Data {
            subvol: FIRST_SUBVOL,
            ino: 300,
            offset: 0,
        },
        ..node_item(0, 0)
    };
    // (No other node of the volume may be there.)
    let own: Vec<u64> = nodes(&mut v).iter().map(|n| n.0).collect();
    let from = if own.contains(&(csums + 1)) {
        csums - 1
    } else {
        csums
    };
    put_item(&mut v, (from, 2), &item);
    for salvage in [false, true] {
        let opts = RepairOptions {
            salvage,
            ..RepairOptions::default()
        };
        let generation = v.store.committed.generation;
        let log = v.repair(opts).unwrap();
        assert!(!log.after.ok());
        assert!(log.refused.iter().any(|r| r.contains("overlap")));
        assert_eq!(v.store.committed.generation, generation, "{log:#?}");
    }
}

/// The CRC in the extent item of a node is that of the pointers to it.
#[test]
fn check_and_repair_compare_the_crc_of_nodes() {
    let mut v = vol(4096, 1024);
    fill(&mut v, 40);
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let nodes: Vec<(Key, ExtentItem)> = items
        .unwrap()
        .iter()
        .map(|(k, x)| (*k, ExtentItem::decode(k, x).unwrap()))
        .filter(|(_, i)| i.is_node())
        .collect();
    assert!(nodes.len() > 2);
    for (k, i) in &nodes {
        let mut b = [0; BLOCK];
        v.store.dev.read_block(k.objectid, &mut b).unwrap();
        assert_eq!(get_u32(&b, 4), i.crc, "{k:?}");
    }
    let (k, good) = nodes[1];
    let bad = ExtentItem {
        crc: good.crc ^ 1,
        ..good
    };
    put_item(&mut v, (k.objectid, k.offset), &bad);
    let found = v.check().problems;
    assert!(found.len() == 1 && found[0].contains("CRC"), "{found:?}");
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert!(log.actions.iter().any(|a| a.contains("CRC corrected")));
}

/// What an older slot needs is not given out at once, also the nodes that have
/// no extent items: a mount can still fall back to it.
#[test]
fn the_nodes_of_the_older_slot_are_held_after_a_mount() {
    let mut v = vol(8192, 1024);
    fill(&mut v, 60);
    let before = nodes(&mut v);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f8").unwrap();
    v.write_at(f, 0, &[0x77; 5 * BLOCK]).unwrap();
    v.sync().unwrap();
    let now: Vec<u64> = nodes(&mut v).iter().map(|n| n.0).collect();
    let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
    let held = v.store.test_held_ranges().clone();
    let gone: Vec<_> = before.iter().filter(|n| !now.contains(&n.0)).collect();
    for tree in [ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE] {
        assert!(gone.iter().any(|n| n.1 == tree), "tree {tree}: {gone:?}");
    }
    for n in gone {
        assert!(held.contains_any(n.0, n.0 + 1), "{n:?}");
    }
    clean(&mut v);
}

/// A leaf of the group tree is damaged: nothing tells which blocks of the older commits
/// are free. They could not be held, so nothing is written, not even a slot, and the
/// volume can only be read.
#[test]
fn a_mount_with_a_damaged_leaf_of_groups_can_only_be_read() {
    let mut v = vol(256 * 120, 256);
    fill(&mut v, 60);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f8").unwrap();
    v.write_at(f, 0, &[0x77; 5 * BLOCK]).unwrap();
    v.sync().unwrap();
    let all = super::repair_lost_tests::leaves(&mut v, GROUP_TREE);
    assert!(all.len() > 1);
    let last = all.last().unwrap().0;
    let mut dev = v.into_dev();
    dev.write_block(last, &[0x33; BLOCK]).unwrap();
    let before = dev.clone();
    let same = |dev: &MemoryDisk| {
        let (mut a, mut b) = ([0; BLOCK], [0; BLOCK]);
        (0..256 * 120).all(|n| {
            before.read_block(n, &mut a).unwrap();
            dev.read_block(n, &mut b).unwrap();
            a == b
        })
    };
    // Writable at once, or read-only first.
    for read_only in [false, true] {
        let mut v = Volume::mount(dev.clone(), read_only, T).unwrap();
        assert!(v.is_read_only());
        let why = (!read_only).then_some(&WhyReadOnly::GroupsUnread);
        assert_eq!(v.why_read_only(), why);
        assert!(v.remount(false, T).is_err());
        assert!(!v.is_aborted(), "no change is lost");
        let first = v.default_subvol().unwrap();
        v.select_subvol(first).unwrap();
        let mut got = [0; 5 * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut got).unwrap(), got.len());
        assert!(got.iter().all(|&b| b == 0x77));
        let r = v.create(root, b"new", 0o644);
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        assert!(!v.check().ok());
        let r = v.repair(RepairOptions::default());
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        assert!(same(&v.unmount().unwrap()));
    }
}

/// Overwrite `block` on the first `copies` members that have it.
fn spoil(v: &mut Volume<Pool<MemoryDisk>>, block: u64, copies: usize) {
    let pool = &mut v.store.dev;
    let at: Vec<_> = (0..pool.members.len())
        .filter_map(|m| Some((m, pool.place_on(m, block)?)))
        .collect();
    for &(m, b) in at.iter().take(copies) {
        let dev = pool.members[m].dev.as_mut().unwrap();
        dev.write_block(b, &[0x33; BLOCK]).unwrap();
    }
}

/// The same in a pool where both copies of the leaf are damaged: it can still be read.
#[test]
fn a_pool_with_a_damaged_leaf_of_groups_can_only_be_read() {
    let devs = (0..2).map(|_| MemoryDisk::new(600_000)).collect();
    let shape = PoolShape::of(PROFILE_MIRROR2, 2048).unwrap();
    let mut v = Volume::format_pool(devs, &shape, UUID, HKEY, MADE, 0).unwrap();
    let mut files = 0;
    while super::repair_lost_tests::leaves(&mut v, GROUP_TREE).len() < 2 {
        let root = v.root().unwrap();
        let f = v
            .create(root, format!("g{files}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[files; 5 * BLOCK]).unwrap();
        // (Many groups, but little data.)
        v.fallocate(f, 0, 0, 8000 * BLOCK as u64).unwrap();
        v.sync().unwrap();
        files += 1;
    }
    let all = super::repair_lost_tests::leaves(&mut v, GROUP_TREE);
    spoil(&mut v, all.last().unwrap().0, 2);
    let devs = v.into_dev().into_devices();
    for read_only in [false, true] {
        let mut v = mount(devs.clone(), read_only);
        assert!(v.is_read_only());
        let why = (!read_only).then_some(&WhyReadOnly::GroupsUnread);
        assert_eq!(v.why_read_only(), why);
        let root = v.root().unwrap();
        for i in 0..files {
            let f = v.lookup(root, format!("g{i}").as_bytes()).unwrap();
            let mut got = [0; 5 * BLOCK];
            assert_eq!(v.read_at(f, 0, &mut got).unwrap(), got.len());
            assert!(got.iter().all(|&b| b == i));
        }
        let r = v.create(root, b"new", 0o644);
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        assert_eq!(v.store.data_available(), v.store.growable());
    }
}

/// Scrub heals them, and a new member gets them.
#[test]
fn scrub_and_a_new_member_have_the_nodes_of_the_volume() {
    for profile in [PROFILE_MIRROR2, PROFILE_RAIDZ1] {
        let mut v = new_pool(3, profile);
        fill(&mut v, 60);
        let all = nodes(&mut v);
        for tree in [ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE, DEVICE_TREE] {
            assert!(all.iter().any(|n| n.1 == tree), "{tree}");
        }
        all.iter().for_each(|n| spoil(&mut v, n.0, 1));
        let r = v.scrub().unwrap();
        let n = all.len() as u64;
        assert_eq!((r.bad, r.healed, r.unrecoverable), (n, n, 0), "{r:?}");
        assert_eq!(v.scrub().unwrap().bad, 0);
        for m in 0..3 {
            let mut members = closed(v);
            members[m] = emptied(&members[m]);
            v = mount(members, false);
            assert_eq!(rebuild(&mut v).lost, 0);
        }
        // (Read from the devices: every copy of every node.)
        sound(&mut v, "rebuilt");
    }
}

/// A node that cannot be read hides those below it. Then everything in use is
/// copied, whether it is known or not.
#[test]
fn a_rebuild_passes_over_nothing_below_a_damaged_node() {
    let mut v = new_pool(3, PROFILE_MIRROR2);
    fill(&mut v, 60);
    let known = nodes(&mut v);
    let (top, level) = root_of(&mut v, CSUM_TREE);
    assert!(level > 0);
    spoil(&mut v, top, 3);
    // (A mount would not take a commit with such a root.)
    v.store.test_node_cache().clear();
    v.store.test_forget_volume_nodes();
    assert!(!v.store.volume_nodes().unwrap().complete);
    let mut got = RangeSet::default();
    let end = v.store.data_end();
    let all = v.store.unexplained(0, end, RangeSet::default()).unwrap();
    all.iter().for_each(|e| got.insert(e.0, e.1));
    for n in known {
        assert!(got.contains_any(n.0, n.0 + 1), "{n:?}");
    }
}
