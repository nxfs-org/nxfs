// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Damage that `fsck` passed over (review of 25 December): each is put into a
//! sound volume, and the check has to name it.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::tests::{HKEY, UUID};
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

fn file(v: &mut Vol, name: &str, blocks: usize) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    v.write_at(f, 0, &vec![7; blocks * BLOCK]).unwrap();
    f
}

fn extents(v: &mut Vol, f: InodeRef) -> Vec<(Key, FileExtent)> {
    let (lo, hi) = (
        Key::new(f.ino, T_EXTENT_DATA, 0),
        Key::new(f.ino, T_EXTENT_DATA + 1, 0),
    );
    let items = v.store.range(FIRST_SUBVOL, lo, hi, usize::MAX).unwrap();
    let decode = |(k, e): (Key, Vec<u8>)| (k, FileExtent::decode(&e).unwrap());
    items.into_iter().map(decode).collect()
}

fn put(v: &mut Vol, k: Key, e: &FileExtent) {
    tamper(v, |v| {
        v.store.insert(FIRST_SUBVOL, k, &e.encode()).unwrap();
    });
}

fn assert_named(v: &mut Vol, what: &str) {
    let r = v.check();
    let named = |p: &String| p.contains(what);
    assert!(
        r.problems.iter().any(named),
        "{what:?} not in {:#?}",
        r.problems
    );
}

/// The reference of a mapping counts for one extent: the next one would be freed
/// under it.
#[test]
fn a_mapping_over_two_extents_is_named() {
    let mut v = vol(8192, 1024);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    let files: Vec<_> = (0..6)
        .map(|i| file(&mut v, &alloc::format!("f{i}"), 4))
        .collect();
    v.sync().unwrap();
    clean(&mut v);
    let mut maps: Vec<_> = files
        .iter()
        .map(|&f| extents(&mut v, f).remove(0))
        .collect();
    maps.sort_by_key(|m| m.1.disk_start);
    let pair = maps
        .windows(2)
        .find(|w| w[0].1.disk_start + 4 == w[1].1.disk_start)
        .expect("no neighbours");
    let (k, mut e) = pair[0].clone();
    e.disk_len = 8;
    e.num_bytes = 8 * BLOCK as u64;
    put(&mut v, k, &e);
    assert_named(&mut v, "reaches past data extent");
}

/// A block that one file has as preallocated and another one as data: that one
/// cannot be read.
#[test]
fn a_block_that_is_data_and_preallocated_is_named() {
    let mut v = vol(8192, 1024);
    let a = file(&mut v, "a", 4);
    let b = file(&mut v, "b", 1);
    v.fallocate(b, FALLOC_KEEP_SIZE, BLOCK as u64, 4 * BLOCK as u64)
        .unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let unwritten = extents(&mut v, b)
        .into_iter()
        .find(|x| x.1.kind == EXT_PREALLOC)
        .unwrap();
    let (k, mut e) = extents(&mut v, a).remove(0);
    e.disk_start = unwritten.1.disk_start;
    put(&mut v, k, &e);
    assert_named(&mut v, "preallocated in one mapping, file data in another");
}

/// Reclamation stops at such a mark.
#[test]
fn a_deletion_mark_on_a_directory_in_use_is_named() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    v.create(d, b"x", 0o644).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let disk = v.into_dev();
    for ino in [ROOT_INO, d.ino] {
        let mut v = Volume::mount(disk.clone(), false, (2000, 0)).unwrap();
        tamper(&mut v, |v| {
            let k = Key::new(ino, T_INODE, 0);
            let raw = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
            let mut i = InodeItem::decode(&raw).unwrap();
            i.nlink = 0;
            v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
            v.store.mark_set(FIRST_SUBVOL, ino).unwrap();
        });
        assert_named(&mut v, "but it is the root directory or has entries");
    }
}

/// Two pieces of one compressed extent, of which one has a wrong length: the first
/// must not vouch for the second.
#[test]
fn a_wrong_length_beside_a_good_piece_is_named() {
    let mut v =
        Volume::format_features(MemoryDisk::new(8192), UUID, HKEY, (1000, 0), 1024, WITH_LZ4)
            .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    // (Half of it can be compressed: several stored blocks.)
    let mut rng = super::tests::Rng(7);
    let mut data = vec![0u8; 32 * BLOCK];
    for (i, b) in data.iter_mut().enumerate() {
        if i % BLOCK < BLOCK / 2 {
            *b = rng.next() as u8;
        }
    }
    v.write_at(f, 0, &data).unwrap();
    // A hole in the middle leaves two pieces.
    let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    v.fallocate(f, punch, 8 * BLOCK as u64, BLOCK as u64)
        .unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let maps = extents(&mut v, f);
    let (k, mut e) = maps
        .iter()
        .rev()
        .find(|m| {
            m.1.compression != 0
                && m.1.disk_len > 1
                && maps
                    .iter()
                    .any(|n| n.0 < m.0 && n.1.disk_start == m.1.disk_start)
        })
        .cloned()
        .expect("no two pieces");
    e.disk_len = 1;
    put(&mut v, k, &e);
    assert_named(&mut v, "compressed extent");
}

/// Of an extent that is used in part only, the rest is read as well (REPAIR 2). Damage
/// there costs nobody anything, unless a tree of a later version may have it: then the
/// extent counts more users than there are here.
#[test]
fn damage_in_blocks_that_no_file_has_is_only_noted() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = file(&mut v, "f", 10);
    let g = v.create(root, b"g", 0o644).unwrap();
    v.clone_range(f, 0, g, 0, 3 * BLOCK as u64).unwrap();
    let (_, e) = extents(&mut v, f)[0].clone();
    v.unlink(root, b"f").unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let (k, _) = v.store.extent_containing(e.disk_start).unwrap();
    assert_eq!(k.offset, 10, "the extent is still whole");

    v.store
        .dev
        .write_block(k.objectid + 5, &[1; BLOCK])
        .unwrap();
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
    let said = |r: &super::fsck::Report| r.notes.iter().any(|n| n.contains("(harmless)"));
    assert!(said(&r), "{:#?}", r.notes);

    tamper(&mut v, |v| v.store.test_add_tree(20).unwrap());
    let r = v.check();
    assert!(r.ok() && said(&r), "{:#?}", r.problems);
    tamper(&mut v, |v| {
        let mut b = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
        b[0] += 1;
        v.store.insert(EXTENT_TREE, k, &b).unwrap();
    });
    let r = v.check();
    assert!(!said(&r));
    assert_eq!(r.problems.len(), 1);
    assert_named(
        &mut v,
        "checksum mismatch, in what may belong to a later version",
    );
}
