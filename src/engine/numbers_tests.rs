// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair raises each number that is given out next before it makes anything
//! new (REPAIR 3, step 4).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use crate::error::NxfsError;
use crate::format::{END_INODE, END_SUBVOL};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

/// Change trees by hand, in one commit.
fn edit<T>(v: &mut Vol, f: impl FnOnce(&mut Vol) -> T) -> T {
    v.store.begin().unwrap();
    let r = f(v);
    v.store.commit((1, 0)).unwrap();
    r
}

fn read(v: &mut Vol, id: u64, name: &[u8]) -> Vec<u8> {
    v.select_subvol(id).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, name).unwrap();
    let mut buf = vec![0u8; 4096];
    v.read_at(f, 0, &mut buf).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    buf
}

/// Repair does this and no more. (The bitmaps are always worked out again.)
fn assert_repaired(v: &mut Vol, actions: usize, ctx: &str) {
    let refused = repaired(v, actions, ctx);
    assert!(refused.is_empty(), "{ctx}: {refused:#?}");
}

/// The same; returns what it refused.
fn repaired(v: &mut Vol, actions: usize, ctx: &str) -> Vec<String> {
    let log = v.repair(RepairOptions::default()).unwrap();
    let bitmaps = |a: &&String| a.starts_with("bitmaps and numbers of used blocks");
    let other = log.actions.len() - log.actions.iter().filter(bitmaps).count();
    assert_eq!(other, actions, "{ctx}: {log:#?}");
    assert!(log.after.ok(), "{ctx}: {log:#?}");
    log.refused
}

#[test]
fn a_low_subvolume_number_overwrites_nothing() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 4096]).unwrap();
    let a = v.snapshot(b"a", true).unwrap();
    let b = v.snapshot(b"b", true).unwrap();
    v.write_at(f, 0, &[2u8; 4096]).unwrap();
    clean(&mut v);
    let next = v.store.peek_next_subvol_id();
    assert_eq!(next, b + 1);
    for wrong in [0, 1, FIRST_SUBVOL, a, b, END_SUBVOL + 1, u64::MAX] {
        let ctx = alloc::format!("{wrong}");
        edit(&mut v, |v| v.store.set_next_subvol_id(wrong).unwrap());
        assert!(!v.check().ok(), "{ctx}");
        assert_repaired(&mut v, 1, &ctx);
        assert_eq!(v.store.peek_next_subvol_id(), next, "{ctx}");
        assert_repaired(&mut v, 0, &ctx);
    }
    let c = v.snapshot(b"c", true).unwrap();
    assert_eq!(c, next);
    for (id, byte) in [(FIRST_SUBVOL, 2), (a, 1), (b, 1), (c, 2)] {
        assert_eq!(read(&mut v, id, b"f"), [byte; 4096], "{id}");
    }
    clean(&mut v);
}

#[test]
fn an_inode_number_past_the_end_is_corrected() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    edit(&mut v, |v| {
        v.edit_subvol(FIRST_SUBVOL, |sv| sv.next_ino = u64::MAX)
            .unwrap();
    });
    assert!(!v.check().ok());
    assert_repaired(&mut v, 1, "past the end");
    assert_eq!(v.create(root, b"g", 0o644).unwrap().ino, f.ino + 1);
    clean(&mut v);
}

/// The last number is given to nothing, and is no fault.
#[test]
fn the_numbers_can_end() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    v.create(root, b"f", 0o644).unwrap();
    edit(&mut v, |v| {
        v.store.set_next_subvol_id(END_SUBVOL).unwrap();
        v.edit_subvol(FIRST_SUBVOL, |sv| sv.next_ino = END_INODE)
            .unwrap();
    });
    for _ in 0..2 {
        assert_eq!(v.snapshot(b"s", false), Err(NxfsError::NoSpace));
        assert_eq!(v.create(root, b"g", 0o644), Err(NxfsError::NoSpace));
        assert_eq!(v.mkdir(root, b"g", 0o755), Err(NxfsError::NoSpace));
        v.sync().unwrap();
        clean(&mut v);
        // (REPAIR 3, step 4: the report says that nothing new can be made.)
        let refused = repaired(&mut v, 0, "at the end");
        assert_eq!(refused.len(), 2, "{refused:#?}");
        assert!(refused.iter().all(|r| r.contains("no number is left")));
    }
}

/// With a number that is too low, a write into preallocated blocks changes them for the
/// snapshot too.
#[test]
fn the_number_of_the_last_snapshot_is_corrected() {
    for past in [true, false] {
        for both in [true, false] {
            let ctx = alloc::format!("past {past}, both {both}");
            let mut v = vol(4096, 1024);
            let root = v.root().unwrap();
            let f = v.create(root, b"f", 0o644).unwrap();
            v.fallocate(f, 0, 0, 8192).unwrap();
            v.write_at(f, 0, &[1u8; 4096]).unwrap();
            let snap = v.snapshot(b"snap", true).unwrap();
            v.create(root, b"later", 0o644).unwrap();
            clean(&mut v);
            let is = v.subvol_item(FIRST_SUBVOL).unwrap().last_snapshot;
            let wrong = if past { 0 } else { u64::MAX };
            edit(&mut v, |v| {
                v.edit_subvol(FIRST_SUBVOL, |sv| sv.last_snapshot = wrong)
                    .unwrap();
                if both {
                    v.edit_subvol(snap, |sv| sv.last_snapshot = wrong).unwrap();
                }
            });
            let now = v.store.generation();
            assert!(!v.check().ok(), "{ctx}");
            assert_repaired(&mut v, 1 + usize::from(both), &ctx);
            let new = v.subvol_item(FIRST_SUBVOL).unwrap().last_snapshot;
            if past {
                assert_eq!(new, is, "{ctx}");
            } else {
                assert!((now..=v.store.generation()).contains(&new), "{ctx}");
            }
            assert_repaired(&mut v, 0, &ctx);
            v.write_at(f, 0, &[9u8; 8192]).unwrap();
            let old = read(&mut v, snap, b"f");
            assert_eq!(old, [1u8; 4096], "{ctx}");
            clean(&mut v);
        }
    }
}
