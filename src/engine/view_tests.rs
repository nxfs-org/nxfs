// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What is not right in itself hides something (REPAIR 3, "The view is
//! incomplete", and 3.1): as long as such an item is there, nothing is freed.

use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::{BackRef, EXT_META, ExtentItem};
use crate::format::registry::{ITEM_TYPES, SALVAGE};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

/// Change trees by hand, in one commit.
fn edit<T>(v: &mut Vol, f: impl FnOnce(&mut Vol) -> T) -> T {
    v.store.begin().unwrap();
    let r = f(v);
    v.store.commit((1, 0)).unwrap();
    r
}

fn items(v: &mut Vol, tree: u64) -> Vec<(Key, Vec<u8>)> {
    v.store.range(tree, Key::MIN, Key::MAX, usize::MAX).unwrap()
}

/// The extents, those of nodes only if `nodes`.
fn extents(v: &mut Vol, nodes: bool) -> BTreeSet<(u64, u64)> {
    items(v, EXTENT_TREE)
        .iter()
        .filter(|(k, v)| nodes || ExtentItem::decode(k, v).unwrap().flags & EXT_META == 0)
        .map(|(k, _)| (k.objectid, k.offset))
        .collect()
}

/// Files of each kind, a folder, a snapshot that has data and nodes of its own, and
/// one that was received.
fn sample() -> (Vol, u64) {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![3u8; 30_000]).unwrap();
    v.set_xattr(f, b"user.big", &vec![1u8; 9000], 0).unwrap();
    v.link(f, root, b"hard").unwrap();
    v.symlink(d, b"link", b"f").unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    v.write_at(f, 0, &vec![4u8; 30_000]).unwrap();
    v.set_xattr(f, b"user.big", &vec![2u8; 9000], 0).unwrap();
    edit(&mut v, |v| {
        let received = [7u8; 24];
        let k = Key::new(snap, T_RECEIVED, 0);
        v.store.insert(ROOT_TREE, k, &received).unwrap();
    });
    clean(&mut v);
    (v, snap)
}

/// The types an item is changed into: all that are known, those one wrong bit away,
/// and some that are not known. With `NXFS_ALL_TYPES` every one there is.
fn types(of: u8) -> BTreeSet<u8> {
    if std::env::var_os("NXFS_ALL_TYPES").is_some() {
        return (1..=191).filter(|&t| t != of).collect();
    }
    let known = ITEM_TYPES.iter().map(|t| t.0);
    let near = (0..8).map(|bit| of ^ (1 << bit));
    known
        .chain(near)
        .chain([13, 100, 191])
        .filter(|&t| t != of && (1..=191).contains(&t))
        .collect()
}

fn change_type(v: &mut Vol, tree: u64, k: Key, val: &[u8], ty: u8) -> bool {
    let new = Key::new(k.objectid, ty, k.offset);
    if v.store.get(tree, &new).unwrap().is_some() {
        return false;
    }
    edit(v, |v| {
        v.store.delete(tree, &k).unwrap();
        v.store.insert(tree, new, val).unwrap();
    });
    true
}

/// Test 17 of REPAIR 6, plain repair: nothing that the item named is freed, in this
/// repair or the next one, and no other subvolume loses anything.
fn nothing_named_is_freed(tree: u64) {
    let (v, snap) = sample();
    let disk = v.into_dev();
    let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
    let all = items(&mut v, tree);
    // (The root tree is not changed by the repair of files.)
    let before = extents(&mut v, tree == ROOT_TREE);
    let mut done = 0;
    for (k, val) in all {
        // Without checksums there is nothing to compare with.
        if tree == ROOT_TREE && k.objectid == CSUM_TREE {
            continue;
        }
        for ty in types(k.ty) {
            let ctx = alloc::format!("tree {tree}, {k:?} -> {ty} (snapshot {snap})");
            let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
            if !change_type(&mut v, tree, k, &val, ty) {
                continue;
            }
            done += 1;
            assert!(!v.check().ok(), "{ctx}: check finds nothing");
            for round in 0..2 {
                let log = v
                    .repair(RepairOptions::default())
                    .unwrap_or_else(|e| panic!("{ctx}, round {round}: {e:?}"));
                let left = extents(&mut v, true);
                let gone: Vec<_> = before.difference(&left).collect();
                assert!(gone.is_empty(), "{ctx}, round {round}: {gone:?} {log:#?}");
            }
        }
    }
    assert!(done > 80, "{done}");
}

