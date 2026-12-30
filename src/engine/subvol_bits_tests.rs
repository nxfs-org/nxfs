// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Each single wrong bit in what a subvolume item says about its state and its
//! encryption (REPAIR 6, tests 15 and 18). The CRCs around it are right.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt::SlotKey;
use super::crypt_store_tests::{create_enc_root_flags, tamper, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use crate::error::NxfsError;
use crate::format::items::subvol::SubvolRef;
use crate::format::registry::{STATE_DELETED, STATE_LIVING};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

/// Where the fields stand: the kind of the root pointer, flags, `state`, `crypt_root`.
const FIELDS: [(&str, usize, usize); 4] = [
    ("kind", 21, 1),
    ("flags", 84, 4),
    ("state", 108, 4),
    ("crypt_root", 160, 8),
];

struct Sample {
    disk: MemoryDisk,
    key: SlotKey,
    /// Living ones, and the byte that each file in it has.
    living: Vec<(u64, BTreeMap<String, u8>)>,
    encrypted: u64,
    /// Being deleted: not begun, half done, the encrypted one.
    deleted: Vec<u64>,
}

fn write(v: &mut Vol, id: u64, files: &mut BTreeMap<String, u8>, i: u8, byte: u8) {
    v.select_subvol(id).unwrap();
    let root = v.root().unwrap();
    let name = format!("file{i}");
    let f = match files.contains_key(&name) {
        true => v.lookup(root, name.as_bytes()).unwrap(),
        false => v.create(root, name.as_bytes(), 0o644).unwrap(),
    };
    v.write_at(f, 0, &vec![byte; 2 * BLOCK]).unwrap();
    v.set_xattr(f, b"user.v", &[byte; 600], 0).unwrap();
    files.insert(name, byte);
    v.select_subvol(FIRST_SUBVOL).unwrap();
}

fn sample() -> Sample {
    let mut v = vol_features(4096, 1024, WITH_INLINE);
    let mut files = BTreeMap::new();
    for i in 0..24 {
        write(&mut v, FIRST_SUBVOL, &mut files, i, i + 1);
    }
    let mut living = Vec::new();
    for (n, name) in ["copy", "fixed", "gone1", "gone2"].iter().enumerate() {
        let id = v.snapshot(name.as_bytes(), *name == "fixed").unwrap();
        let mut own = files.clone();
        if *name != "fixed" {
            for i in 0..12 {
                write(&mut v, id, &mut own, 2 * i, 100 + n as u8 * 20 + i);
            }
        }
        living.push((id, own));
    }
    let mut deleted: Vec<u64> = living.split_off(2).iter().map(|l| l.0).collect();
    let (gone, _) = create_enc_root_flags(&mut v, b"gone3", 3, 4, 0);
    let (encrypted, key) = create_enc_root_flags(&mut v, b"vault", 5, 6, 0);
    v.crypt_unlock(encrypted, &key).unwrap();
    let mut own = BTreeMap::new();
    for i in 0..10 {
        write(&mut v, encrypted, &mut own, i, 200 + i);
    }
    v.crypt_lock(encrypted).unwrap();
    living.push((encrypted, own));
    living.push((FIRST_SUBVOL, files));
    v.reclaim(u64::MAX).unwrap();
    clean(&mut v);
    // Half of one has gone, and of the others nothing.
    v.reclaim_on_request = true;
    v.delete_subvol(deleted[1]).unwrap();
    v.set_reclaim_items_per_txn(4).unwrap();
    v.reclaim(1).unwrap();
    v.delete_subvol(deleted[0]).unwrap();
    v.delete_subvol(gone).unwrap();
    deleted.push(gone);
    let disk = v.into_dev();
    let mut v = still(&disk);
    clean(&mut v);
    for id in &deleted {
        let raw = raw(&mut v, *id).unwrap();
        assert_eq!(SubvolRef::parse(&raw).unwrap().state(), STATE_DELETED);
    }
    Sample {
        disk,
        key,
        living,
        encrypted,
        deleted,
    }
}

fn mount(d: &MemoryDisk) -> Vol {
    Volume::mount(d.clone(), false, (6, 0)).unwrap()
}

/// A mount that goes on with no deletion.
fn still(d: &MemoryDisk) -> Vol {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(d.clone(), false, (6, 0), &opts).unwrap()
}

fn key_of(id: u64) -> Key {
    Key::new(id, T_SUBVOL, 0)
}

fn raw(v: &mut Vol, id: u64) -> Option<Vec<u8>> {
    v.store.get(ROOT_TREE, &key_of(id)).unwrap()
}

fn flip(v: &mut Vol, id: u64, byte: usize, bit: usize) {
    let mut item = raw(v, id).unwrap();
    item[byte] ^= 1 << bit;
    tamper(v, |v| {
        v.store
            .insert(ROOT_TREE, key_of(id), &item)
            .map(|_| ())
            .unwrap();
    });
}

/// Every file of the living subvolumes is as it was, but for those of `but`.
fn assert_files(v: &mut Vol, s: &Sample, but: Option<u64>, ctx: &str) {
    for (id, files) in &s.living {
        if but == Some(*id) {
            continue;
        }
        if *id == s.encrypted && !v.crypt_is_unlocked(*id) {
            let r = v.crypt_unlock(*id, &s.key);
            r.unwrap_or_else(|e| panic!("{ctx}: unlock: {e:?}"));
        }
        let r = v.select_subvol(*id);
        r.unwrap_or_else(|e| panic!("{ctx}: subvolume {id}: {e:?}"));
        let root = v.root().unwrap();
        for (name, byte) in files {
            let f = v.lookup(root, name.as_bytes());
            let f = f.unwrap_or_else(|e| panic!("{ctx}: {id}: {name}: {e:?}"));
            let mut b = vec![0; 2 * BLOCK];
            assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()), "{ctx}: {id}: {name}");
            assert!(b.iter().all(|x| x == byte), "{ctx}: {id}: {name}");
            let x = v.get_xattr(f, b"user.v").unwrap();
            assert_eq!(x, [*byte; 600], "{ctx}: {id}: {name}");
        }
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
}

