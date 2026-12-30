// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `--drop-tree=NUMBER` (REPAIR 3.1): the user gives up what is left of a tree that
//! cannot be found any more, or that nobody can judge.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_repair_tests::{Fixture, fixture};
use super::crypt_store_tests::{assert_clean, data_refs, tamper};
use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::repair_io_tests::Flaky;
use super::repair_lost_tests::{Cut, assert_idle};
use crate::error::NxfsError;
use crate::format::items::subvol::{SubvolMut, SubvolRef};
use crate::format::registry::STATE_DELETED;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

const PLAIN: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: false,
    drop_tree: None,
};

fn dropping(id: u64) -> RepairOptions {
    RepairOptions {
        drop_tree: Some(id),
        ..PLAIN
    }
}

fn mount(disk: MemoryDisk) -> Vol {
    Volume::mount(disk, false, (6, 0)).unwrap()
}

/// Without the work that a mount goes on with.
fn mount_as_it_is(disk: MemoryDisk) -> Vol {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(disk, false, (7, 0), &opts).unwrap()
}

fn says(list: &[String], words: &[&str]) -> bool {
    list.iter().any(|l| words.iter().all(|w| l.contains(w)))
}

fn root_items(v: &mut Vol, id: u64) -> Vec<(Key, Vec<u8>)> {
    let (from, to) = (Key::new(id, 0, 0), Key::new(id + 1, 0, 0));
    v.store.range(ROOT_TREE, from, to, usize::MAX).unwrap()
}

fn put(v: &mut Vol, key: Key, value: &[u8]) {
    tamper(v, |v| {
        v.store.insert(ROOT_TREE, key, value).map(|_| ()).unwrap();
    });
}

/// A snapshot that alone holds most of the space, and one file that is still there.
/// Returns the volume, the snapshot, the file and the blocks used without the snapshot.
fn with_snapshot() -> (Vol, u64, InodeRef, u64) {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let keep = v.create(root, b"keep", 0o644).unwrap();
    v.write_at(keep, 0, &[5; 3 * BLOCK]).unwrap();
    let used = v.statfs().1;
    for i in 0..40u8 {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i; 9 * BLOCK]).unwrap();
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    for i in 0..40 {
        v.unlink(root, format!("f{i}").as_bytes()).unwrap();
    }
    v.reclaim(u64::MAX).unwrap();
    assert!(v.check().ok());
    assert!(v.statfs().1 > used + 300);
    (v, snap, keep, used)
}

fn assert_gone(v: Vol, id: u64, keep: InodeRef, used: u64, ctx: &str) {
    let mut v = v;
    let r = v.check();
    assert!(r.ok(), "{ctx}: {:#?}", r.problems);
    assert!(root_items(&mut v, id).is_empty(), "{ctx}");
    let ids: Vec<u64> = v.subvol_ids().unwrap().iter().map(|t| t.0).collect();
    assert_eq!(ids, [FIRST_SUBVOL], "{ctx}");
    assert!(v.statfs().1 <= used + 8, "{ctx}: {:?}, {used}", v.statfs());
    assert_idle(&v.repair(PLAIN).unwrap(), ctx);
    let mut v = mount(v.unmount().unwrap());
    let mut got = [0; 3 * BLOCK];
    assert_eq!(v.read_at(keep, 0, &mut got).unwrap(), got.len());
    assert!(got == [5; 3 * BLOCK], "{ctx}");
}

/// The item of a snapshot cannot be read. Without the option all of it stays, with
/// it the space comes back, and nothing else changes.
#[test]
fn a_subvolume_whose_item_cannot_be_read_is_given_up() {
    let (mut v, snap, keep, used) = with_snapshot();
    let key = Key::new(snap, T_SUBVOL, 0);
    put(&mut v, key, b"junk");
    let before = v.statfs().1;
    let option = format!("--drop-tree={snap}");
    for _ in 0..2 {
        let log = v.repair(PLAIN).unwrap();
        assert!(says(&log.refused, &[&option]), "{log:#?}");
        assert!(!log.after.ok());
        assert!(v.statfs().1 + 8 >= before);
        assert_eq!(root_items(&mut v, snap), [(key, b"junk".to_vec())]);
    }
    let log = v.repair(dropping(snap)).unwrap();
    assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
    let removed = format!("with the number {snap}");
    assert!(
        says(&log.actions, &["removed 1 items", &removed]),
        "{log:#?}"
    );
    assert_gone(v, snap, keep, used, "after");
}