#[test]
fn nothing_that_an_item_of_a_wrong_type_named_is_freed() {
    nothing_named_is_freed(FIRST_SUBVOL);
}

#[test]
fn nothing_that_an_item_of_the_root_tree_named_is_freed() {
    nothing_named_is_freed(ROOT_TREE);
}

/// Items of the root tree at places where none can be, each alone. A leak beside it
/// waits, and is freed as soon as the item is gone.
#[test]
fn a_leak_waits_for_an_item_that_can_stand_for_a_tree() {
    let odd = [
        (Key::new(300, T_ROOT_ITEM, 0), vec![0u8; 48]),
        (Key::new(5, T_ROOT_ITEM, 0), vec![0u8; 48]),
        (Key::new(300, SALVAGE, 0), vec![1u8; 88]),
        (Key::new(300, T_RECEIVED, 0), vec![1u8; 24]),
        (Key::new(FIRST_SUBVOL, T_SUBVOL, 3), vec![1u8; 176]),
        (Key::new(1 << 50, T_SUBVOL, 0), vec![1u8; 176]),
        (Key::new(3, T_DEFAULT_SUBVOL, 0), vec![1u8; 8]),
        (Key::new(300, 120, 0), vec![1u8; 8]),
        (Key::new(17, T_ROOT_ITEM, 0), vec![0u8; 48]),
    ];
    // Those that hide nothing.
    let harmless = [
        (Key::new(FIRST_SUBVOL, SALVAGE, 0), vec![1u8; 88]),
        (Key::new(FIRST_SUBVOL, T_RECEIVED, 0), vec![1u8; 5]),
        (Key::new(300, 200, 0), vec![1u8; 8]),
    ];
    let all = odd.iter().map(|x| (x, true));
    for ((k, val), hides) in all.chain(harmless.iter().map(|x| (x, false))) {
        let (mut v, _) = sample();
        let leak = edit(&mut v, |v| {
            v.store.insert(ROOT_TREE, *k, val).unwrap();
            let data = BackRef::Data {
                subvol: FIRST_SUBVOL,
                ino: 999,
                offset: 0,
            };
            v.store.alloc_data(3, None, data).unwrap()
        });
        v.repair(RepairOptions::default()).unwrap();
        let there = extents(&mut v, false).contains(&leak);
        assert_eq!(there, hides, "{k:?}");
        if hides {
            edit(&mut v, |v| v.store.delete(ROOT_TREE, k).unwrap());
            v.repair(RepairOptions::default()).unwrap();
            assert!(!extents(&mut v, false).contains(&leak), "{k:?}");
        }
    }
}

/// The numbers that lines like "--drop-tree=300 gives it up" name.
fn to_give_up(log: &RepairLog) -> BTreeSet<u64> {
    let said = log
        .refused
        .iter()
        .flat_map(|l| l.split("--drop-tree=").skip(1));
    let digits = |s: &str| {
        s.chars()
            .take_while(char::is_ascii_digit)
            .collect::<alloc::string::String>()
    };
    said.filter_map(|s| digits(s).parse().ok()).collect()
}

