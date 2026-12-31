// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Permissions, owners, times and attributes that keep their length can be changed on
//! a full volume, and it can still be emptied after that.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crash_tests::CrashDisk;
use super::crypt_store_tests::{create_enc_root, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::pool::{Pool, PoolShape};
use super::space_tests::{down_to_the_floor, fits};
use super::store::{Class, Cost};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const CAPABILITY: &[u8] = b"security.capability";
const MODE: u32 = 0o7777;
const FILES: usize = 40;

struct Full {
    files: Vec<InodeRef>,
    /// Names of what fills the volume.
    last: Vec<String>,
}

fn check<D: BlockDevice>(v: &mut Volume<D>, what: &str) {
    v.sync().unwrap();
    let r = v.check();
    assert!(r.ok(), "{what}: {:#?}", r.problems);
}

fn chmod<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef, mode: u32) -> Result<()> {
    v.setattr(r, Some(mode), None, None, None, None).map(|_| ())
}

/// Attributes of `len` bytes, until there is no block left that work which gives space
/// back may use for one more, also after a commit.
fn attributes<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef, len: usize) {
    let (mut n, mut before) = (0, None);
    while before != Some(n) {
        before = Some(n);
        while fits("attribute", {
            let name = format!("user.{len}.{n}");
            v.grouped(Class::Giving, Cost::NONE.guessed(), |v| {
                v.set_xattr(f, name.as_bytes(), &vec![6; len], 0)
            })
        }) {
            n += 1;
        }
        v.sync().unwrap();
    }
}

/// Files with attributes, and no block left that work which gives space back may use.
fn fill<D: BlockDevice>(v: &mut Volume<D>, snapshot: bool) -> (Full, Option<u64>) {
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..FILES {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.set_xattr(f, b"user.short", &[1; 700], 0).unwrap();
        v.set_xattr(f, b"user.other", &[2; 100], 0).unwrap();
        v.set_xattr(f, b"user.long", &[3; 5000], 0).unwrap();
        v.set_xattr(f, CAPABILITY, &[4; 20], 0).unwrap();
        files.push(f);
    }
    let snap = snapshot.then(|| v.snapshot(b"snap", true).unwrap());
    let full = v.create(root, b"full", 0o644).unwrap();
    let mut at = 0;
    while fits("write", v.write_at(full, at, &[1; BLOCK]).map(|_| ())) {
        at += 2 * BLOCK as u64;
    }
    // Where data has space of its own there can still be a lot for nodes.
    attributes(v, full, 1000);
    // (Work that was put off can give space back.)
    let mut last = down_to_the_floor(v, full);
    v.sync().unwrap();
    while fits("create", {
        let name = format!("more{}", last.len());
        let r = v.create(root, name.as_bytes(), 0o644).map(|_| ());
        r.inspect(|()| last.push(name))
    }) {}
    attributes(v, full, 1);
    v.sync().unwrap();
    last.push("full".into());
    (Full { files, last }, snap)
}

fn empty<D: BlockDevice>(v: &mut Volume<D>, full: &Full, what: &str) {
    let root = v.root().unwrap();
    let files = (0..FILES).map(|i| format!("f{i}"));
    for name in files.chain(full.last.iter().cloned()) {
        v.unlink(root, name.as_bytes())
            .unwrap_or_else(|e| panic!("{what}: {name}: {e:?}"));
    }
    v.sync().unwrap();
    check(v, what);
    v.create(root, b"new", 0o644).unwrap();
}

fn free<D: BlockDevice>(v: &mut Volume<D>) -> u64 {
    v.sync().unwrap();
    let (total, used, _) = v.statfs();
    total - used
}

/// Everything that keeps its length, many times: nothing is used up.
fn change_all<D: BlockDevice>(v: &mut Volume<D>, full: &Full, what: &str) {
    let mut left = Vec::new();
    for round in 0..12u8 {
        for &f in &full.files {
            let ok = |what2: &str, r: Result<()>| {
                r.unwrap_or_else(|e| panic!("{what}, round {round}: {what2}: {e:?}"));
            };
            let mode = 0o600 | u32::from(round);
            ok("chmod", chmod(v, f, mode));
            let id = 1000 + u32::from(round);
            let time = Some((u64::from(round), 5));
            let r = v.setattr(f, None, Some(id), Some(id), time, time);
            ok("chown, times", r.map(|_| ()));
            let len = 700 - usize::from(round);
            ok("set", v.set_xattr(f, b"user.short", &vec![round; len], 0));
            let promised = SetAttr {
                mtime: Some((77, 7)),
                ..SetAttr::default()
            };
            ok("times", v.setattr_promised(f, &promised).map(|_| ()));
            let i = v.getattr(f).unwrap();
            assert_eq!(i.mode & MODE, mode, "{what}");
            assert_eq!((i.uid, i.mtime), (id, (77, 7)), "{what}");
            assert_eq!(i.xattr_count, 4, "{what}");
            assert_eq!(v.get_xattr(f, b"user.short").unwrap(), vec![round; len]);
            assert_eq!(v.get_xattr(f, b"user.other").unwrap(), [2; 100]);
        }
        left.push(free(v));
    }
    // (The tree of the extents can get larger, but it does not go on doing so.)
    let (early, late) = (left[3..6].iter().min(), left[9..].iter().min());
    assert!(late.unwrap() + 8 >= *early.unwrap(), "{what}: {left:?}");
}

