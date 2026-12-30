// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! When repair must stop before it writes anything, and what it must not take for
//! something that can go (REPAIR 3, steps 1 and 5; 4.1).

use alloc::string::String;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::node::Body;
use super::repair_lost_tests::{hurt, leaves};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn sample(n: usize) -> Vol {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    for i in 0..n {
        let f = v
            .create(root, alloc::format!("f{i:03}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; BLOCK]).unwrap();
        v.set_xattr(f, b"user.v", &[i as u8; 900], 0).unwrap();
    }
    clean(&mut v);
    v
}

/// Damage: change the trees as `f` says, in one commit.
fn change(v: &mut Vol, f: impl FnOnce(&mut Vol)) {
    v.store.begin().unwrap();
    f(v);
    v.store.commit((1, 0)).unwrap();
}

fn bytes(d: &MemoryDisk) -> Vec<[u8; BLOCK]> {
    (0..d.total_blocks())
        .map(|b| {
            let mut buf = [0; BLOCK];
            d.read_block(b, &mut buf).unwrap();
            buf
        })
        .collect()
}

/// Repair, with and without salvage, stops for `why` and writes nothing.
fn stops(v: Vol, why: &str) {
    let d = v.into_dev();
    let before = bytes(&d);
    for opts in [RepairOptions::default(), SALVAGE] {
        let mut v = Volume::mount(d.clone(), false, (6, 0)).unwrap();
        let log = v.repair(opts).unwrap();
        let said = log.refused.iter().any(|l| l.contains(why));
        assert!(said && log.actions.is_empty(), "{why}: {log:#?}");
        let after = bytes(&v.into_dev());
        assert!(before == after, "{why}: something was written");
    }
}

/// The root node of the selected subvolume and its children.
fn root_node(v: &mut Vol) -> (u64, Vec<u64>) {
    let mut all = Vec::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if let Body::Internal(c) = &n.body {
                all.push((b, c.iter().map(|(_, p)| p.block).collect()));
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(all.len(), 1, "a tree of two levels");
    all.remove(0)
}

#[test]
fn an_extent_item_with_another_type_stops_it() {
    for ty in [40, 200, T_CSUM] {
        let mut v = sample(3);
        let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, 9).unwrap();
        let (k, item) = items[1].clone();
        change(&mut v, |v| {
            v.store.delete(EXTENT_TREE, &k).unwrap();
            let k = Key::new(k.objectid, ty, k.offset);
            v.store.insert(EXTENT_TREE, k, &item).unwrap();
        });
        stops(v, "does not belong there");
    }
}

/// Also if a damaged inner node could be put back where it stood: another extent has
/// that place too.
#[test]
fn extents_that_overlap_stop_it_before_a_node_is_put_back() {
    let mut v = sample(60);
    let (root, _) = root_node(&mut v);
    let (k, item) = v.store.extent_containing(root).unwrap();
    change(&mut v, |v| {
        let k = Key::new(k.objectid, T_EXTENT, 2);
        v.store.insert(EXTENT_TREE, k, &item).unwrap();
    });
    let mut v = hurt(v, &[root]);
    let before = bytes(&v.store.dev);
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.refused[0].contains("overlap"), "{log:#?}");
    assert!(before == bytes(&v.into_dev()), "something was written");
}

/// An extent item whose key cannot be right names no block: it goes, and stops nothing.
#[test]
fn an_impossible_extent_item_is_removed() {
    for (start, len) in [(u64::MAX, 7), (3, 1), (8190, 5), (100, 0)] {
        let mut v = sample(3);
        let (_, item) = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, 1).unwrap()[0].clone();
        let k = Key::new(start, T_EXTENT, len);
        std::println!("({start}, {len})");
        change(&mut v, |v| v.store.insert(EXTENT_TREE, k, &item).unwrap());
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "({start}, {len}): {log:#?}");
        assert_eq!(v.store.get(EXTENT_TREE, &k), Ok(None));
    }
}

