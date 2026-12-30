// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults that the ninth review of the engine found: items of a fixed layout that a
//! later version made longer (COMPATIBILITY 4, rules 1 and 3), and truncates that a
//! power cut ended.

use alloc::vec;
use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::crypt_store_tests::{create_enc_root, tamper, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::send::{ReceiveOptions, SendOptions};
use super::space_tests::{down_to_the_floor, fits};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;
const T: (u64, u32) = (7, 0);

fn default_item(v: &mut Vol) -> Option<Vec<u8>> {
    let k = Key::new(0, T_DEFAULT_SUBVOL, 0);
    v.store.get(ROOT_TREE, &k).unwrap()
}

/// Two plain subvolumes, `b"two"` is the default one, and its item has 8 bytes more.
fn longer_default() -> (Vol, u64) {
    let mut v = vol(4096, 1024);
    let two = v.snapshot(b"two", false).unwrap();
    v.set_default_subvol(two).unwrap();
    let mut b = default_item(&mut v).unwrap();
    assert_eq!(b.len(), 8);
    b.extend_from_slice(b"new part");
    tamper(&mut v, |v| {
        let k = Key::new(0, T_DEFAULT_SUBVOL, 0);
        v.store.insert(ROOT_TREE, k, &b).unwrap();
    });
    (v, two)
}

/// A control: with the item as this version writes it all is well.
#[test]
fn the_default_subvolume_mounts_and_boots() {
    let mut v = vol(4096, 1024);
    let two = v.snapshot(b"two", false).unwrap();
    v.set_default_subvol(two).unwrap();
    clean(&mut v);
    let dev = v.unmount().unwrap();
    let mut sc = BootScratch::new();
    assert!(BootVolume::open(&dev, &mut sc).is_ok());
    assert!(Volume::mount(dev, false, T).is_ok());
}

#[test]
fn a_longer_default_subvol_mounts() {
    let (v, two) = longer_default();
    let dev = v.unmount().unwrap();
    let r = Volume::mount(dev, false, T);
    let mut v = r.unwrap_or_else(|e| panic!("mount: {e:?}"));
    assert_eq!(v.default_subvol(), Ok(two));
}

#[test]
fn a_longer_default_subvol_boots() {
    let (v, _) = longer_default();
    let dev = v.unmount().unwrap();
    let mut sc = BootScratch::new();
    let r = BootVolume::open(&dev, &mut sc).map(|_| ());
    assert_eq!(r, Ok(()));
}

#[test]
fn a_longer_default_subvol_is_no_damage() {
    let (mut v, two) = longer_default();
    let r = v.check();
    v.repair(RepairOptions::default()).unwrap();
    let b = default_item(&mut v);
    assert!(r.problems.is_empty());
    assert_eq!(b.unwrap(), [&two.to_le_bytes()[..], b"new part"].concat());
}

#[test]
fn a_longer_default_subvol_is_changed_in_place() {
    let (mut v, _) = longer_default();
    v.set_default_subvol(FIRST_SUBVOL).unwrap();
    let b = default_item(&mut v).unwrap();
    assert_eq!(b, [&FIRST_SUBVOL.to_le_bytes()[..], b"new part"].concat());
}

/// A received copy whose RECEIVED item is longer: it can be sent on, and it is the
/// parent of the next difference.
#[test]
fn a_longer_received_item_is_used() {
    let mut src = vol(4096, 1024);
    let root = src.root().unwrap();
    let f = src.create(root, b"f", 0o644).unwrap();
    src.write_at(f, 0, &vec![5; 9000]).unwrap();
    let one = src.snapshot(b"one", true).unwrap();
    src.write_at(f, 0, &[6; 100]).unwrap();
    let two = src.snapshot(b"two", true).unwrap();
    let (mut full, mut more) = (Vec::new(), Vec::new());
    src.send(one, None, &SendOptions::new(), &mut full).unwrap();
    src.send(two, Some(one), &SendOptions::new(), &mut more)
        .unwrap();
    for longer in [false, true] {
        let mut dst = vol(4096, 1024);
        let opts = ReceiveOptions::new();
        let got = dst.receive(&mut &full[..], &opts).unwrap();
        if longer {
            tamper(&mut dst, |v| {
                let k = Key::new(got, T_RECEIVED, 0);
                let mut b = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
                assert_eq!(b.len(), 24);
                b.extend_from_slice(b"new part");
                v.store.insert(ROOT_TREE, k, &b).unwrap();
            });
        }
        assert!(dst.check().problems.is_empty());
        let sent = dst.send(got, None, &SendOptions::new(), &mut Vec::new());
        let next = dst.receive(&mut &more[..], &opts);
        assert!(sent.is_ok() && next.is_ok(), "longer {longer}");
    }
}

/// ROOT and GROUP: 8 bytes more, kept by all that changes them.
#[test]
fn longer_root_and_group_items_keep_their_rest() {
    let mut v = vol(4096, 1024);
    let ends = |v: &mut Vol| -> Vec<(u64, Key, bool)> {
        let mut out = Vec::new();
        for (tree, ty) in [(ROOT_TREE, T_ROOT_ITEM), (GROUP_TREE, T_GROUP)] {
            let all = v.store.range(tree, Key::MIN, Key::MAX, usize::MAX);
            for (k, b) in all.unwrap().into_iter().filter(|i| i.0.ty == ty) {
                out.push((tree, k, b.ends_with(b"new part")));
            }
        }
        out
    };
    let all = ends(&mut v);
    tamper(&mut v, |v| {
        for &(tree, k, _) in &all {
            let mut b = v.store.get(tree, &k).unwrap().unwrap();
            b.extend_from_slice(b"new part");
            v.store.insert(tree, k, &b).unwrap();
        }
    });
    let work = |v: &mut Vol, n: u8| {
        let root = v.root().unwrap();
        let f = v.create(root, &[b'f', n], 0o644).unwrap();
        v.write_at(f, 0, &vec![n; 900_000]).unwrap();
        v.sync().unwrap();
        assert!(ends(v).iter().all(|i| i.2), "{n}: {:?}", ends(v));
    };
    assert!(ends(&mut v).iter().all(|i| i.2), "{:?}", ends(&mut v));
    work(&mut v, b'1');
    clean(&mut v);
    let mut v = Volume::mount(v.unmount().unwrap(), false, T).unwrap();
    work(&mut v, b'2');
    clean(&mut v);
    v.repair(RepairOptions::default()).unwrap();
    assert!(ends(&mut v).iter().all(|i| i.2), "{:?}", ends(&mut v));
    clean(&mut v);
}

fn on_request(dev: MemoryDisk) -> Vol {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(dev, false, T, &opts).unwrap()
}

/// A file of one extent of 600 blocks, of which a truncate to `size` (a whole number
/// of blocks) could free only pieces before the power went (a full volume does that).
fn cut_truncate(size: u64) -> (MemoryDisk, InodeRef) {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![0x77; 600 * BLOCK]).unwrap();
    v.sync().unwrap();
    v.reclaim_on_request = true;
    TEST_ONLY_PIECES.with(|c| c.set(true));
    v.truncate(f, size).unwrap();
    TEST_ONLY_PIECES.with(|c| c.set(false));
    v.sync().unwrap();
    clean(&mut v); // (With its mark this is nothing wrong.)
    assert!(v.store.mark_has(FIRST_SUBVOL, f.ino).unwrap());
    (v.into_dev(), f)
}