/// What needs more room is refused, and nothing has changed.
fn refuse_the_rest<D: BlockDevice>(v: &mut Volume<D>, full: &Full, what: &str) {
    let f = full.files[3];
    for (name, len) in [
        (&b"user.new"[..], 1),
        (b"user.other", 101),
        (b"user.other", 3000),
        (b"user.long", 5000),
    ] {
        let old = v.get_xattr(f, name);
        let r = v.set_xattr(f, name, &vec![9; len], 0);
        assert!(!fits(what, r), "{what}: {name:?} with {len} bytes");
        assert_eq!(v.get_xattr(f, name), old, "{what}");
    }
    let create = v.set_xattr(f, b"user.other", &[1], XATTR_CREATE);
    assert_eq!(create, Err(NxfsError::Exist), "{what}");
    let replace = v.set_xattr(f, b"user.new", &[1], XATTR_REPLACE);
    assert_eq!(replace, Err(NxfsError::NoData), "{what}");
}

fn all<D: BlockDevice>(v: &mut Volume<D>, what: &str) {
    let (full, _) = fill(v, false);
    refuse_the_rest(v, &full, what);
    change_all(v, &full, what);
    check(v, what);
    refuse_the_rest(v, &full, what);
    // The capabilities go with a change of the owner.
    let strip = Strip {
        mode: 0,
        capability: true,
    };
    for &f in &full.files {
        v.with_strip(strip, |v| v.setattr(f, None, Some(7), None, None, None))
            .unwrap_or_else(|e| panic!("{what}: {e:?}"));
        assert_eq!(v.get_xattr(f, CAPABILITY), Err(NxfsError::NoData), "{what}");
    }
    check(v, what);
    empty(v, &full, what);
}

fn raidz() -> Volume<Pool<MemoryDisk>> {
    let disks = (0..3).map(|_| MemoryDisk::new(6000)).collect();
    let shape = PoolShape::of(PROFILE_RAIDZ1, 2048).unwrap();
    Volume::format_pool(disks, &shape, UUID, HKEY, (1, 0), 0).unwrap()
}

#[test]
fn what_keeps_its_length_can_change_on_a_full_volume() {
    for batched in [false, true] {
        let durability = match batched {
            false => Durability::PerCall,
            true => Durability::Batched {
                max_dirty_nodes: 2048,
            },
        };
        let what = |name: &str| format!("{name}, batched={batched}");
        let mut v = vol(4096, 512);
        v.set_durability(durability).unwrap();
        all(&mut v, &what("single"));
        let mut v = raidz();
        v.set_durability(durability).unwrap();
        all(&mut v, &what("raidz"));
        let mut v = vol_features(4096, 512, WITH_INLINE);
        let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        v.set_durability(durability).unwrap();
        all(&mut v, &what("encrypted"));
    }
}

/// Beside a snapshot the first change of a node needs room for good. The changes stop
/// before the snapshot could not be deleted any more, and go on after that.
#[test]
fn changes_beside_a_snapshot_leave_room_to_delete_it() {
    let mut v = vol(4096, 512);
    let (full, snap) = fill(&mut v, true);
    let mut refused = 0;
    for round in 0..4 {
        for &f in &full.files {
            let old = v.getattr(f).unwrap().mode & MODE;
            let mode = 0o700 | round;
            let done = fits("chmod", chmod(&mut v, f, mode));
            let done2 = fits("set", v.set_xattr(f, b"user.short", &[5; 700], 0));
            let now = v.getattr(f).unwrap().mode & MODE;
            assert_eq!(now, if done { mode } else { old });
            refused += u32::from(!done) + u32::from(!done2);
        }
    }
    assert!(refused > 0, "there was room for everything");
    check(&mut v, "beside a snapshot");
    v.delete_subvol(snap.unwrap()).unwrap();
    v.sync().unwrap();
    change_all(&mut v, &full, "without the snapshot");
    empty(&mut v, &full, "without the snapshot");
}