/// New files, in space that is free.
fn use_space(v: &mut Vol, round: usize) {
    let root = v.root().unwrap();
    for i in 0..12 {
        let f = v.create(root, format!("new{round}-{i}").as_bytes(), 0o644);
        v.write_at(f.unwrap(), 0, &vec![0xaa; 9 * BLOCK]).unwrap();
    }
    v.sync().unwrap();
}

/// What `id` was, a repair with or without the key, and what must be true after it.
fn sweep(which: impl Fn(&Sample) -> Vec<u64>, with_key: bool) {
    let s = sample();
    let step = if cfg!(debug_assertions) { 3 } else { 1 };
    let (mut right, mut alone, mut unseen) = (0, 0, 0);
    let mut n = 0;
    for id in which(&s) {
        for (what, at, len) in FIELDS {
            for i in 0..8 * len {
                n += 1;
                // (Those that mean something, always.)
                if n % step != 0 && i > 7 {
                    continue;
                }
                let ctx = format!("subvolume {id}, bit {i} of {what}, key: {with_key}");
                let mut v = still(&s.disk);
                let was = raw(&mut v, id).unwrap();
                flip(&mut v, id, at + i / 8, i % 8);
                let mut v = mount(&v.into_dev());
                let is_living = s.living.iter().any(|l| l.0 == id);
                if !is_living && raw(&mut v, id).is_none() {
                    // The mount has ended the deletion.
                    right += 1;
                    use_space(&mut v, 0);
                    assert_files(&mut v, &s, None, &ctx);
                    clean(&mut v);
                    continue;
                }
                if v.check().ok() {
                    // (Such a subvolume there can be.)
                    unseen += 1;
                    assert!(what == "flags" && is_living, "{ctx}: check finds nothing");
                    continue;
                }
                if with_key {
                    match v.crypt_unlock_check(s.encrypted, &s.key) {
                        Ok(tok) => v.crypt_unlock_for_repair(&tok).unwrap(),
                        Err(e) => panic!("{ctx}: the key: {e:?}"),
                    }
                }
                let log = v.repair(RepairOptions::default());
                let log = log.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                assert!(log.lost.is_empty(), "{ctx}: {log:#?}");
                let left_alone = !log.after.ok();
                let mut v = mount(&v.into_dev());
                use_space(&mut v, 0);
                if left_alone {
                    alone += 1;
                    assert!(!log.refused.is_empty(), "{ctx}: {log:#?}");
                    // Nothing of it was touched: with the right bit all is there again.
                    assert_files(&mut v, &s, Some(id), &ctx);
                    v.repair(RepairOptions::default()).unwrap();
                    use_space(&mut v, 1);
                    let now = raw(&mut v, id).unwrap();
                    assert_eq!(now[at + i / 8] ^ was[at + i / 8], 1 << (i % 8), "{ctx}");
                    flip(&mut v, id, at + i / 8, i % 8);
                    v = mount(&v.into_dev());
                } else {
                    right += 1;
                }
                assert_files(&mut v, &s, None, &ctx);
                v.reclaim(u64::MAX).unwrap();
                clean(&mut v);
                for id in &s.deleted {
                    assert_eq!(raw(&mut v, *id), None, "{ctx}: {id} is there again");
                }
                for (id, _) in &s.living {
                    let raw = raw(&mut v, *id).unwrap();
                    assert_eq!(SubvolRef::parse(&raw).unwrap().state(), STATE_LIVING);
                }
            }
        }
    }
    std::println!("corrected {right}, left alone {alone}, not seen {unseen}");
    assert!(right > 20, "{right}, {alone}, {unseen}");
}

