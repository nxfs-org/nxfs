// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `Volume::set_file_flags`: the attributes of `chattr`. The engine keeps "immutable" and
//! "append only", and does not obey them.

use alloc::vec;

use super::crypt_store_tests::enc_vol;
use super::format::BLOCK;
use super::fs::*;
use super::fs_tests::{clean, vol};
use crate::error::NxfsError;

const ALL: u64 = INODE_COMPRESS | INODE_IMMUTABLE | INODE_APPEND;

#[test]
fn flags_are_set_and_cleared_in_one_step() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let bits = [INODE_IMMUTABLE, INODE_APPEND, INODE_COMPRESS];
    let some = |n: usize| -> u64 { (0..3).filter(|b| n >> b & 1 != 0).map(|b| bits[b]).sum() };
    let mut have = 0;
    for n in 0..64 {
        let (set, clear) = (some(n % 8), some(n / 8));
        let (_, was) = (v.set_now((5000 + n as u64, 0)), v.getattr(f).unwrap());
        let got = v.set_file_flags(f, set, clear);
        let is = v.getattr(f).unwrap();
        if set & clear != 0 {
            assert_eq!(got, Err(NxfsError::Invalid));
            assert_eq!((is.flags, is.ctime), (was.flags, was.ctime));
            continue;
        }
        got.unwrap();
        have = have & !clear | set;
        assert_eq!((is.flags, is.mtime), (have, was.mtime), "{n}");
        assert_eq!(is.ctime, (5000 + n as u64, 0));
    }
    v.set_file_flags(f, ALL, 0).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let mut v = Volume::mount(v.unmount().unwrap(), false, (9000, 0)).unwrap();
    assert_eq!(v.getattr(f).unwrap().flags, ALL);
}

#[test]
fn flags_that_a_file_cannot_have_are_refused() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let l = v.symlink(root, b"l", b"f").unwrap();
    let p = v.mknod(root, b"p", S_IFIFO | 0o644, 0).unwrap();
    for other in [1 << 2, 1 << 5, 1 << 31, 1 << 32, 1 << 63] {
        assert_eq!(v.set_file_flags(f, other, 0), Err(NxfsError::Invalid));
        assert_eq!(v.set_file_flags(f, 0, other), Err(NxfsError::Invalid));
    }
    for flag in [INODE_IMMUTABLE, INODE_APPEND] {
        v.set_file_flags(d, flag, 0).unwrap();
        assert_eq!(v.set_file_flags(l, flag, 0), Err(NxfsError::Invalid));
        assert_eq!(v.set_file_flags(p, flag, 0), Err(NxfsError::Invalid));
    }
    for r in [d, l, p] {
        let with = INODE_COMPRESS | INODE_IMMUTABLE;
        assert_eq!(v.set_file_flags(r, with, 0), Err(NxfsError::Invalid));
    }
    assert_eq!(v.getattr(d).unwrap().flags, INODE_IMMUTABLE | INODE_APPEND);
    clean(&mut v);
}

/// A snapshot has the flags of its time. What takes the data of a file does not take them.
#[test]
fn a_snapshot_keeps_the_flags_and_a_clone_does_not_take_them() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![7; 4 * BLOCK]).unwrap();
    v.set_file_flags(f, INODE_IMMUTABLE, 0).unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    v.clone_range(f, 0, g, 0, 4 * BLOCK as u64).unwrap();
    assert_eq!(v.getattr(g).unwrap().flags, 0);
    let snap = v.snapshot(b"snap", false).unwrap();
    v.set_file_flags(f, INODE_APPEND, INODE_IMMUTABLE).unwrap();
    v.select_subvol(snap).unwrap();
    assert_eq!(v.getattr(f).unwrap().flags, INODE_IMMUTABLE);
    clean(&mut v);
}

/// The engine does not obey the flags: files that have them can be deleted and written, or
/// a user would get an error for data that was accepted before.
#[test]
fn the_engine_works_on_files_with_flags() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_file_flags(f, INODE_IMMUTABLE | INODE_APPEND, 0)
        .unwrap();
    v.write_at(f, 0, &vec![7; 4 * BLOCK]).unwrap();
    v.unlink(root, b"f").unwrap();
    v.reclaim(1000).unwrap();
    clean(&mut v);
}

/// Without this, a protected file on a full volume could never be deleted.
#[test]
fn flags_can_be_changed_on_a_full_volume() {
    for batched in [false, true] {
        let mut v = vol(4096, 1024);
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 500,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.set_file_flags(f, INODE_IMMUTABLE, 0).unwrap();
        let mut at = 0;
        let g = v.create(root, b"g", 0o644).unwrap();
        for len in [64 * BLOCK, BLOCK] {
            while v.write_at(g, at, &vec![3; len]).is_ok() {
                at += len as u64;
            }
        }
        let mut n = 0;
        while v
            .create(root, &alloc::format!("n{n}").into_bytes(), 0o644)
            .is_ok()
        {
            n += 1;
        }
        assert_eq!(v.create(root, b"no", 0o644), Err(NxfsError::NoSpace));
        for _ in 0..20 {
            v.set_file_flags(f, INODE_APPEND, INODE_IMMUTABLE).unwrap();
            v.set_file_flags(f, INODE_IMMUTABLE, INODE_APPEND).unwrap();
        }
        v.set_file_flags(f, 0, INODE_IMMUTABLE).unwrap();
        v.unlink(root, b"f").unwrap();
        v.sync().unwrap();
        clean(&mut v);
    }
}

#[test]
fn flags_work_in_an_encrypted_subvolume() {
    let (mut v, enc, key) = enc_vol(0xd3);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[5; 2 * BLOCK]).unwrap();
    let set = INODE_IMMUTABLE | INODE_APPEND;
    v.set_file_flags(f, set, 0).unwrap();
    v.set_file_flags(root, INODE_APPEND, 0).unwrap();
    v.sync().unwrap();
    let mut v = Volume::mount(v.unmount().unwrap(), false, (9000, 0)).unwrap();
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_eq!(v.getattr(f).unwrap().flags, set);
    assert_eq!(v.getattr(root).unwrap().flags, INODE_APPEND);
    let mut got = [0; 2 * BLOCK];
    v.read_at(f, 0, &mut got).unwrap();
    assert_eq!(got, [5; 2 * BLOCK]);
    clean(&mut v);
}