/// Makes the file longer again. What is behind the old end must be zeros.
fn grown(v: &mut Vol, f: InodeRef, size: u64) -> usize {
    let long = 600 * BLOCK;
    v.truncate(f, long as u64).unwrap();
    let mut b = vec![1; long];
    assert_eq!(v.read_at(f, 0, &mut b), Ok(long));
    assert!(b[..size as usize].iter().all(|&x| x == 0x77));
    b[size as usize..].iter().filter(|&&x| x != 0).count()
}

/// A control: without a repair the mount ends the truncate.
#[test]
fn a_mount_ends_a_cut_truncate() {
    let size = 5 * BLOCK as u64;
    let (dev, f) = cut_truncate(size);
    let mut v = Volume::mount(dev, false, T).unwrap();
    clean(&mut v);
    assert_eq!(grown(&mut v, f, size), 0);
}

#[test]
fn repair_ends_a_cut_truncate() {
    let size = 5 * BLOCK as u64;
    let (dev, f) = cut_truncate(size);
    let mut v = on_request(dev);
    v.repair(RepairOptions::default()).unwrap();
    let after = v.check().problems;
    let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
    let old = grown(&mut v, f, size);
    assert!(after.is_empty() && old == 0);
}

/// The same without the mark: written data that reaches over the end gets one.
#[test]
fn repair_marks_what_reaches_over_the_end() {
    let size = 5 * BLOCK as u64;
    let (dev, f) = cut_truncate(size);
    let mut v = on_request(dev);
    tamper(&mut v, |v| {
        v.store.mark_clear(FIRST_SUBVOL, f.ino).unwrap();
    });
    let before = v.check().problems;
    assert!(!before.is_empty());
    v.repair(RepairOptions::default()).unwrap();
    let after = v.check().problems;
    assert!(after.is_empty());
    assert_eq!(grown(&mut v, f, size), 0);
}

/// The same without any switch for tests: a full volume alone leaves such a truncate.
#[test]
fn a_full_volume_leaves_such_a_truncate() {
    let mut v = vol_features(2500, 8192, WITH_INLINE);
    let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let size = 5 * BLOCK as u64;
    let long = v.create(root, b"long", 0o644).unwrap();
    let len = 1000 * BLOCK; // (One extent.)
    assert_eq!(v.write_at(long, 0, &vec![0x77; len]), Ok(len));
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut to = 0;
    while fits("write", v.write_at(f, to, &[1; BLOCK]).map(|_| ())) {
        to += 2 * BLOCK as u64;
    }
    down_to_the_floor(&mut v, f);
    let free = |v: &Vol| v.statfs().0 - v.statfs().1;
    while free(&v) > v.store.test_floor(Class::Freeing) + 1 {
        v.grouped(Class::Freeing, Cost::NONE.guessed(), |v| {
            v.write_at(f, to, &[1; BLOCK]).map(|_| ())
        })
        .unwrap();
        to += 2 * BLOCK as u64;
    }
    v.reclaim_on_request = true;
    v.truncate(long, size).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let k = |ty| Key::new(long.ino, ty, 0);
    let m = v
        .store
        .range(enc, k(T_EXTENT_DATA), k(T_EXTENT_DATA + 1), 1);
    let first = FileExtent::decode(&m.unwrap()[0].1).unwrap().lblocks();
    let marked = v.store.mark_has(enc, long.ino).unwrap();
    assert!(marked && first > 5);
    let mut v = on_request(v.into_dev());
    v.crypt_unlock(enc, &key).unwrap();
    v.repair(RepairOptions::default()).unwrap();
    let after = v.check().problems;
    let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.unlink(root, b"f").unwrap();
    v.truncate(long, len as u64).unwrap();
    let mut b = vec![1; len];
    assert_eq!(v.read_at(long, 0, &mut b), Ok(len));
    let old = b[size as usize..].iter().filter(|&&x| x != 0).count();
    assert!(after.is_empty() && old == 0);
}
