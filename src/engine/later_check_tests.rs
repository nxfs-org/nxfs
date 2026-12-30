// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `check` on a volume of a later version (COMPATIBILITY 5): what belongs to an unknown
//! feature is no damage, and damage is still found beside it. And a read error is
//! never called damage (REPAIR 1).

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_store_tests::{create_enc_root, tamper};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool_history_tests::{mount_some, new_pool};
use super::review11_tests::{INCOMPAT, RO_COMPAT, of_later};
use super::store::tag_tree_id;
use crate::format::registry::RAIDZ_FEATURE;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

/// Where an extent item has its generation and the kind of its owner.
const GENERATION: usize = 8;
const OWNER_KIND: usize = 24;

/// Change the first item of `object` with type `ty` in `tree`.
fn change(v: &mut Vol, tree: u64, object: u64, ty: u8, f: impl FnOnce(&mut Vec<u8>)) {
    let (lo, hi) = (Key::new(object, ty, 0), Key::new(object, ty + 1, 0));
    let (k, mut b) = v.store.range(tree, lo, hi, 1).unwrap().remove(0);
    f(&mut b);
    v.store.insert(tree, k, &b).unwrap();
}

/// A file with three blocks, and the first of them.
fn with_file() -> (Vol, InodeRef, u64) {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9000]).unwrap();
    clean(&mut v);
    let at = first_block(&mut v, f.ino);
    (v, f, at)
}

fn first_block(v: &mut Vol, ino: u64) -> u64 {
    let sv = v.store.selected();
    let k = Key::new(ino, T_EXTENT_DATA, 0);
    let b = v.store.get(sv, &k).unwrap().unwrap();
    FileExtent::decode(&b).unwrap().disk_start
}

fn problems(v: &mut Vol) -> Vec<String> {
    v.check().problems
}

fn some(p: &[String], what: &str) -> bool {
    p.iter().any(|p| p.contains(what))
}

/// An attribute of an unknown kind and the target of a link in an unknown form are
/// neither a wrong count nor a link without a target.
#[test]
fn counts_do_not_fail_for_items_of_a_later_version() {
    let make = || {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.set_xattr(f, b"user.later", b"2", 0).unwrap();
        let l = v.symlink(root, b"l", b"target").unwrap();
        clean(&mut v);
        tamper(&mut v, |v| {
            // (One byte of value; before it, its length and its kind.)
            change(v, FIRST_SUBVOL, f.ino, T_XATTR, |b| {
                let at = b.len() - 1;
                b.truncate(at - 7 - 11);
                b.extend(b"\x0auser.later\x09\xff\xff\xff\xff\x03\x00abc");
            });
            change(v, FIRST_SUBVOL, l.ino, T_EXTENT_DATA, |b| b[1] = 2);
        });
        v
    };
    let p = problems(&mut make());
    assert!(some(&p, "xattr") && some(&p, "no target"), "{p:#?}");
    let p = problems(&mut of_later(make(), INCOMPAT, 200));
    assert!(p.is_empty(), "{p:#?}");
}

/// Only what is unknown explains a wrong count: a damaged item does not.
#[test]
fn a_damaged_item_explains_no_wrong_count() {
    let (mut v, f, _) = with_file();
    tamper(&mut v, |v| {
        change(v, FIRST_SUBVOL, f.ino, T_EXTENT_DATA, |b| b.truncate(3));
    });
    let p = problems(&mut of_later(v, INCOMPAT, 200));
    assert!(some(&p, "blocks field"), "{p:#?}");
}

/// The extents of a subvolume that is being deleted are no leak because their
/// mappings are of a later version.
#[test]
fn a_deleted_subvolume_of_a_later_version_leaks_nothing() {
    let mut v = vol(8192, 1024);
    let id = v.snapshot(b"s", false).unwrap();
    v.select_subvol(id).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9000]).unwrap();
    v.sync().unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    clean(&mut v);
    tamper(&mut v, |v| {
        change(v, id, f.ino, T_EXTENT_DATA, |b| b[1] = 2);
    });
    v.reclaim_on_request = true;
    v.delete_subvol_later(id).unwrap();
    let r = of_later(v, INCOMPAT, 200).check();
    assert!(r.ok(), "{:#?}", r.problems);
    assert!(r.unknown_items > 0);
    let going = |p: &String| p.contains("subvolume drop in progress");
    assert!(r.pending.iter().any(going), "{:#?}", r.pending);
}

/// A block with a wrong checksum that only an item of a later version can map is told
/// as a problem, not as one that nobody needs.
#[test]
fn damage_in_data_of_a_later_version_is_told() {
    let (mut v, f, at) = with_file();
    tamper(&mut v, |v| {
        change(v, FIRST_SUBVOL, f.ino, T_EXTENT_DATA, |b| b[1] = 2);
    });
    let v = of_later(v, INCOMPAT, 200);
    let mut dev = v.into_dev();
    dev.write_block(at + 1, &[9; BLOCK]).unwrap();
    let p = problems(&mut Volume::mount(dev, true, (6, 0)).unwrap());
    assert!(some(&p, "may belong to a later version"), "{p:#?}");
}

