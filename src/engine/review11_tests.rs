// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Opening a pool, `check`, and the boot reader, against the texts.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::crypt_store_tests::{create_enc_root, tamper};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool::PoolError;
use super::pool_change_tests::rebuild;
use super::pool_history_tests::{MORE, NOW, Vol, all_there, fill, mount_some, new_pool, uuid_of};
use super::relink::change_slots;
use super::review4_tests::Disk;
use crate::error::NxfsError;
use crate::format::label::LABEL_BLOCKS;
use crate::format::records::feature_uses;
use crate::format::registry::RECORD_FEATURES;
use crate::storage::{BlockDevice, MemoryDisk};

const T: (u64, u32) = (5, 0);
/// Where a slot has its sets of features.
pub(super) const INCOMPAT: usize = 48;
pub(super) const RO_COMPAT: usize = 80;

fn open(disks: &[Disk]) -> core::result::Result<Vol, PoolError> {
    Vol::mount_pool_with(disks.to_vec(), NOW, &MountOptions::default(), &MORE)
}

/// The volume on `v` as one with a feature that this version does not know.
pub(super) fn of_later(v: Volume<MemoryDisk>, set: usize, bit: usize) -> Volume<MemoryDisk> {
    let mut dev = v.into_dev();
    let total = dev.total_blocks();
    change_slots(&mut dev, total, &|b| b[set + bit / 8] |= 1 << (bit % 8));
    Volume::mount(dev, true, T).unwrap()
}

fn problems(v: &mut Volume<MemoryDisk>) -> Vec<String> {
    v.check().problems
}

