// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Joining and removing nodes (FORMAT 5, SPACE 3 and 5).

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::node::Body;
use super::store::{BackRef, ExtentItem, Store};
use super::tests::{HKEY, Rng, UUID};
use crate::storage::{BlockDevice, MemoryDisk};

const TY: u8 = 200;
const T: (u64, u32) = (2000, 0);
type Vol = Volume<MemoryDisk>;

/// Nothing is wrong but that nobody knows the items of these tests.
fn clean(v: &mut Vol) {
    let mut found = v.check().problems;
    found.retain(|p| !p.contains(&format!("ty: {TY}")));
    assert!(found.is_empty(), "{found:#?}");
}

fn key(i: u64) -> Key {
    Key::new(i, TY, 0)
}

/// Neighbours under one parent use more than 3000 bytes together, and so the
/// number of items limits the number of nodes. Returns nodes and height.
fn assert_joined(s: &mut Store<MemoryDisk>, tree: u64) -> (u64, u8) {
    let mut fills = BTreeMap::new();
    let mut parents = Vec::new();
    let (mut items, mut height) = (0, 0);
    s.walk(tree, &mut |block, n| {
        fills.insert(block, u32::from(n.fill()));
        height = height.max(n.level + 1);
        match &n.body {
            Body::Internal(v) => parents.push(v.iter().map(|c| c.1).collect::<Vec<_>>()),
            Body::Leaf(v) => items += v.len() as u64,
        }
        Ok(())
    })
    .unwrap();
    for children in parents {
        for two in children.windows(2) {
            let (a, b) = (fills[&two[0].block], fills[&two[1].block]);
            assert!(a + b > 3000, "{a} + {b} bytes on level {}", two[0].level);
        }
    }
    let nodes = fills.len() as u64;
    assert!(nodes <= items / 18 + 2, "{nodes} nodes with {items} items");
    (nodes, height)
}

/// Extents come and go, one by one, in runs and all at once.
#[test]
fn neighbours_in_the_extent_tree_never_fit_together() {
    let mut s = Store::format_with(MemoryDisk::new(40_000), UUID, HKEY, 1000, 4096).unwrap();
    let mut rng = Rng(0x51_7cc1_b727);
    let mut there: Vec<u64> = Vec::new();
    let mut highest = 0;
    for round in 0..90u64 {
        s.begin().unwrap();
        let grows = round % 30 < 14;
        for _ in 0..rng.below(1500) {
            if grows {
                let owner = BackRef::Data {
                    subvol: FIRST_SUBVOL,
                    ino: ROOT_INO,
                    offset: 0,
                };
                there.push(s.alloc_data(1, None, owner).unwrap().0);
            } else if !there.is_empty() {
                // Neighbours in the list are neighbours on the disk, as a rule.
                let from = rng.below(there.len() as u64) as usize;
                let n = [1, 1, 1, 200][rng.below(4) as usize].min(there.len() - from);
                for block in there.drain(from..from + n) {
                    s.free_blocks(block, 1).unwrap();
                }
            }
        }
        s.commit(T).unwrap();
        let (_, height) = assert_joined(&mut s, EXTENT_TREE);
        highest = highest.max(height);
        if round % 10 == 9 {
            s = Store::mount(s.into_dev(), false).unwrap();
        }
    }
    assert_eq!(highest, 3);
}

/// Items of a subvolume tree come and go in runs, with and without snapshots.
#[test]
fn nodes_become_empty_beside_shared_ones() {
    let mut v = vol(16_384, 1024);
    let mut rng = Rng(0xa076_1d64_78bd);
    let mut model = BTreeMap::new();
    let mut snapshots = Vec::new();
    for round in 0..120u64 {
        v.store.begin().unwrap();
        for _ in 0..rng.below(6) {
            let from = rng.below(2000);
            let run = from..from + [1, 5, 60, 400][rng.below(4) as usize];
            // Fewer and fewer in the second half.
            if rng.below(120) > round {
                for i in run {
                    let b = vec![i as u8; rng.below(600) as usize];
                    v.store.insert(FIRST_SUBVOL, key(i), &b).unwrap();
                    model.insert(key(i), b);
                }
            } else {
                for i in run {
                    let was = model.remove(&key(i)).is_some();
                    assert_eq!(v.store.delete(FIRST_SUBVOL, &key(i)).unwrap(), was);
                }
            }
        }
        v.store.commit(T).unwrap();
        assert_items(&mut v, FIRST_SUBVOL, &model);
        if round % 7 == 3 {
            let name = format!("s{round}");
            let id = v.snapshot(name.as_bytes(), true).unwrap();
            snapshots.push((id, model.clone()));
        }
        if round % 11 == 10 {
            let i = rng.below(snapshots.len() as u64) as usize;
            v.delete_subvol(snapshots.remove(i).0).unwrap();
            while v.reclaim(100).unwrap() > 0 {}
        }
        if round % 5 == 4 {
            clean(&mut v);
        }
    }
    for (id, was) in &snapshots {
        assert_items(&mut v, *id, was);
    }
    let left: Vec<Key> = model.into_keys().collect();
    v.store.begin().unwrap();
    for k in left {
        assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
    }
    v.store.commit(T).unwrap();
    clean(&mut v);
    assert_eq!(v.store.root_of(FIRST_SUBVOL).unwrap().level, 0);
}

fn assert_items(v: &mut Vol, tree: u64, model: &BTreeMap<Key, Vec<u8>>) {
    let mut got = v.store.range(tree, Key::MIN, Key::MAX, usize::MAX).unwrap();
    got.retain(|(k, _)| k.ty == TY);
    assert!(got.iter().map(|(k, b)| (k, b)).eq(model), "tree {tree}");
}