/// The inode of a file with a mark cannot be decoded: nothing says that it is deleted.
#[test]
fn a_marked_inode_that_cannot_be_read_stays() {
    let mut v = sample(3);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f001").unwrap();
    change(&mut v, |v| {
        v.store.mark_set(FIRST_SUBVOL, f.ino).unwrap();
        let k = Key::new(f.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &[1; 9]).unwrap();
    });
    v.reclaim_on_request = true;
    let log = v.repair(RepairOptions::default()).unwrap();
    let said = |l: &String| l.contains("may be a mistake");
    assert!(log.refused.iter().any(said), "{log:#?}");
    let k = Key::new(f.ino, T_EXTENT_DATA, 0);
    assert!(v.store.get(FIRST_SUBVOL, &k).unwrap().is_some());
}

/// A file has lost its links and one directory item, and the other one has another type
/// now: the mark does not make it a deleted one.
#[test]
fn a_name_with_another_type_protects_a_marked_file() {
    let mut v = sample(3);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f001").unwrap();
    let all = v
        .store
        .range(FIRST_SUBVOL, Key::MIN, Key::MAX, 999)
        .unwrap();
    change(&mut v, |v| {
        for (k, item) in &all {
            let is_name = match k.ty {
                T_DIR_INDEX => decode_index(item).unwrap().0 == f.ino,
                T_DIR_HASH => decode_hash(item).unwrap().1.iter().any(|e| e.ino == f.ino),
                T_INODE_REF => k.objectid == f.ino,
                _ => false,
            };
            if is_name {
                v.store.delete(FIRST_SUBVOL, k).unwrap();
            }
            if is_name && k.ty == T_DIR_INDEX {
                let k = Key::new(k.objectid, 40, k.offset);
                v.store.insert(FIRST_SUBVOL, k, item).unwrap();
            }
        }
        let mut i = v.inode(f.ino).unwrap();
        i.nlink = 0;
        v.put_inode(f.ino, &mut i).unwrap();
        v.store.mark_set(FIRST_SUBVOL, f.ino).unwrap();
    });
    v.reclaim_on_request = true;
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(v.inode(f.ino).is_ok(), "{log:#?}");
}

/// The root node is damaged, and a leaf that was given up long ago is still there: what
/// was deleted comes back, but not in silence.
#[test]
fn an_old_leaf_below_a_damaged_root_is_told() {
    let mut v = sample(60);
    let (_, children) = root_node(&mut v);
    let old = children[5];
    let all = leaves(&mut v, FIRST_SUBVOL);
    assert_eq!(all[5].0, old);
    change(&mut v, |v| v.store.set_extent_refcount(old, 2).unwrap());
    // (All that is in it, and nothing else.)
    let items = v
        .store
        .range(FIRST_SUBVOL, all[5].1, all[6].1, 999)
        .unwrap();
    change(&mut v, |v| {
        for (k, _) in items.iter().filter(|(k, _)| *k < all[6].1) {
            v.store.delete(FIRST_SUBVOL, k).unwrap();
        }
    });
    let (top, now) = root_node(&mut v);
    assert!(!now.contains(&old));
    let mut v = hurt(v, &[top]);
    let log = v.repair(SALVAGE).unwrap();
    let said = |l: &String| l.contains("nothing proves that what was found");
    assert!(log.lost.iter().any(said), "{log:#?}");
}

/// The root node is damaged, and a good leaf below it has no extent item: nobody finds
/// it, and what it had is told.
#[test]
fn a_leaf_without_an_item_below_a_damaged_root_is_told() {
    let mut v = sample(60);
    let (top, children) = root_node(&mut v);
    let (k, _) = v.store.extent_containing(children[5]).unwrap();
    change(&mut v, |v| {
        v.store.delete(EXTENT_TREE, &k).unwrap();
    });
    let mut v = hurt(v, &[top]);
    let e = v.repair(RepairOptions::default()).err();
    assert_eq!(e, Some(NxfsError::Corrupted));
    let log = v.repair(SALVAGE).unwrap();
    let root = v.root().unwrap();
    for i in 0..60u8 {
        let name = alloc::format!("f{i:03}");
        let mut b = [!i; BLOCK];
        let good = v
            .lookup(root, name.as_bytes())
            .and_then(|f| v.read_at(f, 0, &mut b))
            .is_ok_and(|_| b == [i; BLOCK]);
        let lines = [name.as_str(), "may have held", "name could not be read"];
        let told = |l: &String| lines.iter().any(|x| l.contains(x));
        assert!(good || log.lost.iter().any(told), "{name}: {log:#?}");
    }
}