#[test]
fn a_wrong_bit_in_a_living_plain_subvolume() {
    sweep(|s| s.living[..2].iter().map(|l| l.0).collect(), false);
}

#[test]
fn a_wrong_bit_in_a_plain_subvolume_that_is_being_deleted() {
    sweep(|s| s.deleted[..2].to_vec(), false);
}

#[test]
fn a_wrong_bit_in_an_encrypted_subvolume() {
    sweep(|s| vec![s.encrypted], false);
}

#[test]
fn a_wrong_bit_in_an_encrypted_subvolume_with_the_key() {
    sweep(|s| vec![s.encrypted], true);
}

#[test]
fn a_wrong_bit_in_an_encrypted_subvolume_that_is_being_deleted() {
    sweep(|s| s.deleted[2..].to_vec(), false);
}

/// Whoever does not repair, but deletes: that comes to its end too.
#[test]
fn a_subvolume_with_a_wrong_bit_can_be_deleted() {
    let s = sample();
    let mut done = 0;
    for id in [s.living[0].0, s.living[1].0, s.encrypted] {
        for (what, at, len) in FIELDS {
            for i in (0..8 * len).filter(|i| i % 5 == 0 || *i < 8) {
                let ctx = format!("subvolume {id}, bit {i} of {what}");
                let mut v = still(&s.disk);
                flip(&mut v, id, at + i / 8, i % 8);
                let mut v = mount(&v.into_dev());
                match v.delete_subvol(id) {
                    Ok(()) => done += 1,
                    // (It is being deleted already, says the item.)
                    Err(NxfsError::NotFound | NxfsError::Corrupted | NxfsError::NotSupported) => {}
                    Err(e) => panic!("{ctx}: {e:?}"),
                }
                v.reclaim(u64::MAX).unwrap();
                assert_files(&mut v, &s, Some(id), &ctx);
                let log = v.repair(RepairOptions::default()).unwrap();
                assert!(log.lost.is_empty(), "{ctx}: {log:#?}");
                use_space(&mut v, 0);
                assert_files(&mut v, &s, Some(id), &ctx);
            }
        }
    }
    assert!(done > 60, "{done}");
}

/// A receive that was cut off, and one bit of its subvolume is wrong too. Nobody has
/// ever seen what it holds, so it may go or stay. But it never turns into a subvolume
/// that looks complete, no other one loses anything, and its space comes back.
#[test]
fn a_wrong_bit_in_a_subvolume_that_is_being_received() {
    let s = sample();
    let mut v = still(&s.disk);
    // (In the item it differs from a finished snapshot only by this.)
    let part = v.snapshot(b"part", true).unwrap();
    tamper(&mut v, |v| {
        v.edit_subvol(part, |sv| sv.flags = SUBVOL_RECEIVING)
            .unwrap();
    });
    v.sync().unwrap();
    let state = SubvolRef::parse(&raw(&mut v, part).unwrap())
        .unwrap()
        .state();
    assert_eq!(state, crate::format::registry::STATE_RECEIVING);
    let disk = v.into_dev();
    let (mut gone, mut left) = (0, 0);
    for mounted in [true, false] {
        for (what, at, len) in FIELDS {
            // (Debug builds are slow: there each bit in one of the two ways.)
            let half = |i: &usize| !cfg!(debug_assertions) || i.is_multiple_of(2) == mounted;
            for i in (0..8 * len).filter(half) {
                let ctx = format!("bit {i} of {what}, mounted before: {mounted}");
                let mut v = still(&disk);
                flip(&mut v, part, at + i / 8, i % 8);
                let disk = v.into_dev();
                // (Without a mount before, nothing was taken away yet.)
                let mut v = if mounted { mount(&disk) } else { still(&disk) };
                use_space(&mut v, 0);
                let log = v.repair(RepairOptions::default());
                let log = log.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                let mut v = mount(&v.into_dev());
                use_space(&mut v, 1);
                assert_files(&mut v, &s, None, &ctx);
                let seen = v.list_subvols().unwrap();
                let seen = seen.iter().any(|l| l.id == part && !l.damaged);
                assert!(!seen, "{ctx}: it looks complete: {log:#?}");
                if raw(&mut v, part).is_none() {
                    gone += 1;
                } else {
                    left += 1;
                    v.delete_subvol(part)
                        .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                }
                v.reclaim(u64::MAX).unwrap();
                clean(&mut v);
                assert_eq!(raw(&mut v, part), None, "{ctx}");
            }
        }
    }
    std::println!("{gone} went, {left} stayed");
    assert!(gone > 0);
}