/// The children of the root of the first subvolume: block and first key.
fn children(v: &mut Vol) -> Vec<(u64, Key)> {
    let root = v.store.root_of(FIRST_SUBVOL).unwrap();
    let mut found = Vec::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |block, n| {
            if let Body::Internal(c) = &n.body
                && block == root.block
            {
                found = c.iter().map(|(k, p)| (p.block, *k)).collect();
            }
            Ok(())
        })
        .unwrap();
    found
}

fn change(v: &mut Vol, gone: &[u64], new: &[(u64, usize)]) {
    v.store.begin().unwrap();
    for &i in gone {
        assert!(v.store.delete(FIRST_SUBVOL, &key(i)).unwrap());
    }
    for &(i, len) in new {
        let b = vec![i as u8; len];
        v.store.insert(FIRST_SUBVOL, key(i), &b).unwrap();
    }
    v.store.commit(T).unwrap();
}

/// A tree of two leaves: the first with the root directory and the keys 990 to
/// 1001, the second with 1002 to 1004. The first is nearly full.
fn two_leaves(v: &mut Vol) {
    change(v, &[], &[(990, 400), (991, 400), (992, 400)]);
    let big: Vec<_> = (1000..1005).map(|i| (i, 1000)).collect();
    change(v, &[], &big);
    let c = children(v);
    assert_eq!((c.len(), c[1].1), (2, key(1002)));
}

/// The last child is not copied to become the root. The next change does it, and
/// does not copy the root.
#[test]
fn a_root_with_one_child_stays_until_the_next_change() {
    for shared in [false, true] {
        let mut v = vol(4096, 1024);
        two_leaves(&mut v);
        let last = children(&mut v)[0].0;
        change(&mut v, &[1002, 1003, 1004], &[]);
        assert_eq!(children(&mut v), [(last, Key::MIN)]);
        clean(&mut v);
        let root = v.store.root_of(FIRST_SUBVOL).unwrap();
        assert_eq!(root.level, 1);
        let snapshot = shared.then(|| v.snapshot(b"s", true).unwrap());
        // It belongs behind the last key that the leaf was made for.
        change(&mut v, &[992], &[(5000, 100)]);
        assert_eq!(v.store.root_of(FIRST_SUBVOL).unwrap().level, 0);
        clean(&mut v);
        let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
        for (i, there) in [(991, true), (992, false), (1001, true), (5000, true)] {
            let got = v.store.get(FIRST_SUBVOL, &key(i)).unwrap();
            assert_eq!(got.is_some(), there, "{i}");
        }
        if let Some(s) = snapshot {
            assert_eq!(v.store.root_of(s).unwrap().level, 1);
            assert!(v.store.get(s, &key(992)).unwrap().is_some());
            assert!(v.store.get(s, &key(5000)).unwrap().is_none());
            v.delete_subvol(s).unwrap();
            while v.reclaim(100).unwrap() > 0 {}
            clean(&mut v);
        }
    }
}

/// A neighbour that cannot be read stays where it is: the change does not fail.
#[test]
fn a_neighbour_is_joined_if_it_can_be_read() {
    for damaged in [false, true] {
        let mut v = vol(4096, 1024);
        two_leaves(&mut v);
        change(&mut v, &[1003, 1004], &[]);
        let c = children(&mut v);
        assert_eq!(c.len(), 2, "too much for one");
        let mut dev = v.into_dev();
        if damaged {
            dev.write_block(c[1].0, &[7; BLOCK]).unwrap();
        }
        let mut v = Volume::mount(dev, false, T).unwrap();
        change(&mut v, &[990, 991, 992, 1000], &[]);
        if damaged {
            assert_eq!(v.store.root_of(FIRST_SUBVOL).unwrap().level, 1);
            assert!(v.store.get(FIRST_SUBVOL, &key(1002)).is_err());
        } else {
            assert_eq!(v.store.root_of(FIRST_SUBVOL).unwrap().level, 0);
            assert!(v.store.get(FIRST_SUBVOL, &key(1002)).unwrap().is_some());
            clean(&mut v);
        }
    }
}

/// Items come and go in one place for a while, so that a leaf splits beside a small
/// one: each half may fit together with its neighbour.
#[test]
fn both_halves_of_a_split_node_are_joined() {
    let mut s = Store::format_with(MemoryDisk::new(40_000), UUID, HKEY, 1000, 4096).unwrap();
    let item = ExtentItem {
        refcount: 1,
        flags: 0,
        generation: 1,
        backref: BackRef::Encrypted { subvol: 300 },
        crc: 0,
    }
    .encode();
    let mut rng = Rng(0x2b_99d1);
    s.begin().unwrap();
    let mut there = alloc::collections::BTreeSet::new();
    let mut highest = 0;
    for _ in 0..600 {
        let from = 1_000_000 + rng.below(3000);
        let grows = rng.below(100) < if there.len() < 600 { 65 } else { 35 };
        for _ in 0..rng.below(60) {
            let at = from + rng.below(60);
            let k = Key::new(at, T_EXTENT, 1);
            if grows && there.insert(at) {
                s.insert(EXTENT_TREE, k, &item).unwrap();
            } else if !grows && there.remove(&at) {
                s.delete(EXTENT_TREE, &k).unwrap();
            }
            let (_, height) = assert_joined(&mut s, EXTENT_TREE);
            highest = highest.max(height);
        }
    }
    assert!(highest >= 2);
    s.abort();
}
