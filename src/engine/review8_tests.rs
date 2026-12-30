// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults of repair that the eighth review of the engine found.

use alloc::format;
use alloc::rc::Rc;
use alloc::vec::Vec;

use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::repair_io_tests::Flaky;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn hash_key(v: &Vol, name: &[u8]) -> Key {
    let key = v.store.dir_hash_key_for_selected().unwrap();
    let hash = siphash24(&key, name) & (u64::MAX >> 1);
    Key::new(ROOT_INO, T_DIR_HASH, hash)
}

/// Take both items of `name` out of the root folder.
fn forget_name(v: &mut Vol, name: &[u8]) {
    let k = hash_key(v, name);
    let e = v.locate_entry(ROOT_INO, name).unwrap().unwrap().1;
    tamper(v, |v| {
        assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
        let k = Key::new(ROOT_INO, T_DIR_INDEX, e.index);
        assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
    });
}

/// An attribute that cannot be put into its chain, because an item there is
/// damaged, stays where it is.
#[test]
fn an_attribute_behind_a_damaged_item_is_kept() {
    let mut v = vol(4096, 1024);
    v.set_hash_mask_for_tests(0);
    let root = v.root().unwrap();
    let f = v.create(root, b"file", 0o644).unwrap();
    for n in [b"user.a", b"user.b", b"user.c", b"user.d", b"user.e"] {
        v.set_xattr(f, n, &[n[5]; 900], 0).unwrap();
    }
    let items = |v: &mut Vol| {
        let from = Key::new(f.ino, T_XATTR, 0);
        let to = Key::new(f.ino, T_XATTR + 1, 0);
        v.store.range(FIRST_SUBVOL, from, to, usize::MAX).unwrap()
    };
    let chain = items(&mut v);
    assert_eq!(chain.len(), 3);
    tamper(&mut v, |v| {
        let mut first = chain[0].1.clone();
        first[0] = 0; // it does not go on any more
        v.store.insert(FIRST_SUBVOL, chain[0].0, &first).unwrap();
        v.store
            .insert(FIRST_SUBVOL, chain[1].0, &[0xff; 40])
            .unwrap();
    });
    v.repair(RepairOptions::default()).unwrap();
    let left = items(&mut v);
    assert!(
        left.iter()
            .any(|(_, b)| b.windows(6).any(|w| w == b"user.e"))
    );
}

/// The items of a folder are lost, and the references back are not: `--salvage`
/// gives everything its name again, and without it nothing is guessed.
#[test]
fn salvage_makes_names_from_references_back() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let docs = v.mkdir(root, b"docs", 0o755).unwrap();
    let inner = v.mkdir(docs, b"inner", 0o755).unwrap();
    let letter = v.create(root, b"letter", 0o644).unwrap();
    let twice = v.create(docs, b"one", 0o644).unwrap();
    v.link(twice, root, b"two").unwrap();
    for name in [&b"docs"[..], b"letter", b"two"] {
        forget_name(&mut v, name);
    }
    let disk = v.unmount().unwrap();

    let mut v = Volume::mount(disk.clone(), false, (3, 0)).unwrap();
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.stopped.is_none(), "{log:#?}");
    let root = v.root().unwrap();
    assert_eq!(v.lookup(root, b"docs"), Ok(docs), "{log:#?}");
    assert_eq!(v.lookup(docs, b"inner"), Ok(inner));
    assert_eq!(v.lookup(root, b"letter"), Ok(letter));
    assert_eq!(v.lookup(root, b"two"), Ok(twice));
    assert_eq!(v.getattr(twice).unwrap().nlink, 2);
    assert_eq!(v.lookup(root, b"lost+found"), Err(NxfsError::NotFound));
    let names = log.actions.iter().filter(|l| l.contains("made the name"));
    assert_eq!(names.count(), 3, "{log:#?}");
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);

    let mut v = Volume::mount(disk, false, (3, 0)).unwrap();
    v.repair(RepairOptions::default()).unwrap();
    let root = v.root().unwrap();
    assert_eq!(v.lookup(root, b"letter"), Err(NxfsError::NotFound));
    assert_eq!(v.getattr(twice).unwrap().nlink, 1);
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// The place of the name is taken by now: the file goes to `/lost+found`. And a
/// folder does not get a name inside itself.
#[test]
fn a_reference_back_takes_no_place_and_makes_no_circle() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let old = v.create(root, b"letter", 0o644).unwrap();
    let up = v.mkdir(root, b"up", 0o755).unwrap();
    let down = v.mkdir(up, b"down", 0o755).unwrap();
    forget_name(&mut v, b"letter");
    forget_name(&mut v, b"up");
    let new = v.create(root, b"letter", 0o644).unwrap();
    tamper(&mut v, |v| {
        let k = Key::new(up.ino, T_INODE_REF, ROOT_INO);
        let mut refs = decode_refs(&v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap()).unwrap();
        refs[0].0 = 77;
        v.store.delete(FIRST_SUBVOL, &k).unwrap();
        let k = Key::new(up.ino, T_INODE_REF, down.ino);
        v.store
            .insert(FIRST_SUBVOL, k, &encode_refs(&refs))
            .unwrap();
    });
    let log = v.repair(SALVAGE).unwrap();
    assert_eq!(v.lookup(root, b"letter"), Ok(new), "{log:#?}");
    let lost = v.lookup(root, b"lost+found").unwrap();
    for i in [old, up] {
        let name = format!("{}", i.ino);
        assert_eq!(v.lookup(lost, name.as_bytes()), Ok(i), "{log:#?}");
    }
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// A file lacks its item by hash, which repair makes again. One read that fails is
/// not damage: it must not cost the file its name.
#[test]
fn a_read_error_takes_no_name() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..130u32 {
        let f = v
            .create(root, format!("f{i:03}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[1; 10]).unwrap();
    }
    let f = v.lookup(root, b"f030").unwrap();
    let k = hash_key(&v, b"f030");
    tamper(&mut v, |v| {
        assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
    });
    let disk = v.unmount().unwrap();
    let opts = MountOptions {
        reclaim_on_request: true,
        cache_limit: 4,
        ..MountOptions::default()
    };
    // Without an error it gets its item again.
    let dev = Flaky::new(disk.clone());
    let faults = Rc::clone(&dev.faults);
    let mut v = Volume::mount_with(dev, false, (3, 0), &opts).unwrap();
    let start = faults.borrow().reads;
    v.repair(SALVAGE).unwrap();
    let reads = faults.borrow().reads - start;
    let root = v.root().unwrap();
    assert_eq!(v.lookup(root, b"f030"), Ok(f));
    let mut wrong = Vec::new();
    for n in 1..=reads {
        let dev = Flaky::new(disk.clone());
        let faults = Rc::clone(&dev.faults);
        let mut v = Volume::mount_with(dev, false, (3, 0), &opts).unwrap();
        let at = faults.borrow().reads + n;
        faults.borrow_mut().nth.insert(at);
        let Ok(log) = v.repair(SALVAGE) else {
            continue; // the error itself is a right answer
        };
        let takes =
            |l: &alloc::string::String| l.contains("removed the name") || l.contains("lost+found");
        wrong.extend(log.actions.into_iter().filter(takes).map(|l| (n, l)));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