/// Make an extent of ten blocks that a file needs the first three of; its sixth block.
fn unused_block<D: BlockDevice>(v: &mut Volume<D>) -> u64 {
    let root = v.root().unwrap();
    let f = v.create(root, b"long", 0o644).unwrap();
    v.write_at(f, 0, &[1; 10 * BLOCK]).unwrap();
    let g = v.create(root, b"part", 0o644).unwrap();
    v.clone_range(f, 0, g, 0, 3 * BLOCK as u64).unwrap();
    v.unlink(root, b"long").unwrap();
    v.sync().unwrap();
    assert!(v.check().ok());
    let k = Key::new(g.ino, T_EXTENT_DATA, 0);
    let b = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let at = FileExtent::decode(&b).unwrap().disk_start;
    let (k, _) = v.store.extent_containing(at).unwrap();
    assert_eq!(k.offset, 10, "the extent is still whole");
    k.objectid + 5
}

/// An unused block whose user would be counted is harmless, whatever else is unknown.
#[test]
fn an_unused_block_is_harmless_beside_a_later_version() {
    let (mut v, f, _) = with_file();
    let unused = unused_block(&mut v);
    tamper(&mut v, |v| {
        change(v, FIRST_SUBVOL, f.ino, T_EXTENT_DATA, |b| b[1] = 2);
    });
    let mut dev = of_later(v, INCOMPAT, 200).into_dev();
    dev.write_block(unused, &[9; BLOCK]).unwrap();
    let r = Volume::mount(dev, true, (6, 0)).unwrap().check();
    assert!(r.ok() && r.unknown_items > 0, "{:#?}", r.problems);
    assert!(some(&r.notes, "(harmless)"), "{:#?}", r.notes);
}

/// A node that only an unknown item of a subvolume can use is no leak.
#[test]
fn a_node_of_an_unknown_item_is_no_leak() {
    let make = || {
        let (mut v, f, _) = with_file();
        tamper(&mut v, |v| {
            change(v, FIRST_SUBVOL, f.ino, T_EXTENT_DATA, |b| b[1] = 2);
        });
        tamper(&mut v, |v| {
            let top = v.store.root_of(FIRST_SUBVOL).unwrap().block;
            let (k, mut b) = v.store.extent_containing(top).unwrap();
            b[0] += 1;
            v.store.insert(EXTENT_TREE, k, &b).unwrap();
        });
        v
    };
    let p = problems(&mut make());
    assert!(some(&p, "refcount 2 but 1 parent"), "{p:#?}");
    let p = problems(&mut of_later(make(), INCOMPAT, 200));
    assert!(p.is_empty(), "{p:#?}");
}

/// Only an unknown item that can refer to extents explains one that nobody uses.
#[test]
fn an_unknown_item_that_uses_nothing_explains_no_leak() {
    let leak = |ty: Option<u8>| {
        let (mut v, f, at) = with_file();
        tamper(&mut v, |v| {
            change(v, EXTENT_TREE, at, T_EXTENT, |b| b[0] = 2);
            if let Some(ty) = ty {
                let k = Key::new(f.ino, ty, 0);
                v.store.insert(GROUP_TREE, k, &[1; 8]).unwrap();
            }
        });
        let r = of_later(v, INCOMPAT, 200).check();
        assert_eq!(r.unknown_items, ty.is_some() as u64, "{:#?}", r.notes);
        r.problems
    };
    let p = leak(None);
    assert!(some(&p, "refcount 2 but 1"), "{p:#?}");
    let p = leak(Some(100));
    assert!(some(&p, "refcount 2 but 1"), "{p:#?}");
}

/// An extent with an owner of an unknown kind takes up its space, and is not damaged.
#[test]
fn an_extent_of_an_unknown_kind_is_no_damage() {
    let make = || {
        let (mut v, f, at) = with_file();
        tamper(&mut v, |v| {
            change(v, FIRST_SUBVOL, f.ino, T_EXTENT_DATA, |b| b[1] = 2);
            change(v, EXTENT_TREE, at, T_EXTENT, |b| b[OWNER_KIND] = 9);
        });
        v
    };
    let p = problems(&mut make());
    assert!(some(&p, "bad item"), "{p:#?}");
    let p = problems(&mut of_later(make(), INCOMPAT, 200));
    assert!(p.is_empty(), "{p:#?}");
}