/// Test 17 of REPAIR 6, the other half: `--salvage`, and `--drop-tree` for what that
/// names, make the view complete again. After that nothing is left to do, and the
/// volume can be used.
fn the_view_gets_complete(tree: u64) {
    let (v, _) = sample();
    let disk = v.into_dev();
    let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
    let all = items(&mut v, tree);
    let (mut done, mut dropped) = (0, 0);
    for (n, (k, val)) in all.into_iter().enumerate() {
        for (m, ty) in types(k.ty).into_iter().enumerate() {
            if cfg!(debug_assertions) && tree != ROOT_TREE && (n + m) % 3 != 0 {
                continue;
            }
            let ctx = alloc::format!("tree {tree}, {k:?} -> {ty}");
            let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
            if !change_type(&mut v, tree, k, &val, ty) {
                continue;
            }
            done += 1;
            let salvage = RepairOptions {
                salvage: true,
                trust_data: true,
                ..RepairOptions::default()
            };
            let mut log = v.repair(salvage).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            for _ in 0..3 {
                for id in to_give_up(&log) {
                    dropped += 1;
                    let give_up = RepairOptions {
                        drop_tree: Some(id),
                        ..RepairOptions::default()
                    };
                    v.repair(give_up)
                        .unwrap_or_else(|e| panic!("{ctx}: drop {id}: {e:?}"));
                }
                log = v.repair(salvage).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            }
            super::repair_lost_tests::assert_idle(&log, &ctx);
            for p in &log.after.problems {
                assert!(p.contains(": lost data, bytes "), "{ctx}: {log:#?}");
            }
            let mut v = Volume::mount(v.unmount().unwrap(), false, (5, 0)).unwrap();
            if v.is_read_only() {
                // The default subvolume was given up, and only the snapshot is left.
                let id = v.snapshot(b"writable", false).unwrap();
                v.select_subvol(id).unwrap();
            }
            let root = v.root().unwrap();
            let f = v.create(root, b"afterwards", 0o644);
            let f = f.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            v.write_at(f, 0, &vec![6u8; 50_000]).unwrap();
            assert!(v.in_use_but_free().unwrap().is_empty(), "{ctx}");
        }
    }
    assert!(done > 60, "{done}");
    assert_eq!(dropped > 0, tree == ROOT_TREE);
}

#[test]
fn a_salvage_leaves_no_item_of_a_wrong_type() {
    the_view_gets_complete(FIRST_SUBVOL);
}

#[test]
fn what_is_given_up_leaves_no_item_of_a_wrong_type() {
    the_view_gets_complete(ROOT_TREE);
}

/// Items of the volume's own trees: nothing that is in use gets free, whatever repair
/// can do about them.
#[test]
fn a_wrong_type_in_a_volume_tree_frees_nothing() {
    let (v, _) = sample();
    let disk = v.into_dev();
    let mut done = 0;
    for tree in [EXTENT_TREE, GROUP_TREE, CSUM_TREE] {
        let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
        for (k, val) in items(&mut v, tree) {
            let all = types(k.ty).into_iter().chain([192, 200, 254]);
            let all: BTreeSet<u8> = match std::env::var_os("NXFS_ALL_TYPES") {
                Some(_) => (1..=254).filter(|&t| t != k.ty).collect(),
                None => all.collect(),
            };
            for ty in all {
                let ctx = alloc::format!("tree {tree}, {k:?} -> {ty}");
                let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
                let was = v.store.free_runs().unwrap();
                // (Not even the commit of this change is always possible.)
                v.store.begin().unwrap();
                let new = Key::new(k.objectid, ty, k.offset);
                let r = v.store.delete(tree, &k);
                let r = r.and_then(|_| v.store.insert(tree, new, &val));
                if r.is_err() || v.store.commit((1, 0)).is_err() {
                    continue;
                }
                let Ok(mut v) = Volume::mount(v.into_dev(), false, (5, 0)) else {
                    continue;
                };
                done += 1;
                assert!(!v.check().ok(), "{ctx}: check finds nothing");
                for salvage in [false, true] {
                    let opts = RepairOptions {
                        salvage,
                        ..RepairOptions::default()
                    };
                    let log = v.repair(opts);
                    if let Ok(found) = v.in_use_but_free() {
                        assert!(found.is_empty(), "{ctx}: {found:?} {log:#?} {was:?}");
                    }
                    let ctx = alloc::format!("{ctx}: {log:#?}");
                    let root = v.root().unwrap();
                    let d = v.lookup(root, b"d").unwrap();
                    let f = v.lookup(d, b"f").unwrap();
                    let new = v.create(root, b"new", 0o644);
                    if let Ok(new) = new {
                        let _ = v.write_at(new, 0, &vec![9u8; 90_000]);
                    }
                    let mut b = vec![0; 30_000];
                    if v.read_at(f, 0, &mut b).is_ok() {
                        assert!(b.iter().all(|x| *x == 4), "{ctx}");
                    }
                }
            }
        }
    }
    assert!(done > 100, "{done}");
}