/// P1. FORMAT 3.4: two devices with one `device_uuid` are never both taken, and the user
/// is told, whatever their order is and whatever is wrong with one of them.
#[test]
fn twins_are_found_in_each_order() {
    let (_, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    fill(&mut v, 0, 5);
    v.unmount().unwrap();
    let copy = disks[0].fork(true);
    disks[0].img.borrow_mut().bad.extend(slot_blocks(8192, 5));
    let one = [copy.clone(), disks[0].clone(), disks[1].clone()];
    let two = [disks[0].clone(), copy, disks[1].clone()];
    for some in [one, two] {
        let r = open(&some).map(|_| ());
        assert!(matches!(r, Err(PoolError::Twice(_))), "{r:?}");
    }
}

/// P2. POOLS 5, step 1: a device that is absent although it is here is named with the
/// reason, also if the pool cannot be opened because of that.
#[test]
fn a_refusal_says_why_a_device_is_not_used() {
    let (_, disks, mut v) = new_pool(PROFILE_SINGLE, &[8192; 2]);
    fill(&mut v, 0, 5);
    v.unmount().unwrap();
    disks[1].img.borrow_mut().bad.extend(slot_blocks(8192, 5));
    let said = format!("{}", open(&disks).map(|_| ()).unwrap_err());
    assert!(said.contains("cannot read a place"), "{said}");
    disks[0].img.borrow_mut().bad.extend(slot_blocks(8192, 5));
    let said = format!("{}", open(&disks).map(|_| ()).unwrap_err());
    assert!(!said.contains("no pool"), "{said}");
}

/// P3. POOLS 8: at opening, the device tree is read from members that are behind too,
/// if no current one has a good copy.
#[test]
fn the_device_tree_of_a_member_that_is_behind_counts() {
    let (power, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    fill(&mut v, 0, 5);
    let new = Disk::new(8192, &power);
    v.replace_member(1, new.clone(), uuid_of(10)).unwrap();
    rebuild(&mut v, "a new one");
    v.unmount().unwrap();
    let mut v = mount_some(&disks[..1]);
    // (All of the ring is newer than the replacement.)
    for i in 0..20 {
        fill(&mut v, 5 + i, 6 + i);
        v.sync().unwrap();
    }
    let mut tree = Vec::new();
    v.store
        .walk(DEVICE_TREE, &mut |b, _| {
            tree.push(b);
            Ok(())
        })
        .unwrap();
    let at: Vec<(usize, u64)> = tree.iter().flat_map(|&b| v.store.dev.holders(b)).collect();
    v.unmount().unwrap();
    let without_old = [disks[0].clone(), new.clone()];
    {
        let mut i = disks[0].img.borrow_mut();
        for (_, b) in at.iter().filter(|a| a.0 == 0) {
            i.dur.insert(*b, Rc::new([0xE7; BLOCK]));
        }
    }
    let mut v = open(&without_old.each_ref().map(|d| d.fork(true))).unwrap();
    all_there(&mut v, 25, "without the old one");
    drop(v);
    let all = [disks[0].clone(), new, disks[1].clone()];
    let mut v = open(&all).unwrap_or_else(|e| panic!("{e}"));
    all_there(&mut v, 25, "with the old one");
}

/// F1. COMPATIBILITY 5: "192 – 254 in the extent tree, or GROUP there" is damage.
#[test]
fn a_group_in_the_extent_tree_is_damage() {
    let mut v = vol(8192, 1024);
    clean(&mut v);
    tamper(&mut v, |v| {
        let all = v.store.range(GROUP_TREE, Key::MIN, Key::MAX, 1).unwrap();
        let (k, b) = &all[0];
        v.store.insert(EXTENT_TREE, *k, b).unwrap();
    });
    let p = problems(&mut v);
    assert!(p.iter().any(|p| p.contains("extent tree")), "{p:#?}");
}

/// F2. FORMAT 7.1, 7.5: an encrypted subvolume that is being deleted loses its items one
/// after the other, and may lack any of them.
#[test]
fn an_encrypted_subvolume_that_goes_may_lack_its_keys() {
    let mut v = vol(8192, 1024);
    v.reclaim_on_request = true;
    let (enc, _) = create_enc_root(&mut v, b"enc", 1, 2);
    v.delete_subvol(enc).unwrap();
    clean(&mut v);
    for gone in 0..3u64 {
        tamper(&mut v, |v| {
            let from = Key::new(enc, T_CRYPT_ROOT, 0);
            let (k, _) = v.store.seek_ge(ROOT_TREE, &from).unwrap().unwrap();
            assert_eq!((k.objectid, k.ty), (enc, T_CRYPT_ROOT));
            assert!(v.store.delete(ROOT_TREE, &k).unwrap());
        });
        let p = problems(&mut v);
        assert!(p.is_empty(), "{gone}: {p:#?}");
    }
}

/// F3. FORMAT 3.2, 11: record 1 names the features in use, all four of them.
#[test]
fn record_1_has_pool_and_raidz() {
    let (_, disks, mut v) = new_pool(PROFILE_RAIDZ1, &[8192; 3]);
    let said = |v: &Vol| {
        let r = v.store.record(RECORD_FEATURES).unwrap_or_default();
        let uses = feature_uses(&r).unwrap();
        uses.iter()
            .map(|u| (String::from(u.name().unwrap_or("")), u.count()))
            .collect::<Vec<_>>()
    };
    let chunks = |v: &mut Vol| {
        let all = v.store.range(DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX);
        let all = all.unwrap();
        let of =
            |k: &Key, b: &[u8]| ChunkItem::decode(k, b, 2048).is_ok_and(|c| c.raidz().is_some());
        all.iter()
            .filter(|(k, b)| k.ty == T_CHUNK && of(k, b))
            .count() as u64
    };
    for round in 0..2 {
        let n = chunks(&mut v);
        let s = said(&v);
        assert!(s.contains(&("pool".into(), u64::MAX)), "{round}: {s:?}");
        assert!(s.contains(&("raidz".into(), n)), "{round}: {n} {s:?}");
        // More chunks.
        let root = v.root().unwrap();
        let f = v
            .create(root, format!("big{round}").as_bytes(), 0o644)
            .unwrap();
        for i in 0..40u64 {
            v.write_at(f, i << 18, &vec![i as u8; 1 << 18]).unwrap();
        }
        v.sync().unwrap();
        assert!(v.check().ok());
    }
    assert!(chunks(&mut v) > 0);
    v.unmount().unwrap();
    drop(mount_some(&disks));
}

/// F4. COMPATIBILITY 5: an item of a type 128 – 191 on a volume with an unknown
/// `ro_compat` feature is passed over; "check" says that it belongs to that feature.
#[test]
fn items_of_an_unknown_ro_compat_feature_are_no_damage() {
    let mut bad = Vec::new();
    for tree in [ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE, FIRST_SUBVOL] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 9000]).unwrap();
        v.sync().unwrap();
        tamper(&mut v, |v| {
            let id = if tree < FIRST_SUBVOL { 5000 } else { ROOT_INO };
            v.store
                .insert(tree, Key::new(id, 150, 1), b"later")
                .unwrap();
        });
        let mut v = of_later(v, RO_COMPAT, 77);
        let r = v.check();
        if !r.ok() {
            bad.push((tree, r.problems));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// F4b, B1. The same for a local `incompat` feature: a new kind of compression in one file.
/// The boot reader says "not supported" as the engine does, not "damaged".
#[test]
fn a_new_compression_is_not_damage() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9000]).unwrap();
    v.sync().unwrap();
    tamper(&mut v, |v| {
        let k = Key::new(f.ino, T_EXTENT_DATA, 0);
        let mut b = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
        b[1] = 2;
        v.store.insert(FIRST_SUBVOL, k, &b).unwrap();
    });
    let mut v = of_later(v, INCOMPAT, 200);
    let mut a = [0; 100];
    let engine = v.read_at(f, 0, &mut a).map(|_| ());
    let dev = v.store.dev.clone();
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    let file = b.lookup(b"/f", &mut sc).unwrap();
    let boot = b.read(&file, 0, &mut a, &mut sc).map(|_| ());
    assert_eq!(engine, Err(NxfsError::NotSupported));
    assert_eq!(boot, engine);
}

/// The same for `check`.
#[test]
fn check_calls_a_new_compression_no_damage() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9000]).unwrap();
    v.sync().unwrap();
    tamper(&mut v, |v| {
        let k = Key::new(f.ino, T_EXTENT_DATA, 0);
        let mut b = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
        b[1] = 2;
        v.store.insert(FIRST_SUBVOL, k, &b).unwrap();
    });
    let mut v = of_later(v, INCOMPAT, 200);
    let p = problems(&mut v);
    assert!(p.is_empty(), "{p:#?}");
}

