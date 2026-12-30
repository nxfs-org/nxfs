// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Giving back the tree of a deleted plain subvolume (FORMAT 7.5).

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::node::Body;
use super::store::ExtentItem;
use crate::format::items::subvol::Cursor;
use crate::storage::{BlockDevice, MemoryDisk};

const T: (u64, u32) = (2000, 0);
type Vol = Volume<MemoryDisk>;

fn remount(v: Vol) -> Vol {
    let options = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(v.into_dev(), false, T, &options).unwrap()
}

/// Files in the selected subvolume: names, small and long content, attributes
/// whose values lie in many runs.
fn fill(v: &mut Vol, seed: u8, files: u32) {
    let root = v.root().unwrap();
    let name = |i: u32| format!("{seed}-a-rather-long-name-{i:04}");
    for i in 0..files {
        let f = v.create(root, name(i).as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![seed ^ i as u8; 5000]).unwrap();
        if i % 9 == 0 {
            v.write_at(f, 40_000, &vec![i as u8; 30_000]).unwrap();
        }
    }
    // Holes everywhere, so that a long value needs several runs.
    for i in (0..files).step_by(2) {
        v.unlink(root, name(i).as_bytes()).unwrap();
    }
    for i in (1..files).step_by(40) {
        let f = v.lookup(root, name(i).as_bytes()).unwrap();
        for a in [&b"user.a"[..], b"user.b"] {
            v.set_xattr(f, a, &vec![seed; 50_000], 0).unwrap();
        }
    }
}

/// Name, content, attribute.
type Entry = (Vec<u8>, Vec<u8>, Option<Vec<u8>>);

fn content(v: &mut Vol) -> Vec<Entry> {
    let root = v.root().unwrap();
    let mut out = Vec::new();
    for e in v.readdir(root, 0, usize::MAX).unwrap() {
        let f = v.lookup(root, &e.name).unwrap();
        let mut b = vec![0; v.getattr(f).unwrap().size as usize];
        v.read_at(f, 0, &mut b).unwrap();
        out.push((e.name, b, v.get_xattr(f, b"user.a").ok()));
    }
    out
}

fn read_in<R>(
    v: &mut Vol,
    id: u64,
    f: impl FnOnce(&mut Vol) -> crate::error::Result<R>,
) -> crate::error::Result<R> {
    let was = v.selected_subvol();
    v.select_subvol(id)?;
    let r = f(v);
    v.select_subvol(was)?;
    r
}

fn nodes_of(v: &mut Vol, tree: u64) -> Vec<(u64, u8)> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            out.push((b, n.level));
            Ok(())
        })
        .unwrap();
    out
}

/// After every single step the volume is right, also in another mount, and in the
/// end all the space is back. What snapshots share stays with them.
#[test]
fn a_deletion_goes_on_from_its_cursor_after_every_step() {
    for shared in [false, true] {
        let mut v = remount(vol(16_384, 1024));
        v.sync().unwrap();
        let before = v.store.used_blocks();
        let id = v.snapshot(b"gone", false).unwrap();
        v.select_subvol(id).unwrap();
        fill(&mut v, 1, 500);
        let kept = shared.then(|| {
            let kept = v.snapshot(b"kept", true).unwrap();
            fill(&mut v, 2, 60);
            v.sync().unwrap();
            kept
        });
        v.select_subvol(FIRST_SUBVOL).unwrap();
        while v.reclaim(100).unwrap() > 0 {}
        clean(&mut v);
        assert!(nodes_of(&mut v, id).iter().any(|n| n.1 > 0));
        let most = read_in(&mut v, id, |v| Ok(content(v))).unwrap();
        let saved = kept.map(|kept| read_in(&mut v, kept, |v| Ok(content(v))).unwrap());
        assert!(!shared || saved.as_ref() != Some(&most));

        v.delete_subvol(id).unwrap();
        v.set_reclaim_items_per_txn(MIN_RECLAIM_ITEMS_PER_TXN)
            .unwrap();
        let mut steps = 0;
        let mut cursors = Vec::new();
        let mut used = v.store.used_blocks();
        while v.reclaim_pending().unwrap() {
            v.reclaim(1).unwrap();
            steps += 1;
            let now = v.store.used_blocks();
            // (A step can take away references only.)
            assert!(now <= used + 8, "{used} -> {now}");
            used = now;
            if let Ok(sv) = v.subvol_item(id) {
                cursors.push((sv.cursor.level, sv.cursor.index));
            }
            if steps % 5 == 0 {
                clean(&mut v);
            }
            if steps % 7 == 0 {
                v = remount(v);
                v.set_reclaim_items_per_txn(MIN_RECLAIM_ITEMS_PER_TXN)
                    .unwrap();
            }
        }
        clean(&mut v);
        assert!(steps > 20, "{steps}");
        // It stopped at an item, inside one, and before a node.
        assert!(cursors.contains(&(0, 0)), "{cursors:?}");
        assert!(cursors.iter().any(|c| c.0 > 0), "{cursors:?}");
        assert!(cursors.iter().any(|c| c.1 > 0), "{cursors:?}");
        if let (Some(kept), Some(saved)) = (kept, saved) {
            assert_eq!(read_in(&mut v, kept, |v| Ok(content(v))).unwrap(), saved);
            v.delete_subvol(kept).unwrap();
            while v.reclaim(100).unwrap() > 0 {}
            clean(&mut v);
        }
        v.sync().unwrap();
        assert_eq!(v.store.used_blocks(), before);
    }
}

