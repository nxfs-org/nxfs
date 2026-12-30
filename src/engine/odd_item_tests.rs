// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Findings that hide nothing: they neither end a check early, nor keep a subvolume from
//! being salvaged, and repair puts the fields right.

use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_repair_tests::fixture;
use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::repair_lost_tests::{hurt, leaves, scattered};
use crate::format::items::subvol::{SubvolMut, SubvolRef};
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn item(v: &mut Vol, id: u64) -> Vec<u8> {
    let key = Key::new(id, T_SUBVOL, 0);
    v.store.get(ROOT_TREE, &key).unwrap().unwrap()
}

fn edit(v: &mut Vol, id: u64, f: impl FnOnce(&mut SubvolMut<'_>)) {
    let mut raw = item(v, id);
    f(&mut SubvolMut::over(&mut raw).unwrap());
    put(v, id, &raw);
}

fn put(v: &mut Vol, id: u64, raw: &[u8]) {
    let key = Key::new(id, T_SUBVOL, 0);
    tamper(v, |v| {
        v.store.insert(ROOT_TREE, key, raw).unwrap();
    });
}

/// A volume with a file, a snapshot, and one block of data that is damaged.
fn sample() -> (Vol, u64) {
    let mut v = vol(8192, 1024);
    let f = scattered(&mut v, "db", 5);
    let snap = v.snapshot(b"s", true).unwrap();
    clean(&mut v);
    let from = Key::new(f.ino, T_EXTENT_DATA, 0);
    let to = Key::new(f.ino, T_EXTENT_DATA + 1, 0);
    let m = v.store.range(FIRST_SUBVOL, from, to, 1).unwrap();
    let e = FileExtent::decode(&m[0].1).unwrap();
    (hurt(v, &[e.disk_start]), snap)
}

fn names_the_file(v: &mut Vol) -> bool {
    let notes = v.check().notes;
    notes.iter().any(|n| n.contains("damaged file: /db"))
}

#[test]
fn an_odd_field_does_not_hide_lost_data_and_is_put_right() {
    let (v, snap) = sample();
    let disk = v.into_dev();
    type Edit = fn(&mut SubvolMut<'_>);
    let edits: [(&str, Edit); 6] = [
        ("creation time", |m| {
            m.set_created_nanos(u32::MAX);
        }),
        ("number of birth", |m| {
            m.set_birth(0);
        }),
        ("number of birth", |m| {
            m.set_birth(u64::MAX);
        }),
        ("last snapshot", |m| {
            m.set_last_snapshot(u64::MAX);
        }),
        ("parent", |m| {
            m.set_parent(3);
        }),
        ("inode with unfinished work", |m| {
            m.set_pending_ino(9);
        }),
    ];
    for (field, f) in edits {
        for id in [FIRST_SUBVOL, snap] {
            let ctx = alloc::format!("{field} of {id}");
            let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
            assert!(names_the_file(&mut v), "{ctx}");
            edit(&mut v, id, f);
            let r = v.check();
            let odd = |p: &String| p.contains("wrong value in its item") && p.contains(field);
            assert!(r.problems.iter().any(odd), "{ctx}: {:#?}", r.problems);
            assert!(names_the_file(&mut v), "{ctx}");
            let log = v.repair(RepairOptions::default()).unwrap();
            assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
            let raw = item(&mut v, id);
            let vol = v.store.item_volume();
            assert_eq!(
                SubvolRef::over(&raw).unwrap().odd_field(&vol),
                None,
                "{ctx}"
            );
            let left = v.check().problems;
            assert!(
                !left.iter().any(|p| p.contains("subvolume")),
                "{ctx}: {left:#?}"
            );
            assert!(names_the_file(&mut v), "{ctx}");
        }
    }
}

#[test]
fn a_name_that_is_none_is_replaced() {
    let (mut v, snap) = sample();
    let mut raw = item(&mut v, snap);
    let at = raw.len() - 1;
    raw[at] = b'/';
    put(&mut v, snap, &raw);
    assert!(names_the_file(&mut v));
    v.repair(RepairOptions::default()).unwrap();
    let name = v.subvol_item(snap).unwrap().name;
    assert_eq!(name, alloc::format!("subvolume-{snap}").into_bytes());
    assert!(names_the_file(&mut v));
}

#[test]
fn a_damaged_label_copy_does_not_hide_lost_data() {
    let (mut v, _) = sample();
    // (A mount would write it again.)
    v.store.dev.write_block(48, &[0; BLOCK]).unwrap();
    let r = v.check();
    assert!(r.problems.iter().any(|p| p.starts_with("labels: ")));
    assert!(names_the_file(&mut v));
}

/// A check that ends early says so.
#[test]
fn a_check_that_cannot_go_on_says_it() {
    let mut v = vol(8192, 1024);
    scattered(&mut v, "db", 300);
    let not_all = |v: &mut Vol| {
        let notes = v.check().notes;
        notes.iter().any(|n| n.contains("were not checked"))
    };
    assert!(!not_all(&mut v));
    let l = leaves(&mut v, FIRST_SUBVOL);
    let mut v = hurt(v, &[l[l.len() / 2].0]);
    assert!(not_all(&mut v));
}

/// A key slot of a plain subvolume, whole or not, is no reason to take the subvolume for
/// an encrypted one, if its root node says what it is.
#[test]
fn a_plain_subvolume_with_a_stray_key_slot_can_be_salvaged() {
    let mut enc = fixture(0x31);
    for slot in [0u64, 1] {
        let key = Key::new(enc.enc, T_CRYPT_ROOT, slot);
        let real = enc.v.store.get(ROOT_TREE, &key).unwrap().unwrap();
        for value in [real, b"junk".to_vec()] {
            let mut v = vol(8192, 1024);
            scattered(&mut v, "db", 300);
            let root = v.root().unwrap();
            for i in 0..60u8 {
                let name = alloc::format!("f{i}");
                let f = v.create(root, name.as_bytes(), 0o644).unwrap();
                v.write_at(f, 0, &[i; 100]).unwrap();
            }
            let l = leaves(&mut v, FIRST_SUBVOL);
            assert!(l.len() > 2);
            tamper(&mut v, |v| {
                let key = Key::new(FIRST_SUBVOL, T_CRYPT_ROOT, slot);
                v.store.insert(ROOT_TREE, key, &value).unwrap();
            });
            let l = leaves(&mut v, FIRST_SUBVOL);
            let mut v = hurt(v, &[l[l.len() / 2].0]);
            let log = v.repair(SALVAGE).unwrap();
            assert!(!log.lost.is_empty(), "{log:#?}");
            let damaged = |p: &String| p.contains("damaged node");
            assert!(!log.after.problems.iter().any(damaged), "{log:#?}");
        }
    }
}

/// Two fields at once, one of which is for another step of the repair.
#[test]
fn one_repair_is_enough_for_two_odd_fields() {
    let mut f = fixture(0x31);
    let flags = f.v.subvol_item(f.enc).unwrap().flags;
    edit(&mut f.v, f.enc, |m| {
        m.set_flags(flags | SUBVOL_BASIC).set_parent(3);
    });
    let log = f.v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
}