/// F7. FORMAT 7.1: "No two have the same name".
#[test]
fn two_subvolumes_with_one_name_are_found() {
    let mut v = vol(8192, 1024);
    v.snapshot(b"one", true).unwrap();
    let two = v.snapshot(b"two", true).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    tamper(&mut v, |v| {
        let k = Key::new(two, T_SUBVOL, 0);
        let mut b = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
        let n = b.len();
        assert_eq!(&b[n - 3..], b"two");
        b[n - 3..].copy_from_slice(b"one");
        v.store.insert(ROOT_TREE, k, &b).unwrap();
    });
    let p = problems(&mut v);
    assert!(p.iter().any(|p| p.contains("name")), "{p:#?}");
}

/// F6. REPAIR 1: "A read error is not damage."
#[test]
fn a_node_that_cannot_be_read_is_not_called_damaged() {
    let (_, disks, mut v) = new_pool(PROFILE_SINGLE, &[8192]);
    fill(&mut v, 0, 30);
    v.sync().unwrap();
    let root = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    let at = v.store.dev.holders(root);
    v.unmount().unwrap();
    let mut v = open(&disks).unwrap();
    disks[at[0].0].img.borrow_mut().bad.insert(at[0].1);
    let r = v.check();
    assert!(!r.ok());
    assert!(!r.problems.iter().any(|p| p.contains("damaged")));
}

/// B4. A default subvolume that cannot be opened is said, and no older commit is
/// taken for it in silence.
#[test]
fn boot_does_not_go_back_for_an_encrypted_default() {
    let mut v = vol(8192, 1024);
    let (enc, _) = create_enc_root(&mut v, b"enc", 1, 2);
    v.sync().unwrap();
    tamper(&mut v, |v| {
        let k = Key::new(0, T_DEFAULT_SUBVOL, 0);
        v.store.insert(ROOT_TREE, k, &enc.to_le_bytes()).unwrap();
    });
    let dev = v.store.dev.clone();
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!(b.subvolume(), Err(NxfsError::Locked));
    assert!(b.is_newest());
    assert_eq!(b.lookup(b"/", &mut sc).err(), Some(NxfsError::Locked));
}

/// R13. FORMAT 2: a label that only the end of a device has is the rest of an older volume
/// if ring A has a slot of another one.
#[test]
fn the_label_of_an_older_pool_is_none() {
    let (_, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    fill(&mut v, 0, 5);
    v.unmount().unwrap();
    let online = |disks: &[Disk]| {
        let v = mount_some(disks);
        v.members().iter().filter(|m| m.is_online()).count()
    };
    let mut other = vol(4096, 1024).into_dev();
    let total = other.total_blocks();
    change_slots(&mut other, total, &|b| b[16] ^= 1);
    // (In its slots, the uuid of the volume is at 16.)
    for b in LABEL_BLOCKS {
        disks[1].img.borrow_mut().dur.remove(&b);
    }
    assert_eq!(online(&[disks[0].fork(true), disks[1].fork(true)]), 2);
    for i in 0..RING_SLOTS {
        let mut b = [0; BLOCK];
        other.read_block(RING_A + i, &mut b).unwrap();
        disks[1].img.borrow_mut().dur.insert(RING_A + i, Rc::new(b));
    }
    assert_eq!(online(&disks), 1);
}

/// R14. POOLS 3: a move begins in its chunk, and there are at most 16 of them.
#[test]
fn check_finds_moves_that_cannot_be() {
    let problems = |moves: u64, back: u64| {
        let (power, _disks, mut v) = new_pool(PROFILE_SINGLE, &[65_536; 2]);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let size = 20 * 2048 * BLOCK as u64;
        v.fallocate(f, FALLOC_KEEP_SIZE, 0, size).unwrap();
        v.add_member(Disk::new(65_536, &power), uuid_of(10))
            .unwrap();
        v.sync().unwrap();
        let chunks: Vec<ChunkItem> = v.store.dev.chunks.values().cloned().collect();
        let data = chunks.iter().filter(|c| c.flags != CHUNK_SYSTEM);
        v.store.begin().unwrap();
        for (i, c) in (0..moves).zip(data) {
            let mv = MigrateItem {
                chunk: c.logical,
                from: c.stripes[0].0,
                to: 2,
                to_phys: FIRST_DATA_BLOCK + i * c.stripe_len(),
                cursor: c.logical - back,
            };
            let at = mv.key();
            v.store.insert(DEVICE_TREE, at, &mv.encode()).unwrap();
        }
        v.store.commit(T).unwrap();
        let said = v.check().problems;
        let has = |what: &str| said.iter().any(|p| p.contains(what));
        let taken = has("not what the pool was mounted with");
        assert!(taken || back > 0, "{said:?}");
        (has("bad item"), has("do not fit"))
    };
    assert_eq!(problems(16, 0), (false, false));
    assert_eq!(problems(17, 0), (false, true));
    assert!(problems(1, 1).0);
}
