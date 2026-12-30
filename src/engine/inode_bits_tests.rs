// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Each single wrong bit in the item of an inode, and in the type of that item
//! (REPAIR 6, test 18). The CRCs around it are right.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

/// The byte of an inode item with the type, in its upper half.
const TYPE_AT: usize = 33;

/// What can be seen of a file: path, inode, mode, links, size, contents or target.
type Seen = (String, u64, u32, u32, u64, Vec<u8>);

fn sample() -> Vol {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o750).unwrap();
    let empty = v.mkdir(root, b"nothing", 0o700).unwrap();
    v.set_xattr(empty, b"user.a", b"b", 0).unwrap();
    for (i, size) in [0usize, 100, 30_000].into_iter().enumerate() {
        let f = v.create(d, format!("f{i}").as_bytes(), 0o640).unwrap();
        v.write_at(f, 0, &vec![i as u8 + 1; size]).unwrap();
        v.set_xattr(f, b"user.a", &[i as u8; 50], 0).unwrap();
    }
    let f = v.lookup(d, b"f2").unwrap();
    v.link(f, root, b"hard").unwrap();
    v.symlink(d, b"link", b"f2").unwrap();
    for (name, mode) in [("fifo", 0o010_600), ("sock", 0o140_600)] {
        v.mknod(d, name.as_bytes(), mode, 0).unwrap();
    }
    clean(&mut v);
    v
}

fn look(v: &mut Vol, dir: InodeRef, path: &str, out: &mut Vec<Seen>) {
    let names = v.readdir(dir, 0, usize::MAX).unwrap();
    for name in names.into_iter().map(|e| e.name) {
        if name == *b"." || name == *b".." {
            continue;
        }
        let f = v.lookup(dir, &name).unwrap();
        let a = v.getattr(f).unwrap();
        let path = format!("{path}/{}", String::from_utf8(name).unwrap());
        let mut b = Vec::new();
        match a.mode & S_IFMT {
            S_IFREG => {
                b = vec![0; a.size as usize];
                assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()), "{path}");
            }
            S_IFLNK => b = v.readlink(f).unwrap(),
            _ => {}
        }
        out.push((path.clone(), f.ino, a.mode, a.nlink, a.size, b));
        if a.mode & S_IFMT == S_IFDIR {
            look(v, f, &path, out);
        }
    }
}

fn all(v: &mut Vol) -> Vec<Seen> {
    let mut out = Vec::new();
    let root = v.root().unwrap();
    look(v, root, "", &mut out);
    out.sort();
    out
}

fn mount(d: MemoryDisk) -> Vol {
    Volume::mount(d, false, (6, 0)).unwrap()
}

fn inodes(v: &mut Vol) -> Vec<(Key, Vec<u8>)> {
    let mut all = v
        .store
        .range(FIRST_SUBVOL, Key::MIN, Key::MAX, usize::MAX)
        .unwrap();
    all.retain(|(k, _)| k.ty == T_INODE);
    all
}

/// One wrong bit in the type of a file: its names say the right one. A plain repair
/// corrects it, and everything is as it was.
#[test]
fn a_wrong_bit_in_the_type_of_a_file_is_corrected() {
    let mut v = sample();
    let before = all(&mut v);
    let items = inodes(&mut v);
    let disk = v.into_dev();
    for (k, item) in &items {
        for bit in 4..8 {
            let ctx = format!("inode {}, bit {}", k.objectid, bit + 8);
            let mut v = mount(disk.clone());
            let mut bad = item.clone();
            bad[TYPE_AT] ^= 1 << bit;
            tamper(&mut v, |v| {
                v.store.insert(FIRST_SUBVOL, *k, &bad).map(|_| ()).unwrap();
            });
            assert!(!v.check().ok(), "{ctx}");
            let log = v.repair(RepairOptions::default());
            let log = log.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            assert!(log.after.ok() && log.lost.is_empty(), "{ctx}: {log:#?}");
            let now = all(&mut mount(v.into_dev()));
            assert_eq!(now, before, "{ctx}: {log:#?}");
        }
    }
}

/// One wrong bit in the type of the item itself: a plain repair loses nothing by that.
/// With the right bit everything is there again.
#[test]
fn a_wrong_bit_in_the_type_of_an_inode_item_loses_nothing() {
    let mut v = sample();
    let before = all(&mut v);
    let items = inodes(&mut v);
    let disk = v.into_dev();
    for (k, item) in &items {
        for bit in 0..8 {
            let ty = k.ty ^ (1 << bit);
            let bad = Key::new(k.objectid, ty, k.offset);
            let ctx = format!("{k:?} -> {ty}");
            let mut v = mount(disk.clone());
            if v.store.get(FIRST_SUBVOL, &bad).unwrap().is_some() {
                continue;
            }
            let swap = |v: &mut Vol, from: Key, to: Key| {
                tamper(v, |v| {
                    v.store.delete(FIRST_SUBVOL, &from).unwrap();
                    v.store.insert(FIRST_SUBVOL, to, item).map(|_| ()).unwrap();
                });
            };
            swap(&mut v, *k, bad);
            for _ in 0..2 {
                let log = v.repair(RepairOptions::default());
                let log = log.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                // (Without a root folder nothing could be opened: that is made anew.)
                let root = |l: &String| l.contains("inode of the root directory");
                let told = k.objectid == ROOT_INO && log.lost.iter().all(root);
                assert!(log.lost.is_empty() || told, "{ctx}: {log:#?}");
            }
            if k.objectid == ROOT_INO {
                let here = v.store.get(FIRST_SUBVOL, k).unwrap();
                if here.is_some() {
                    tamper(&mut v, |v| {
                        v.store.delete(FIRST_SUBVOL, k).unwrap();
                    });
                }
            }
            swap(&mut v, bad, *k);
            let log = v.repair(RepairOptions::default()).unwrap();
            assert!(log.after.ok(), "{ctx}: {log:#?}");
            let now = all(&mut mount(v.into_dev()));
            assert_eq!(now, before, "{ctx}: {log:#?}");
        }
    }
}
