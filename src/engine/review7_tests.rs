// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults that the seventh review of the engine found, without a lack of memory
//! (for those: `nomem_tests`).

use super::crypt::MasterKey;
use super::crypt_tests::{test_keyfile_slot, test_recovery_slot};
use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::pool_test_help::*;
use crate::error::NxfsError;
use crate::storage::BlockDevice;

/// Nodes of an encrypted subvolume that cannot be looked up are known by what the
/// block was allocated for. They are neither lost nor damaged.
#[test]
fn encrypted_nodes_without_their_subvolume_are_not_damaged() {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let slots = [test_keyfile_slot(10), test_recovery_slot(20)];
    let key = MasterKey::from_bytes(&[3; 32]).unwrap();
    let enc = v.crypt_create(b"vault", &key, &slots).unwrap();
    let node = v.subvol_item(enc).unwrap().root.block;
    v.sync().unwrap();
    v.txn_now(Class::Giving, |v| {
        v.store.delete(ROOT_TREE, &Key::new(enc, T_SUBVOL, 0))
    })
    .unwrap();
    assert!(v.subvol_item(enc).is_err());
    let (m, at) = v.store.dev.holders(node)[0];
    // One copy is damaged, and is healed from the other one.
    let dev = v.store.dev.members[m].dev.as_mut().unwrap();
    dev.write_block(at, &[0xaa; BLOCK]).unwrap();
    let rep = v.scrub().unwrap();
    assert_eq!((rep.bad, rep.healed), (1, 1), "{rep:?}");
    assert_eq!((rep.unrecoverable, rep.unverifiable_mismatch), (0, 0));
    assert_eq!(v.scrub().unwrap().bad, 0);
    // A member that has lost everything gets it, too.
    let mut members = v.into_dev().into_devices();
    let mut had = [0; BLOCK];
    members[m].read_block(at, &mut had).unwrap();
    members[m] = emptied(&members[m]);
    let mut v = mount(members, false);
    assert_eq!(rebuild(&mut v).lost, 0);
    assert_eq!(bad_copies(&mut v).len(), 0);
    let mut has = [0; BLOCK];
    let dev = v.members()[m].dev.as_ref().unwrap();
    dev.read_block(at, &mut has).unwrap();
    assert!(has == had);
}

/// After a failure that only a new mount can mend, no call joins the batch.
#[test]
fn a_batch_takes_nothing_once_writing_has_stopped() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let many = Durability::Batched {
        max_dirty_nodes: 1000,
    };
    v.set_durability(many).unwrap();
    v.create(root, b"a", 0o644).unwrap();
    assert!(v.store.in_txn());
    v.store.stop_writes();
    assert_eq!(v.create(root, b"b", 0o644), Err(NxfsError::Io));
    assert!(v.lookup(root, b"b").is_err());
}

/// A change that also strips the set-id bits keeps the time that the caller gave.
#[test]
fn a_given_ctime_survives_the_stripping() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o6755).unwrap();
    v.set_now((5000, 0)).unwrap();
    let strip = Strip {
        mode: 0o6000,
        ..Strip::default()
    };
    let a = SetAttr {
        ctime: Some((4000, 7)),
        ..SetAttr::default()
    };
    let none = SetAttr::default();
    let i = v.with_strip(strip, |v| v.write_cached(f, 0, b"x", &a, false));
    let i = i.unwrap();
    assert_eq!((i.mode & 0o7777, i.ctime), (0o755, (4000, 7)));
    v.setattr(f, Some(0o6755), None, None, None, None).unwrap();
    let i = v.with_strip(strip, |v| v.setattr_promised(f, &a)).unwrap();
    assert_eq!((i.mode & 0o7777, i.ctime), (0o755, (4000, 7)));
    v.setattr(f, Some(0o6755), None, None, None, None).unwrap();
    let i = v.with_strip(strip, |v| v.setattr_with(f, &a)).unwrap();
    assert_eq!((i.mode & 0o7777, i.ctime), (0o755, (4000, 7)));
    // Without one, the stripping is a change of its own.
    v.setattr(f, Some(0o6755), None, None, None, None).unwrap();
    v.set_now((6000, 0)).unwrap();
    let i = v.with_strip(strip, |v| v.write_cached(f, 0, b"y", &none, false));
    assert_eq!(i.unwrap().ctime, (6000, 0));
}
