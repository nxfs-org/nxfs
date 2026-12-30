// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a repair must not do, as a review found it: give up what can be read or put right.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::crypt_store_tests::create_enc_root_flags;
use super::format::*;
use super::fs::*;
use super::store::{BackRef, ExtentItem};
use super::tests::{HKEY, UUID};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

fn vol() -> Vol {
    let mut v = Volume::format_with(MemoryDisk::new(4000), UUID, HKEY, (1000, 0), 1024).unwrap();
    v.set_now((2000, 0)).unwrap();
    v
}

/// Change one item, with a commit, so that every checksum is right.
fn edit(v: &mut Vol, tree: u64, k: Key, f: impl FnOnce(&[u8]) -> Vec<u8>) {
    let was = v.store.get(tree, &k).unwrap().unwrap();
    v.store.begin().unwrap();
    v.store.insert(tree, k, &f(&was)).unwrap();
    v.store.commit((2100, 0)).unwrap();
}

fn flip(byte: usize, bit: u8) -> impl FnOnce(&[u8]) -> Vec<u8> {
    move |was| {
        let mut x = was.to_vec();
        x[byte] ^= 1 << bit;
        x
    }
}

fn find(v: &mut Vol, tree: u64, f: impl Fn(&Key, &[u8]) -> bool) -> Key {
    let all = v.store.range(tree, Key::MIN, Key::MAX, usize::MAX).unwrap();
    all.iter().find(|(k, x)| f(k, x)).unwrap().0
}

fn salvage() -> RepairOptions {
    RepairOptions {
        salvage: true,
        ..Default::default()
    }
}

/// One wrong bit in the root pointer of a subvolume. All its nodes are good.
#[test]
fn a_wrong_bit_in_a_root_pointer_does_not_empty_the_subvolume() {
    let mut emptied = Vec::new();
    for files in [5, 400] {
        for byte in [0, 1, 8, 16, 20] {
            let mut v = vol();
            let root = v.root().unwrap();
            for i in 0..files {
                let f = v
                    .create(root, format!("file-{i}").as_bytes(), 0o600)
                    .unwrap();
                v.write_at(f, 0, &[i as u8 | 1; 5000]).unwrap();
            }
            v.sync().unwrap();
            edit(
                &mut v,
                ROOT_TREE,
                Key::new(FIRST_SUBVOL, T_SUBVOL, 0),
                flip(byte, 0),
            );
            let mut v = Volume::mount(v.into_dev(), false, (2600, 0)).unwrap();
            let _ = v.repair(salvage());
            let left = v.root().and_then(|r| v.readdir(r, 0, usize::MAX));
            if left.is_ok_and(|l| l.is_empty()) {
                emptied.push((files, byte));
            }
        }
    }
    assert!(emptied.is_empty(), "(files, wrong byte): {emptied:?}");
}

/// One of the three places of a name is wrong, the other two agree.
#[test]
fn a_name_that_two_of_three_places_have_stays() {
    let mut gone = Vec::new();
    for name in [&b"mid"[..], b"sub"] {
        for (place, wrong) in [
            ("hash", "inode"),
            ("hash", "number"),
            ("index", "inode"),
            ("index", "name"),
        ] {
            let mut v = vol();
            let root = v.root().unwrap();
            let d = v.mkdir(root, b"d", 0o755).unwrap();
            for n in [&b"aaa"[..], b"mid", b"zzz"] {
                v.create(d, n, 0o644).unwrap();
            }
            let sub = v.mkdir(d, b"sub", 0o755).unwrap();
            v.create(sub, b"in sub", 0o644).unwrap();
            v.sync().unwrap();
            let neighbour = v.lookup(d, b"aaa").unwrap().ino;
            let ino = v.lookup(d, name).unwrap().ino;
            let hash = find(&mut v, FIRST_SUBVOL, |k, x| {
                let has = |x| decode_hash(x).unwrap().1.iter().any(|e| e.name == name);
                k.objectid == d.ino && k.ty == T_DIR_HASH && has(x)
            });
            let index = find(&mut v, FIRST_SUBVOL, |k, x| {
                k.objectid == d.ino && k.ty == T_DIR_INDEX && decode_index(x).unwrap().2 == name
            });
            if place == "hash" {
                edit(&mut v, FIRST_SUBVOL, hash, |x| {
                    let (more, mut list) = decode_hash(x).unwrap();
                    for e in list.iter_mut().filter(|e| e.name == name) {
                        match wrong {
                            "inode" => e.ino = neighbour,
                            _ => e.index += 64,
                        }
                    }
                    encode_hash(more, &list)
                });
            } else {
                edit(&mut v, FIRST_SUBVOL, index, |x| {
                    let (_, ty, _) = decode_index(x).unwrap();
                    match wrong {
                        "inode" => encode_index(neighbour, ty, name),
                        _ => encode_index(ino, ty, b"aaa"),
                    }
                });
            }
            let log = v.repair(salvage()).unwrap();
            if v.lookup(d, name).map(|r| r.ino) != Ok(ino) {
                let name = String::from_utf8_lossy(name);
                gone.push(format!(
                    "{name}: {wrong} in {place}, {} reported as lost",
                    log.lost.len()
                ));
            }
        }
    }
    assert!(gone.is_empty(), "{gone:#?}");
}

