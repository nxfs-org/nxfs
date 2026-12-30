// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Extent items, and mappings that do not fit theirs (FORMAT 7.2).

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::{BackRef, EXT_DATA, EXT_LZ4, EXT_META, ExtentItem};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const B: u64 = BLOCK as u64;
type Vol = Volume<MemoryDisk>;

/// Change the volume behind its back.
fn raw(v: &mut Vol, change: impl FnOnce(&mut Vol)) {
    v.store.begin().unwrap();
    change(v);
    v.store.commit((2000, 0)).unwrap();
}

/// The extent items of data, as stored.
fn data_items(v: &mut Vol) -> Vec<(Key, Vec<u8>)> {
    let mut all = v
        .store
        .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
        .unwrap();
    all.retain(|(k, b)| {
        k.ty == T_EXTENT && ExtentItem::decode(k, b).is_ok_and(|i| i.flags & EXT_DATA != 0)
    });
    all
}

fn file(v: &mut Vol, name: &[u8], blocks: usize) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name, 0o644).unwrap();
    v.write_at(f, 0, &vec![0x5a; blocks * BLOCK]).unwrap();
    f
}

fn mapping(v: &mut Vol, f: InodeRef) -> FileExtent {
    let k = Key::new(f.ino, T_EXTENT_DATA, 0);
    FileExtent::decode(&v.store.get(SV, &k).unwrap().unwrap()).unwrap()
}

/// The item of the extent in which the file begins.
fn item_of(v: &mut Vol, f: InodeRef) -> (Key, Vec<u8>) {
    let e = mapping(v, f);
    v.store.extent_containing(e.disk_start).unwrap()
}

fn read(v: &mut Vol, f: InodeRef, len: usize) -> Vec<u8> {
    let mut b = vec![0; len];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), len);
    b
}

/// What stays of a cut extent keeps its item as it was, also the bytes that this
/// version does not know.
#[test]
fn a_cut_and_a_count_leave_the_rest_of_an_item_alone() {
    let mut v = vol(4096, 1024);
    let f = file(&mut v, b"f", 9);
    let (k, mut item) = item_of(&mut v, f);
    assert_eq!(k.offset, 9);
    item[27] = 0xa7; // reserved
    item[19] |= 0x80; // an unknown flag
    raw(&mut v, |v| {
        v.store.insert(EXTENT_TREE, k, &item).unwrap();
    });
    v.write_at(f, 4 * B, &[1; BLOCK]).unwrap();
    let of = |v: &mut Vol, start, len| {
        let k = Key::new(start, T_EXTENT, len);
        v.store.get(EXTENT_TREE, &k).unwrap().unwrap()
    };
    assert_eq!(of(&mut v, k.objectid, 4), item);
    assert_eq!(of(&mut v, k.objectid + 5, 4), item);
    // The snapshot's first change copies the leaf: every count goes up.
    v.snapshot(b"s", false).unwrap();
    v.setattr(f, Some(0o600), None, None, None, None).unwrap();
    let shared = of(&mut v, k.objectid, 4);
    assert_eq!(shared[0], 2);
    assert_eq!(shared[1..], item[1..]);
    clean(&mut v);
}

#[test]
fn no_extent_is_longer_than_4096_blocks() {
    let mut v = vol(32_768, 16_384);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, 10_000 * B).unwrap();
    let items = data_items(&mut v);
    assert_eq!(items.iter().map(|i| i.0.offset).sum::<u64>(), 10_000);
    assert!(items.iter().all(|i| i.0.offset <= 4096), "{items:?}");
    assert_eq!(items.len(), 3);
    clean(&mut v);
}

/// Compressed data has its flag; a wrong one is found and corrected.
#[test]
fn the_flag_for_lz4_follows_the_data() {
    let mut v = super::crypt_store_tests::vol_features(4096, 1024, WITH_LZ4);
    let root = v.root().unwrap();
    let c = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(c, true).unwrap();
    v.write_at(c, 0, &[7; 16 * BLOCK]).unwrap();
    let p = file(&mut v, b"p", 3);
    for (f, lz4) in [(c, EXT_LZ4), (p, 0)] {
        let (k, b) = item_of(&mut v, f);
        let mut item = ExtentItem::decode(&k, &b).unwrap();
        assert_eq!(item.flags, EXT_DATA | lz4);
        clean(&mut v);
        item.flags ^= EXT_LZ4;
        raw(&mut v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        });
        let r = v.check();
        assert!(r.problems.iter().any(|p| p.contains("LZ4")), "{r:?}");
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert_eq!(item_of(&mut v, f).1, b);
    }
}