/// Two trees with nodes in common are deleted, and the second deletion is asked for while
/// the first is anywhere. The check counts each node once (seeds 1992 and 2453 of the
/// campaign `space`).
#[test]
fn a_second_deletion_during_the_first_is_no_fault() {
    let when = [0, 1, 2, 4]
        .into_iter()
        .flat_map(|n| [(true, n), (false, n)]);
    for (first_is_older, after) in when {
        let mut v = remount(vol(16_384, 1024));
        v.sync().unwrap();
        let before = v.store.used_blocks();
        let id = v.snapshot(b"one", false).unwrap();
        v.select_subvol(id).unwrap();
        fill(&mut v, 1, 300);
        while v.reclaim(100).unwrap() > 0 {}
        let other = v.snapshot(b"two", false).unwrap();
        // One node with files changes, in the middle.
        let root = v.root().unwrap();
        let f = v.create(root, b"new", 0o644).unwrap();
        v.write_at(f, 0, &[1; 5000]).unwrap();
        let old = v.readdir(root, 0, usize::MAX).unwrap()[50].name.clone();
        let f = v.lookup(root, &old).unwrap();
        v.write_at(f, 0, &[1; 5000]).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        let (first, second) = if first_is_older {
            (id, other)
        } else {
            (other, id)
        };
        v.delete_subvol(first).unwrap();
        v.set_reclaim_items_per_txn(MIN_RECLAIM_ITEMS_PER_TXN)
            .unwrap();
        for step in 0.. {
            if step == after {
                assert_eq!(v.store.is_partly_gone(first), after > 0);
                v.delete_subvol(second).unwrap();
                assert!(!v.store.is_partly_gone(second));
            }
            clean(&mut v);
            if !v.reclaim_pending().unwrap() {
                assert!(step > after);
                break;
            }
            v.reclaim(1).unwrap();
        }
        v.sync().unwrap();
        assert_eq!(v.store.used_blocks(), before);
    }
}

/// Damage led a deletion into a node that a snapshot has too, and it stopped there. What
/// it has passed is still in use, and no step may take it for a leak.
#[test]
fn a_deletion_inside_a_shared_node_hides_nothing() {
    stop_inside_a_shared_node(false);
}

/// The same if the other tree with that node is one that was just deleted.
#[test]
fn a_deletion_inside_a_node_of_another_deleted_tree_hides_nothing() {
    stop_inside_a_shared_node(true);
}