/// A wrong owner in one extent item of a locked subvolume. Nobody may be told to give
/// up "another" subvolume, for this is its data.
#[test]
fn no_advice_that_destroys_an_encrypted_file() {
    let mut v = vol();
    let (id, key) = create_enc_root_flags(&mut v, b"vault", 40, 60, 0);
    v.crypt_unlock(id, &key).unwrap();
    v.select_subvol(id).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o600).unwrap();
    v.write_at(f, 0, &[5; 30_000]).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let mine = BackRef::Encrypted { subvol: id };
    let all = v
        .store
        .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
        .unwrap();
    let is_mine = |k: &Key, x: &[u8]| ExtentItem::decode(k, x).is_ok_and(|i| i.backref == mine);
    let k = all.iter().rev().find(|(k, x)| is_mine(k, x)).unwrap().0;
    edit(&mut v, EXTENT_TREE, k, |x| {
        let mut item = ExtentItem::decode(&k, x).unwrap();
        item.backref = BackRef::Encrypted { subvol: id ^ 64 };
        item.encode()
    });
    v.crypt_lock(id).unwrap();
    let log = v.repair(RepairOptions::default()).unwrap();
    let advice = format!("--drop-tree={}", id ^ 64);
    assert!(
        !log.refused.iter().any(|l| l.contains(&advice)),
        "{:#?}",
        log.refused
    );
}

/// A plain repair that changes nothing in a read-only snapshot leaves its identity alone.
#[test]
fn a_repair_that_changes_nothing_keeps_the_identity_of_a_snapshot() {
    let mut v = vol();
    let root = v.root().unwrap();
    for i in 0..5 {
        v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
    }
    let s = v.snapshot(b"s", true).unwrap();
    let k = find(&mut v, s, |k, _| k.ty == T_DIR_HASH);
    edit(&mut v, s, k, flip(18, 3));
    let was = v.subvol_item(s).unwrap().uuid;
    v.repair(RepairOptions::default()).unwrap();
    assert_eq!(v.subvol_item(s).unwrap().uuid, was);
}

/// A folder whose only entry has a name that no search finds can be removed after a salvage.
#[test]
fn a_folder_with_a_stray_entry_can_be_removed() {
    let mut v = vol();
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    v.create(d, b"file-1", 0o644).unwrap();
    let k = find(&mut v, FIRST_SUBVOL, |k, _| {
        k.ty == T_DIR_HASH && k.objectid == d.ino
    });
    edit(&mut v, FIRST_SUBVOL, k, |x| {
        let (more, mut list) = decode_hash(x).unwrap();
        list[0].name = b"fyle-1".to_vec();
        encode_hash(more, &list)
    });
    for _ in 0..3 {
        v.repair(salvage()).unwrap();
    }
    let _ = v.unlink(d, b"file-1");
    assert_eq!(v.rmdir(root, b"d"), Ok(()));
}

/// One wrong bit in the generation of a mapping. The data can be read, so it stays.
#[test]
fn a_salvage_keeps_data_that_can_be_read() {
    let mut v = vol();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![3; 400 * BLOCK]).unwrap();
    v.sync().unwrap();
    let k = find(&mut v, FIRST_SUBVOL, |k, _| k.ty == T_EXTENT_DATA);
    edit(&mut v, FIRST_SUBVOL, k, flip(44, 5));
    let mut b = vec![0; 400 * BLOCK];
    assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
    v.repair(salvage()).unwrap();
    assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
}
