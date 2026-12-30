// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a device needs, asked before mounting, and features that nothing uses
//! any more (COMPATIBILITY 3).

use alloc::vec::Vec;

use super::crypt_store_tests::{assert_clean, create_enc_root_flags, tamper};
use super::format::*;
use super::fs::{Volume, required_features};
use super::fs_tests::vol;
use crate::error::NxfsError;
use crate::format::feature::{Access, Unknown};
use crate::format::registry::{ENCRYPTION_FEATURE, LZ4_FEATURE};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

/// Name and count of each feature, by the device alone.
fn used(v: &Vol) -> Vec<(alloc::string::String, Option<u64>)> {
    let needs = required_features(&v.store.dev).unwrap();
    assert_eq!(needs.generation, v.store.committed.generation);
    assert_eq!(needs.access, Access::ReadWrite);
    assert!(needs.features.iter().all(|f| f.known));
    let list = needs.features.into_iter();
    list.map(|f| (f.name.unwrap(), f.count)).collect()
}

#[test]
fn unused_features_are_turned_off_and_come_back() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    assert_eq!(used(&v), []);
    assert_eq!(v.drop_unused_features(), Ok([].into()));
    let compressed = |v: &mut Vol| {
        let f = v.create(root, b"f", 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        v.write_at(f, 0, &[7; 16 * BLOCK]).unwrap();
    };
    compressed(&mut v);
    let (enc, key) = create_enc_root_flags(&mut v, b"vault", 0x71, 9, 0);
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let lz4 = LZ4_FEATURE.name;
    let crypt = ENCRYPTION_FEATURE.name;
    let count = |v: &Vol, name: &str| {
        let all = used(v);
        all.iter().find(|f| f.0 == name).map(|f| f.1)
    };
    assert_eq!(count(&v, crypt), Some(Some(1)));
    assert!(count(&v, lz4).unwrap() > Some(0));
    // Both are needed.
    assert_eq!(v.drop_unused_features(), Ok([].into()));
    assert_eq!(used(&v).len(), 2);
    v.unlink(root, b"f").unwrap();
    assert_eq!(count(&v, lz4), Some(Some(0)));
    assert_eq!(v.drop_unused_features(), Ok([lz4].into()));
    assert_eq!(count(&v, lz4), None);
    assert_eq!(count(&v, crypt), Some(Some(1)));
    assert_clean(&mut v);
    // Damage: nothing is changed. A deletion that is not finished counts.
    let k = Key::new(200, T_ROOT_ITEM, 0);
    tamper(&mut v, |v| v.store.insert(ROOT_TREE, k, b"junk").unwrap());
    assert_eq!(v.drop_unused_features(), Err(NxfsError::Corrupted));
    tamper(&mut v, |v| assert!(v.store.delete(ROOT_TREE, &k).unwrap()));
    v.reclaim_on_request = true;
    v.delete_subvol(enc).unwrap();
    assert_eq!(v.drop_unused_features(), Ok([].into()));
    while v.reclaim(8).unwrap() > 0 || v.reclaim_pending().unwrap() {}
    assert_eq!(v.drop_unused_features(), Ok([crypt].into()));
    assert_eq!(used(&v), []);
    assert!(v.crypt_unlock(enc, &key).is_err());
    assert_clean(&mut v);

    // It stays so after a mount, and the first use turns it on again.
    let mut v = Volume::mount(v.into_dev(), false, (9, 0)).unwrap();
    assert_eq!(used(&v), []);
    compressed(&mut v);
    assert!(count(&v, lz4).unwrap() > Some(0));
    assert_clean(&mut v);
    let mut v = Volume::mount(v.into_dev(), true, (9, 0)).unwrap();
    assert_eq!(v.drop_unused_features(), Err(NxfsError::ReadOnly));
}

/// A volume of a later version says what it needs, though this one cannot open it.
#[test]
fn features_of_a_later_version_are_told() {
    let mut v = vol(4096, 1024);
    v.store
        .commit_records((3, 0), |slot, _| {
            slot.incompat.insert(77);
            slot.compat.insert(3);
            Ok(())
        })
        .unwrap();
    let dev = v.into_dev();
    let needs = required_features(&dev).unwrap();
    let list: Vec<_> = needs.features.iter().map(|f| (f.bit, f.known)).collect();
    assert_eq!(list, [(77, false), (3, false)]);
    let Access::Refused(why) = &needs.access else {
        panic!("{needs:?}");
    };
    assert!(matches!(why[..], [Unknown::Feature { bit: 77, .. }]));
    assert_eq!(
        Volume::mount(dev, false, (4, 0)).err(),
        Some(NxfsError::NotSupported)
    );
    assert_eq!(
        required_features(&MemoryDisk::new(4096)),
        Err(NxfsError::Corrupted)
    );
}