fn stop_inside_a_shared_node(both: bool) {
    let mut v = remount(vol(8192, 1024));
    let id = v.snapshot(b"gone", false).unwrap();
    v.select_subvol(id).unwrap();
    let f = super::repair_lost_tests::scattered(&mut v, "database", 300);
    let kept = v.snapshot(b"kept", true).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    while v.reclaim(100).unwrap() > 0 {}
    clean(&mut v);
    let saved = read_in(&mut v, kept, |v| Ok(content(v))).unwrap();
    // The first node below the root is in both trees. (Each has a root of its own.)
    let (mut end, mut top) = (None, true);
    v.store
        .walk(id, &mut |_, n| {
            if let (true, Body::Internal(c)) = (core::mem::take(&mut top), &n.body) {
                end = Some(c[1].0);
            }
            Ok(())
        })
        .unwrap();
    let end = end.unwrap();
    assert_eq!((end.objectid, end.ty), (f.ino, T_EXTENT_DATA));
    v.delete_subvol(id).unwrap();
    for at in [end.offset - 1, end.offset / 2] {
        v.store.begin().unwrap();
        v.edit_subvol(id, |sv| {
            sv.cursor = Cursor {
                key: Key::new(f.ino, T_EXTENT_DATA, at),
                level: 0,
                index: 0,
            }
        })
        .unwrap();
        v.store.commit(T).unwrap();
        clean(&mut v);
        assert_eq!(v.test_low_counts(), 0, "{at}");
        assert_eq!(v.test_free_leaks(), Ok(0), "{at}");
        assert!(read_in(&mut v, kept, |v| Ok(content(v))).unwrap() == saved);
    }
    if both {
        v.delete_subvol(kept).unwrap();
        clean(&mut v);
        assert_eq!(v.test_low_counts(), 0);
        assert_eq!(v.test_free_leaks(), Ok(0));
        while v.reclaim(100).unwrap() > 0 {}
        clean(&mut v);
        return;
    }
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert!(v.subvol_item(id).is_err());
    assert!(read_in(&mut v, kept, |v| Ok(content(v))).unwrap() == saved);
}

/// A damaged node, or an extent item that is not the one of the node or mapping:
/// the deletion passes it over, and repair frees what is left.
#[test]
fn damage_does_not_stop_a_deletion() {
    for case in 0..5 {
        let mut v = remount(vol(8192, 1024));
        let before = v.store.used_blocks();
        let id = v.snapshot(b"gone", false).unwrap();
        v.select_subvol(id).unwrap();
        fill(&mut v, 1, 300);
        v.select_subvol(FIRST_SUBVOL).unwrap();
        while v.reclaim(100).unwrap() > 0 {}
        clean(&mut v);
        let nodes = nodes_of(&mut v, id);
        let leaf = nodes.iter().filter(|n| n.1 == 0).nth(3).unwrap().0;
        let top = nodes.iter().max_by_key(|n| n.1).unwrap().0;
        let mut data = None;
        v.store
            .walk(id, &mut |b, n| {
                if let (true, Body::Leaf(items)) = (b == leaf, &n.body) {
                    let mut refs = items
                        .iter()
                        .flat_map(|(k, v)| leaf_data_refs(k, v).unwrap());
                    data = refs.next().map(|m| m.start);
                }
                Ok(())
            })
            .unwrap();
        let data = data.unwrap();
        v.delete_subvol(id).unwrap();
        let change = |v: &mut Vol, block: u64, f: &dyn Fn(&mut ExtentItem)| {
            let (k, raw) = v.store.extent_containing(block).unwrap();
            let mut item = ExtentItem::decode(&k, &raw).unwrap();
            f(&mut item);
            v.store.begin().unwrap();
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
            v.store.commit(T).unwrap();
        };
        match case {
            0 | 1 => {
                let block = [leaf, top][case];
                let mut dev = v.into_dev();
                dev.write_block(block, &[7; BLOCK]).unwrap();
                v = remount(Volume::mount_with(dev, true, T, &MountOptions::default()).unwrap());
            }
            2 => change(&mut v, leaf, &|i| i.crc ^= 1),
            3 => change(&mut v, top, &|i| i.generation -= 1),
            _ => {
                change(&mut v, data, &|i| {
                    i.backref = super::store::BackRef::Encrypted { subvol: id }
                });
            }
        }
        while v.reclaim(100).unwrap() > 0 {}
        assert!(!v.reclaim_pending().unwrap(), "case {case}");
        assert!(v.subvol_item(id).is_err());
        // Nothing is lost but space.
        assert!(!v.check().ok(), "case {case}: a leak");
        let log = v.repair(RepairOptions::default()).unwrap();
        if case == 4 {
            // An extent item that says it is of an encrypted subvolume: nothing that
            // may be its is freed (ENCRYPTION 12).
            assert!(!log.after.ok() && !log.refused.is_empty(), "{log:#?}");
            continue;
        }
        assert!(log.after.ok(), "case {case}: {:#?}", log);
        v.sync().unwrap();
        assert_eq!(v.store.used_blocks(), before, "case {case}");
    }
}
