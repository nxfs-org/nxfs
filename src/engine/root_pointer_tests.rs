// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A wrong bit in the root pointer of a subvolume, although every node is good (REPAIR 3,
//! step 1): the extent item of the root node and the node itself know better.

use alloc::vec::Vec;

use super::crypt_store_tests::{enc_vol, tamper};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::mount_slot_tests::{load, save};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

const PLAIN: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: false,
    drop_tree: None,
};
const SALVAGE: RepairOptions = RepairOptions {
    salvage: true,
    ..PLAIN
};

fn item(id: u64) -> Key {
    Key::new(id, T_SUBVOL, 0)
}

/// Turns bits (byte, mask) in the item of subvolume `id`, and mounts the volume again.
fn turn(mut v: Vol, id: u64, bits: &[(usize, u8)]) -> Vol {
    tamper(&mut v, |v| {
        let mut b = v.store.get(ROOT_TREE, &item(id)).unwrap().unwrap();
        for (at, mask) in bits {
            b[*at] ^= mask;
        }
        v.store.insert(ROOT_TREE, item(id), &b).unwrap();
    });
    Volume::mount(v.into_dev(), false, (5000, 0)).unwrap()
}

fn name(i: usize) -> alloc::string::String {
    format!("a file with number {i}")
}

fn assert_all(v: &mut Vol, files: usize, what: &str) {
    for i in 0..files {
        let want = Ok([i as u8; 3000].to_vec());
        assert_eq!(load(v, &name(i), 3000), want, "{what}: {i}");
    }
}

fn with_files(files: usize) -> MemoryDisk {
    let mut v = vol(8192, 1024);
    for i in 0..files {
        save(&mut v, &name(i), &[i as u8; 3000]);
    }
    v.unmount().unwrap()
}

#[test]
fn a_wrong_bit_in_a_root_pointer_loses_nothing() {
    for (files, step) in [(5, 1), (400, 7)] {
        let dev = with_files(files);
        // Block, generation, CRC, level.
        for bit in (0..168).step_by(step) {
            for options in [PLAIN, SALVAGE] {
                let what = format!("{files} files, bit {bit}, {}", options.salvage);
                let v = Volume::mount(dev.clone(), false, (4000, 0)).unwrap();
                let mut v = turn(v, FIRST_SUBVOL, &[(bit / 8, 1 << (bit % 8))]);
                assert!(!v.check().ok(), "{what}");
                let log = v
                    .repair(options)
                    .unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert!(log.lost.is_empty(), "{what}: {log:#?}");
                assert!(log.after.ok(), "{what}: {log:#?}");
                let told = log.actions.iter().filter(|a| a.contains("root pointer"));
                assert_eq!(told.count(), 1, "{what}: {log:#?}");
                let mut v = Volume::mount(v.unmount().unwrap(), false, (6000, 0)).unwrap();
                assert_all(&mut v, files, &what);
                clean(&mut v);
            }
        }
    }
}

/// The root of a snapshot can be the node of its origin, and both can be wrong.
#[test]
fn a_snapshot_and_its_origin_get_their_roots_back() {
    let mut v = Volume::mount(with_files(60), false, (4000, 0)).unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    save(&mut v, "new", b"later");
    v.sync().unwrap();
    let v = turn(v, snap, &[(1, 2)]);
    let mut v = turn(v, FIRST_SUBVOL, &[(17, 4)]);
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.lost.is_empty() && log.after.ok(), "{log:#?}");
    let mut v = Volume::mount(v.unmount().unwrap(), false, (6000, 0)).unwrap();
    assert_all(&mut v, 60, "origin");
    assert_eq!(load(&mut v, "new", 5), Ok(b"later".to_vec()));
    v.select_subvol(snap).unwrap();
    assert_all(&mut v, 60, "snapshot");
}

/// With more than one wrong field nothing proves which node it is: it is not made empty,
/// nothing is freed, and the other subvolumes are repaired.
#[test]
fn a_root_that_nothing_proves_is_not_given_up() {
    for files in [5, 400] {
        let v = Volume::mount(with_files(files), false, (4000, 0)).unwrap();
        // The generation and the CRC.
        let bits = [(8, 1), (17, 4)];
        let mut v = turn(v, FIRST_SUBVOL, &bits);
        assert_eq!(v.repair(PLAIN).err(), Some(NxfsError::Corrupted));
        let log = v.repair(SALVAGE).unwrap();
        let told = |l: &[alloc::string::String]| l.iter().any(|l| l.contains("may be its root"));
        assert!(told(&log.refused), "{log:#?}");
        assert!(log.lost.is_empty(), "{log:#?}");
        let v = Volume::mount(v.unmount().unwrap(), false, (6000, 0)).unwrap();
        let mut v = turn(v, FIRST_SUBVOL, &bits);
        assert_all(&mut v, files, "the pointer is right again");
        clean(&mut v);
    }
}

/// The tag in the pointer proves the root node of an encrypted one, without its key.
#[test]
fn an_encrypted_subvolume_gets_its_root_back_without_its_key() {
    for bits in [(0, 4), (8, 1), (18, 32), (20, 1)] {
        let (mut v, enc, _key) = enc_vol(0x51);
        let root = v.root().unwrap();
        v.create(root, b"inside", 0o600).unwrap();
        v.sync().unwrap();
        let mut v = turn(v, enc, &[bits]);
        let log = v.repair(PLAIN).unwrap();
        assert!(log.after.ok(), "{bits:?}: {log:#?}");
        let told: Vec<_> = log.actions.iter().collect();
        assert!(told.iter().any(|a| a.contains("root pointer")), "{told:#?}");
    }
}