/// A mapping that does not fit its extent item frees nothing, changes no count,
/// and is not written through. The tree is right: repair corrects the item.
#[test]
fn a_mapping_that_does_not_fit_changes_nothing() {
    type Change = fn(&mut ExtentItem);
    let cases: [(&str, Change); 4] = [
        ("later generation", |i| i.generation += 1),
        ("a node", |i| {
            i.flags = EXT_META;
            i.backref = BackRef::Meta {
                owner: FIRST_SUBVOL,
                level: 0,
            };
        }),
        ("encrypted, of nobody", |i| {
            i.backref = BackRef::Encrypted { subvol: 700 };
        }),
        ("encrypted, of this one", |i| {
            i.backref = BackRef::Encrypted {
                subvol: FIRST_SUBVOL,
            };
        }),
    ];
    for (what, change) in cases {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        // One block, so that the item could be that of a node.
        let f = file(&mut v, b"f", 1);
        let p = v.create(root, b"p", 0o644).unwrap();
        v.fallocate(p, 0, 0, B).unwrap();
        let other = file(&mut v, b"other", 2);
        // (So that the generations of the volume go on.)
        v.sync().unwrap();
        for at in [f, p] {
            let (k, b) = item_of(&mut v, at);
            let mut item = ExtentItem::decode(&k, &b).unwrap();
            change(&mut item);
            raw(&mut v, |v| {
                v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
            });
        }
        let was = [item_of(&mut v, f), item_of(&mut v, p)];
        assert!(!v.check().ok(), "{what}");
        let bad = Err(NxfsError::Corrupted);
        // Overwritten, preallocated blocks filled in place, cut, cloned.
        assert_eq!(v.write_at(f, 0, &[1; BLOCK]).map(|_| ()), bad, "{what}");
        assert_eq!(v.write_at(p, 0, &[1; BLOCK]).map(|_| ()), bad, "{what}");
        assert_eq!(v.truncate(f, 0), bad, "{what}");
        let to = v.create(root, b"to", 0o644).unwrap();
        assert_eq!(v.clone_range(f, 0, to, 0, B).map(|_| ()), bad, "{what}");
        assert!(!v.store.needs_remount(), "{what}");
        assert_eq!([item_of(&mut v, f), item_of(&mut v, p)], was, "{what}");
        assert_eq!(read(&mut v, f, BLOCK), [0x5a; BLOCK], "{what}");
        // The rest of the volume goes on.
        v.write_at(other, 0, &[3; BLOCK]).unwrap();

        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{what}: {log:#?}");
        assert_eq!(read(&mut v, f, BLOCK), [0x5a; BLOCK], "{what}");
        assert_eq!(read(&mut v, p, BLOCK), [0; BLOCK], "{what}");
        v.write_at(p, 0, &[1; BLOCK]).unwrap();
        v.write_at(f, 0, &[2; BLOCK]).unwrap();
        v.unlink(root, b"f").unwrap();
        clean(&mut v);
    }
}

/// A mapping that reaches past its extent item frees nothing either.
#[test]
fn a_mapping_that_is_too_long_frees_nothing() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    // In one commit, so that no node comes between them.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    file(&mut v, b"before", 2); // copies the nodes on the paths
    let f = file(&mut v, b"f", 2);
    let next = file(&mut v, b"next", 2);
    v.set_durability(Durability::PerCall).unwrap();
    let (a, b) = (mapping(&mut v, f), mapping(&mut v, next));
    assert_eq!(a.disk_start + 2, b.disk_start, "side by side");
    raw(&mut v, |v| {
        let long = FileExtent::written(a.disk_start, 4, v.store.txn_gen());
        let k = Key::new(f.ino, T_EXTENT_DATA, 0);
        v.store.insert(SV, k, &long.encode()).unwrap();
    });
    assert!(!v.check().ok());
    let was = data_items(&mut v);
    assert_eq!(v.truncate(f, 0), Err(NxfsError::Corrupted));
    // Whether the name goes or not: no block may.
    let _ = v.unlink(root, b"f");
    let _ = v.reclaim(100);
    assert_eq!(data_items(&mut v), was);
    assert_eq!(read(&mut v, next, 2 * BLOCK), [0x5a; 2 * BLOCK]);
}

/// An item that cannot be decoded is made again if a file has the blocks, and
/// goes if nobody has them.
#[test]
fn repair_makes_an_item_that_cannot_be_decoded_again() {
    let mut v = vol(4096, 1024);
    let f = file(&mut v, b"f", 3);
    let g = file(&mut v, b"g", 2);
    v.snapshot(b"s", true).unwrap();
    let (k, good) = item_of(&mut v, f);
    let (kg, _) = item_of(&mut v, g);
    raw(&mut v, |v| {
        let mut b = good.clone();
        b[24] = 0; // kind of the owner
        v.store.insert(EXTENT_TREE, k, &b).unwrap();
        v.store.insert(EXTENT_TREE, kg, &[1; 9]).unwrap();
    });
    assert!(!v.check().ok());
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_eq!(item_of(&mut v, f), (k, good));
    assert_eq!(read(&mut v, g, 2 * BLOCK), [0x5a; 2 * BLOCK]);

    // The same for blocks that nobody has.
    let mut v = vol(4096, 1024);
    let f = file(&mut v, b"f", 3);
    let (k, _) = item_of(&mut v, f);
    let used = v.statfs().1;
    raw(&mut v, |v| {
        v.store.insert(EXTENT_TREE, k, &[1; 9]).unwrap();
        let map = Key::new(f.ino, T_EXTENT_DATA, 0);
        assert!(v.store.delete(SV, &map).unwrap());
    });
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.actions.iter().any(|a| a.contains("freed leaked")),
        "{log:#?}"
    );
    assert!(data_items(&mut v).is_empty());
    assert!(v.statfs().1 < used);
}