/// A snapshot shares nodes and data with the subvolume that is given up, and nodes
/// name that one as their owner. All of it stays, and nobody takes it for a trace.
#[test]
fn a_snapshot_keeps_what_it_shares_with_a_tree_that_was_given_up() {
    let (mut v, snap, _, _) = with_snapshot();
    let work = {
        v.select_subvol(snap).unwrap();
        v.snapshot(b"work", false).unwrap()
    };
    v.select_subvol(work).unwrap();
    let root = v.root().unwrap();
    for i in 0..60u8 {
        let f = v.create(root, format!("w{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i; 2 * BLOCK]).unwrap();
    }
    let last = v.snapshot(b"last", true).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.delete_subvol(snap).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert!(v.check().ok());
    put(&mut v, Key::new(work, T_SUBVOL, 0), b"junk");
    let log = v.repair(dropping(work)).unwrap();
    assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
    assert_idle(&v.repair(PLAIN).unwrap(), "again");
    let mut v = mount(v.unmount().unwrap());
    let ids: Vec<u64> = v.subvol_ids().unwrap().iter().map(|t| t.0).collect();
    assert_eq!(ids, [FIRST_SUBVOL, last]);
    v.select_subvol(last).unwrap();
    let root = v.root().unwrap();
    for (c, n, len) in [("f", 40, 9 * BLOCK), ("w", 60, 2 * BLOCK)] {
        for i in 0..n {
            let f = v.lookup(root, format!("{c}{i}").as_bytes()).unwrap();
            let mut got = alloc::vec![0; len];
            assert_eq!(v.read_at(f, 0, &mut got).unwrap(), len);
            assert!(got.iter().all(|&b| b == i), "{c}{i}");
        }
    }
}

/// The type of the item was changed into one that hides nothing.
#[test]
fn a_subvolume_item_of_another_type_is_given_up() {
    let (mut v, snap, keep, used) = with_snapshot();
    let (key, raw) = root_items(&mut v, snap).remove(0);
    assert_eq!(key.ty, T_SUBVOL);
    tamper(&mut v, |v| {
        assert!(v.store.delete(ROOT_TREE, &key).unwrap());
        let other = Key::new(snap, T_RECEIVED, 0);
        v.store.insert(ROOT_TREE, other, &raw).map(|_| ()).unwrap();
    });
    let log = v.repair(dropping(snap)).unwrap();
    assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
    assert_gone(v, snap, keep, used, "after");
}

/// What can be found is not given up, and a number that nothing has is refused.
#[test]
fn a_tree_that_is_there_is_not_given_up() {
    let (mut v, snap, _, _) = with_snapshot();
    let before = v.statfs().1;
    let items = root_items(&mut v, snap);
    let trees = [snap, FIRST_SUBVOL, CSUM_TREE, EXTENT_TREE, ROOT_TREE, 0];
    for id in trees.into_iter().chain([77, 9999, u64::MAX]) {
        let log = v.repair(dropping(id)).unwrap();
        let option = format!("--drop-tree={id}: ");
        assert!(log.refused.len() == 1, "{id}: {log:#?}");
        assert!(log.refused[0].starts_with(&option), "{id}: {log:#?}");
        assert!(log.after.ok(), "{id}: {log:#?}");
    }
    assert_eq!(root_items(&mut v, snap), items);
    assert!(v.statfs().1 + 8 >= before);
    v.select_subvol(snap).unwrap();
    let root = v.root().unwrap();
    assert!(v.lookup(root, b"f7").is_ok());
}

/// A tree that this program does not know, whose item cannot be read, goes. (Trees
/// that can be found stay: see above.)
#[test]
fn an_unknown_tree_with_a_damaged_item_is_given_up() {
    let (mut v, _, _, _) = with_snapshot();
    let key = Key::new(200, T_ROOT_ITEM, 0);
    put(&mut v, key, b"junk");
    let log = v.repair(PLAIN).unwrap();
    assert!(says(&log.refused, &["--drop-tree=200"]), "{log:#?}");
    let log = v.repair(dropping(200)).unwrap();
    assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
    assert!(root_items(&mut v, 200).is_empty());
}

fn contradict(v: &mut Vol, id: u64) {
    let key = Key::new(id, T_SUBVOL, 0);
    let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
    SubvolMut::over(&mut raw)
        .unwrap()
        .set_flags(SUBVOL_F_ENCRYPTED | SUBVOL_DELETING)
        .set_state(STATE_DELETED);
    put(v, key, &raw);
}

fn assert_plain_files(f: &mut Fixture) {
    let enc = f.enc;
    f.files.retain(|(sv, ..)| *sv != enc);
    f.assert_data();
}

/// A subvolume that nobody can judge is there, and is deleted by the option.
#[test]
fn a_subvolume_that_nobody_can_judge_is_given_up() {
    let mut f = fixture(0xd7);
    let enc = f.enc;
    let owned: u64 = f.owned().iter().map(|r| r.1).sum();
    f.v.crypt_lock(enc).unwrap();
    contradict(&mut f.v, enc);
    let log = f.v.repair(PLAIN).unwrap();
    let option = format!("--drop-tree={enc}");
    assert!(says(&log.refused, &["contradict", &option]), "{log:#?}");
    let before = f.v.statfs().1;
    let log = f.v.repair(dropping(enc)).unwrap();
    assert!(log.refused.is_empty(), "{log:#?}");
    f.v.reclaim(u64::MAX).unwrap();
    assert_clean(&mut f.v);
    assert!(root_items(&mut f.v, enc).is_empty());
    assert!(f.v.statfs().1 + owned <= before + 8);
    assert_plain_files(&mut f);
}

/// An encrypted subvolume lost its item: with its key slots, and without them.
#[test]
fn a_lost_encrypted_subvolume_is_given_up() {
    for slots in [true, false] {
        let mut f = fixture(0xd8);
        let enc = f.enc;
        let data = data_refs(&mut f.v, enc).len();
        let owned: u64 = f.owned().iter().map(|r| r.1).sum();
        assert!(data > 0);
        f.v.crypt_lock(enc).unwrap();
        let items = root_items(&mut f.v, enc);
        tamper(&mut f.v, |v| {
            for (k, _) in items.iter().filter(|i| !slots || i.0.ty == T_SUBVOL) {
                assert!(v.store.delete(ROOT_TREE, k).unwrap());
            }
        });
        let before = f.v.statfs().1;
        let option = format!("--drop-tree={enc}");
        let log = f.v.repair(PLAIN).unwrap();
        assert!(says(&log.refused, &[&option]), "slots {slots}: {log:#?}");
        assert!(f.v.statfs().1 + 8 >= before, "slots {slots}");
        let log = f.v.repair(dropping(enc)).unwrap();
        assert!(log.refused.is_empty(), "slots {slots}: {log:#?}");
        f.v.reclaim(u64::MAX).unwrap();
        let log = f.v.repair(PLAIN).unwrap();
        assert!(log.after.ok(), "slots {slots}: {log:#?}");
        assert_clean(&mut f.v);
        assert!(root_items(&mut f.v, enc).is_empty(), "slots {slots}");
        let after = f.v.statfs().1;
        assert!(after + owned <= before + 8, "{slots}: {before} {after}");
        assert_plain_files(&mut f);
    }
}

/// Whenever the power goes, the next repair with the option, or without it when the
/// items are gone, ends the work.
#[test]
fn a_cut_while_a_tree_is_given_up_does_no_harm() {
    let (mut v, snap, keep, used) = with_snapshot();
    put(&mut v, Key::new(snap, T_SUBVOL, 0), b"junk");
    let disk = v.into_dev();
    let run = |left: u64| {
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.store.dev.left = left;
        let log = v.repair(dropping(snap));
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used, log)
    };
    let (_, writes, log) = run(1 << 40);
    assert!(log.unwrap().stopped.is_none());
    let (mut seen, mut told) = ([false; 2], 0);
    for n in 0..=writes {
        let ctx = format!("cut after {n} of {writes} writes");
        let (disk, _, log) = run(n);
        // An error after the tree was given up does not hide that it was.
        if let Ok(log) = log
            && let Some(why) = &log.stopped
        {
            assert!(why.contains("--drop-tree"), "{ctx}: {why}");
            assert!(says(&log.actions, &["removed 1 items"]), "{ctx}: {log:#?}");
            told += 1;
        }
        let mut v = mount(disk);
        let key = Key::new(snap, T_SUBVOL, 0);
        let raw = v.store.get(ROOT_TREE, &key).unwrap();
        let there = raw.is_some_and(|r| r == b"junk");
        seen[usize::from(there)] = true;
        let opts = if there { dropping(snap) } else { PLAIN };
        let log = v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        assert!(log.after.ok() && log.refused.is_empty(), "{ctx}: {log:#?}");
        v.reclaim(u64::MAX).unwrap();
        assert_gone(v, snap, keep, used, &ctx);
    }
    assert_eq!(seen, [true; 2]);
    assert!(told > 3, "{told}");
}

/// A dropped number is never given out again.
#[test]
fn the_number_of_a_tree_that_was_given_up_stays_unused() {
    let (mut v, snap, _, _) = with_snapshot();
    put(&mut v, Key::new(snap, T_SUBVOL, 0), b"junk");
    assert!(v.repair(dropping(snap)).unwrap().after.ok());
    assert_eq!(v.subvol_item(snap).err(), Some(NxfsError::NotFound));
    let new = v.snapshot(b"snap", true).unwrap();
    assert!(new > snap);
    assert!(v.check().ok());
}

fn assert_files(f: &mut Fixture) {
    let _ = f.v.crypt_lock(f.enc);
    f.v.crypt_unlock(f.enc, &f.key).unwrap();
    f.assert_data();
}

/// Key slots with the number of a plain subvolume: one wrong bit makes one out of
/// another item. They hold up repair until the user gives them up, and the subvolume
/// is as it was.
#[test]
fn key_slots_of_a_plain_subvolume_are_given_up() {
    let mut f = fixture(0xd9);
    let enc = f.enc;
    let slots = root_items(&mut f.v, enc);
    let slots: Vec<_> = slots.iter().filter(|i| i.0.ty == T_CRYPT_ROOT).collect();
    assert!(slots.len() > 1);
    for (k, raw) in &slots {
        put(&mut f.v, Key::new(FIRST_SUBVOL, k.ty, k.offset), raw);
    }
    let there = |v: &mut Vol| {
        let items = root_items(v, FIRST_SUBVOL);
        items.iter().filter(|i| i.0.ty == T_CRYPT_ROOT).count()
    };
    let option = format!("--drop-tree={FIRST_SUBVOL}");
    let log = f.v.repair(PLAIN).unwrap();
    assert!(says(&log.refused, &[&option]), "{log:#?}");
    assert!(!log.after.ok());
    assert_eq!(there(&mut f.v), slots.len());
    let log = f.v.repair(dropping(FIRST_SUBVOL)).unwrap();
    assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
    assert_eq!(there(&mut f.v), 0);
    assert_idle(&f.v.repair(PLAIN).unwrap(), "again");
    assert_clean(&mut f.v);
    assert_files(&mut f);
}

/// The root pointer has a wrong kind, and the device cannot read the node now. Only
/// the pointer knows where the tree is: the deletion fails, and works later.
#[test]
fn a_deletion_does_not_give_up_a_root_that_cannot_be_read_now() {
    let (mut v, snap, keep, used) = with_snapshot();
    let key = Key::new(snap, T_SUBVOL, 0);
    let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
    let mut root = SubvolRef::parse(&raw).unwrap().tree();
    root.0.kind = 3;
    SubvolMut::over(&mut raw).unwrap().set_tree(root);
    put(&mut v, key, &raw);
    let disk = Flaky::new(v.into_dev());
    let faults = disk.faults.clone();
    let mut v = Volume::mount(disk, false, (6, 0)).unwrap();
    let before = v.store.get(ROOT_TREE, &key).unwrap();
    faults.borrow_mut().blocks = alloc::vec![(root.0.block, u64::MAX)];
    assert_eq!(v.delete_subvol(snap), Err(NxfsError::Io));
    assert_eq!(v.store.get(ROOT_TREE, &key).unwrap(), before);
    faults.borrow_mut().blocks.clear();
    v.delete_subvol(snap).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert_gone(mount(v.into_dev().inner), snap, keep, used, "after");
}

/// The item of an encrypted subvolume shows nothing of its inside. If it does, that
/// has a line, and repair takes it away with or without the key.
#[test]
fn what_an_encrypted_subvolume_shows_is_taken_away() {
    let changes: [fn(&mut SubvolMut<'_>); 3] = [
        |s| {
            s.set_next_ino(300);
        },
        |s| {
            s.set_pending_ino(300);
        },
        |s| {
            s.set_dir_hash_key([7; 16]);
        },
    ];
    for (i, change) in changes.iter().enumerate() {
        for locked in [false, true] {
            let mut f = fixture(0xda);
            let key = Key::new(f.enc, T_SUBVOL, 0);
            let good = f.v.store.get(ROOT_TREE, &key).unwrap().unwrap();
            let mut raw = good.clone();
            change(&mut SubvolMut::over(&mut raw).unwrap());
            assert!(raw != good);
            put(&mut f.v, key, &raw);
            if locked {
                f.v.crypt_lock(f.enc).unwrap();
            }
            let r = f.v.check();
            assert!(
                says(&r.problems, &["shows something of its inside"]),
                "{r:#?}"
            );
            let log = f.v.repair(PLAIN).unwrap();
            let ctx = format!("change {i}, locked {locked}");
            // (That it is locked is always told.)
            let refused = usize::from(locked);
            assert!(log.after.ok(), "{ctx}: {log:#?}");
            assert_eq!(log.refused.len(), refused, "{ctx}: {log:#?}");
            let again = f.v.repair(PLAIN).unwrap();
            assert!(!says(&again.actions, &["its inside"]), "{ctx}: {again:#?}");
            let now = f.v.store.get(ROOT_TREE, &key).unwrap().unwrap();
            let now = SubvolRef::parse(&now).unwrap();
            assert_eq!((now.next_ino(), now.pending_ino()), (0, 0), "{ctx}");
            assert_eq!(now.dir_hash_key(), [0; 16], "{ctx}");
            assert_files(&mut f);
        }
    }
}

/// While an encrypted subvolume that was given up is being deleted, its item is right.
#[test]
fn the_item_of_a_tree_that_was_given_up_is_right() {
    let mut f = fixture(0xdb);
    let enc = f.enc;
    f.v.crypt_lock(enc).unwrap();
    let key = Key::new(enc, T_SUBVOL, 0);
    put(&mut f.v, key, b"junk");
    let disk = f.v.into_dev();
    let run = |left: u64| {
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.store.dev.left = left;
        let _ = v.repair(dropping(enc));
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used)
    };
    let (_, writes) = run(1 << 40);
    let mut seen = 0;
    for n in 0..=writes {
        let mut v = mount_as_it_is(run(n).0);
        let Some(raw) = v.store.get(ROOT_TREE, &key).unwrap() else {
            continue;
        };
        if raw == b"junk" {
            continue;
        }
        seen += 1;
        let r = v.check();
        assert!(!says(&r.problems, &["wrong value"]), "{n}: {r:#?}");
    }
    assert!(seen > 0);
}