/// The generation of an extent of a locked subvolume is checked as that of any other.
#[test]
fn a_wrong_generation_is_found_without_the_key() {
    let mut v = vol(8192, 1024);
    let (enc, key) = create_enc_root(&mut v, b"enc", 1, 2);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9000]).unwrap();
    clean(&mut v);
    let at = first_block(&mut v, f.ino);
    v.select_subvol(FIRST_SUBVOL).unwrap();
    for wrong in [0, u64::MAX] {
        tamper(&mut v, |v| {
            change(v, EXTENT_TREE, at, T_EXTENT, |b| {
                b[GENERATION..GENERATION + 8].copy_from_slice(&wrong.to_le_bytes());
            });
        });
        let dev = v.store.dev.clone();
        let p = problems(&mut Volume::mount(dev, true, (6, 0)).unwrap());
        assert!(some(&p, "generation"), "{wrong}: {p:#?}");
    }
}

/// An item of an unknown type in the tree of the tags.
#[test]
fn an_unknown_item_among_the_tags_is_no_damage() {
    let make = |later: bool| {
        let mut v = vol(8192, 1024);
        let (enc, key) = create_enc_root(&mut v, b"enc", 1, 2);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 9000]).unwrap();
        clean(&mut v);
        tamper(&mut v, |v| {
            let k = Key::new(4000, 150, 1);
            v.store.insert(tag_tree_id(enc), k, b"later").unwrap();
        });
        if later {
            v = of_later(v, RO_COMPAT, 77);
            v.crypt_unlock(enc, &key).unwrap();
        }
        problems(&mut v)
    };
    let p = make(false);
    assert!(some(&p, "tag item"), "{p:#?}");
    let p = make(true);
    assert!(p.is_empty(), "{p:#?}");
}

/// The same in the device tree of a pool; and a chunk with parity needs its feature.
#[test]
fn the_device_tree_of_a_pool_is_judged_like_the_others() {
    let sizes = [8192; 3];
    let make = |set: usize, bit: usize| {
        let (_, disks, mut v) = new_pool(PROFILE_RAIDZ1, &sizes);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 9000]).unwrap();
        v.sync().unwrap();
        v.store.begin().unwrap();
        if set == RO_COMPAT {
            let k = Key::new(5000, 150, 1);
            v.store.insert(DEVICE_TREE, k, b"later").unwrap();
        }
        v.store.commit((3000, 0)).unwrap();
        v.unmount().unwrap();
        for d in &disks {
            for at in (0..RING_SLOTS).flat_map(|i| slot_blocks(8192, i)) {
                let mut img = d.img.borrow_mut();
                let Some(old) = img.dur.get(&at) else {
                    continue;
                };
                let mut b = **old;
                if b[..8] == SLOT_MAGIC {
                    b[set + bit / 8] ^= 1 << (bit % 8);
                    crate::format::slot::seal_slot(&mut b);
                    img.dur.insert(at, Rc::new(b));
                }
            }
        }
        let v = Volume::mount_pool(disks, true, (6, 0));
        v.unwrap_or_else(|e| panic!("{e}")).check().problems
    };
    let p = make(RO_COMPAT, 77);
    assert!(p.is_empty(), "{p:#?}");
    let p = make(INCOMPAT, usize::from(RAIDZ_FEATURE.bit));
    assert!(some(&p, "raidz is in use, but not set"), "{p:#?}");
}

/// The root of a locked subvolume, and a node of the tree of the tags, that cannot be
/// read are not called damaged.
#[test]
fn a_read_error_in_an_encrypted_subvolume_is_no_damage() {
    for tags in [false, true] {
        let (_, disks, mut v) = new_pool(PROFILE_SINGLE, &[8192]);
        let (enc, key) = create_enc_root(&mut v, b"enc", 1, 2);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 9000]).unwrap();
        v.sync().unwrap();
        let tree = if tags { tag_tree_id(enc) } else { enc };
        let block = v.store.root_of(tree).unwrap().block;
        let at = v.store.dev.holders(block);
        v.unmount().unwrap();
        let mut v = mount_some(&disks);
        if tags {
            v.crypt_unlock(enc, &key).unwrap();
        }
        disks[at[0].0].img.borrow_mut().bad.insert(at[0].1);
        let p = v.check().problems;
        assert!(some(&p, "unreadable"), "tags {tags}: {p:#?}");
        assert!(!some(&p, "damaged"), "tags {tags}: {p:#?}");
    }
}

/// A block that nobody needs and that cannot be read is told as that, not as one with a
/// wrong checksum.
#[test]
fn an_unused_block_that_cannot_be_read_is_told() {
    let (_, disks, mut v) = new_pool(PROFILE_SINGLE, &[8192]);
    let unused = unused_block(&mut v);
    let at = v.store.dev.holders(unused);
    disks[at[0].0].img.borrow_mut().bad.insert(at[0].1);
    let r = v.check();
    assert!(some(&r.problems, "unreadable"), "{:#?}", r.problems);
    assert!(!some(&r.notes, "checksum"), "{:#?}", r.notes);
}