/// Beside a snapshot, changes that nobody was promised stop where ordinary work stops:
/// what is kept for promised changes stays.
#[test]
fn changes_beside_a_snapshot_leave_room_for_promised_ones() {
    let mut v = vol(4096, 512);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..200 {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.set_xattr(f, b"user.short", &[1; 1000], 0).unwrap();
        files.push(f);
    }
    v.snapshot(b"snap", true).unwrap();
    let full = v.create(root, b"full", 0o644).unwrap();
    // Down to what ordinary work has to leave. (No estimate: only that counts.)
    let any = Cost::NONE.guessed();
    let (mut at, mut before) = (0, None);
    while before != Some(at) {
        before = Some(at);
        while fits("write", {
            v.grouped(Class::Adding, any, |v| {
                v.write_at(full, at, &[1; BLOCK]).map(|_| ())
            })
        }) {
            at += 2 * BLOCK as u64;
        }
        v.sync().unwrap();
    }
    let mut left = Vec::new();
    for round in 0..4 {
        left.clear();
        for &f in &files {
            let done = fits("chmod", chmod(&mut v, f, 0o700 | round));
            let done2 = fits("set", v.set_xattr(f, b"user.short", &[5; 1000], 0));
            if !done && !done2 {
                left.push(f);
            }
        }
        v.sync().unwrap();
    }
    assert!(left.len() >= 8, "only {} files were refused", left.len());
    let times = SetAttr {
        mtime: Some((77, 7)),
        ..SetAttr::default()
    };
    for &f in left.iter().rev().take(8) {
        v.setattr_promised(f, &times).unwrap();
        assert_eq!(v.getattr(f).unwrap().mtime, (77, 7));
    }
    check(&mut v, "promised beside a snapshot");
}

/// A power cut at any write leaves the old mode and value or the new ones.
#[test]
fn a_power_cut_during_a_change_on_a_full_volume() {
    let mut v = Volume::format_features(CrashDisk::new(2048), UUID, HKEY, (1, 0), 512, 0).unwrap();
    let (full, _) = fill(&mut v, false);
    for round in 0..3u8 {
        let f = full.files[7];
        let old = (v.getattr(f).unwrap().mode, v.get_xattr(f, b"user.short"));
        let base = v.store.dev.image();
        v.store.dev.clear_log();
        let step = |v: &mut Volume<CrashDisk>| match round {
            0 => chmod(v, f, 0o711),
            1 => v.set_xattr(f, b"user.short", &[8; 700], 0),
            _ => v.set_xattr(f, b"user.short", &[9; 10], 0),
        };
        step(&mut v).unwrap();
        let new = (v.getattr(f).unwrap().mode, v.get_xattr(f, b"user.short"));
        assert_ne!(old, new);
        for (i, (k, img)) in v.store.dev.crash_images(&base).into_iter().enumerate() {
            let what = format!("round {round}, cut at {k} ({i})");
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (9, 0))
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let have = (v.getattr(f).unwrap().mode, v.get_xattr(f, b"user.short"));
            assert!(have == new || have == old, "{what}");
            check(&mut v, &what);
            step(&mut v).unwrap_or_else(|e| panic!("{what}: {e:?}"));
        }
    }
    empty(&mut v, &full, "after the cuts");
}

/// Beside a snapshot, the flag does not take the room that is kept for deletions.
#[test]
fn the_flag_for_compression_leaves_room_to_delete_a_snapshot() {
    let mut v = vol(4096, 1024);
    let (full, snap) = fill(&mut v, true);
    let mut refused = 0;
    for round in 0..4 {
        for &f in &full.files {
            match v.set_compression(f, round % 2 == 0) {
                Ok(()) => {}
                Err(NxfsError::NoSpace) => refused += 1,
                Err(e) => panic!("{e:?}"),
            }
        }
        v.sync().unwrap();
    }
    assert!(refused > 0);
    check(&mut v, "flags beside a snapshot");
    v.delete_subvol(snap.unwrap()).unwrap();
    empty(&mut v, &full, "flags beside a snapshot");
}

/// The flag for compression can be taken away and given on a full volume.
#[test]
fn the_flag_for_compression_can_change_on_a_full_volume() {
    let mut v = vol(4096, 1024);
    let (full, _) = fill(&mut v, false);
    for on in [true, false] {
        for &f in &full.files {
            v.set_compression(f, on).unwrap();
        }
        check(&mut v, "flags");
    }
    empty(&mut v, &full, "flags");
}
