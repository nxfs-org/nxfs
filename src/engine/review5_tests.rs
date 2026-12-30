// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults that the review of the merged engine found: rules of one side that
//! the calls of the other side did not follow.

use alloc::vec::Vec;
use alloc::{format, vec};

use super::crypt::CRYPT_FLAG_LZ4;
use super::crypt_store_tests::create_enc_root_flags;
use super::format::*;
use super::fs::*;
use super::fsync_error_tests::{Fail, two_files};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const B: usize = 4096;
const T: (u64, u32) = (1, 0);

const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 100_000,
};

fn vol(blocks: usize) -> Volume<MemoryDisk> {
    Volume::format_with(MemoryDisk::new(blocks), UUID, HKEY, T, 1024).unwrap()
}

/// Closing the last handle of a deleted file and reclaiming commit on their
/// own. After a failed commit they must not: the lost calls would be missing
/// from a newer commit, and `fsync` could no longer tell.
#[test]
fn nothing_commits_after_a_failed_commit() {
    let (mut v, fail, a, b) = two_files();
    let root = v.root().unwrap();
    v.open(a).unwrap();
    v.unlink(root, b"a").unwrap();
    v.sync().unwrap();
    v.write_at(b, 0, &[3; 9000]).unwrap();
    fail.set(Fail::Writes);
    assert!(v.sync().is_err());
    fail.set(Fail::None);
    let before = v.store.generation();
    assert!(v.changes_lost());
    v.release(a).unwrap();
    assert_eq!(v.store.generation(), before, "release");
    assert_eq!(v.reclaim(u64::MAX), Err(NxfsError::Io));
    assert_eq!(v.store.generation(), before, "reclaim");
    assert_eq!(v.fsync(b), Err(NxfsError::Io));
    assert_eq!(v.cached_room(), 0);
}

/// Cached writes and attributes take the set-uid bits along that the frontend
/// had when it accepted them; the bits that the call is to strip stay away.
#[test]
fn cached_attributes_do_not_bring_stripped_bits_back() {
    let mut v = vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o6755).unwrap();
    let strip = Strip {
        mode: 0o6000,
        ..Strip::default()
    };
    let a = SetAttr {
        mode: Some(0o6755),
        ..SetAttr::default()
    };
    let i = v.with_strip(strip, |v| v.write_cached(f, 0, b"x", &a, false));
    assert_eq!(i.unwrap().mode & 0o7777, 0o755, "write_cached");
    v.setattr(f, Some(0o6755), None, None, None, None).unwrap();
    let i = v.with_strip(strip, |v| v.setattr_promised(f, &a));
    assert_eq!(i.unwrap().mode & 0o7777, 0o755, "setattr_promised");
    assert_eq!(v.getattr(f).unwrap().mode & 0o7777, 0o755);
}

/// The same for a frontend with a cache of its own.
#[test]
fn a_cached_write_into_preallocated_space_works_on_a_full_volume() {
    let mut v = Volume::format_with(MemoryDisk::new(16384), UUID, HKEY, T, 32768).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"reserved", 0o644).unwrap();
    v.fallocate(f, 0, 0, 1 << 20).unwrap();
    let o = v.create(root, b"other", 0o644).unwrap();
    let mut at = 0;
    while let Ok(n) = v.write_at(o, at, &[7; 1 << 16]) {
        at += n as u64;
    }
    let mut k = 0;
    while v.create(root, format!("n{k}").as_bytes(), 0o644).is_ok() {
        k += 1;
    }
    let a = SetAttr::default();
    let full = v.write_cached(o, at + (1 << 20), &[1; B], &a, false);
    assert_eq!(full.map(|_| ()), Err(NxfsError::NoSpace), "not full");
    v.write_cached(f, 0, &[1; B], &a, false)
        .expect("a write into preallocated space");
}

/// What the key of an encrypted subvolume has opened does not answer a read
/// of the same blocks in another one, whose own check would refuse them.
#[test]
fn decompressed_data_stays_with_its_subvolume() {
    let disk = MemoryDisk::new(16384);
    let mut v = Volume::format_features(disk, UUID, HKEY, T, 1024, WITH_LZ4).unwrap();
    let plain = v.store.selected();
    let (enc, key) = create_enc_root_flags(&mut v, b"vault", 5, 40, CRYPT_FLAG_LZ4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o600).unwrap();
    v.set_compression(f, true).unwrap();
    let secret = vec![0x5a; 16 * B];
    v.write_at(f, 0, &secret).unwrap();
    v.sync().unwrap();
    let item = v.store.get(SV, &Key::new(f.ino, T_EXTENT_DATA, 0));
    let e = FileExtent::decode(&item.unwrap().unwrap()).unwrap();
    assert_ne!(e.compression, 0);
    v.select_subvol(plain).unwrap();
    let mut buf = vec![0; secret.len()];
    v.read_at_in(enc, f, 0, &mut buf).unwrap();
    assert!(buf == secret);
    assert_eq!(v.store.selected(), plain);
    let got = v.decompress_extent(&e);
    assert!(got.is_err(), "the plain subvolume got the vault's data");
}

/// A node that some earlier call could not read says nothing about the next
/// call, whose failed write must not count as a damaged tree.
#[test]
fn an_unread_node_is_forgotten_before_the_next_change() {
    let mut v = vol(4096);
    let root = v.root().unwrap();
    v.store.test_node_cache().unread = Some((99, NxfsError::Io));
    v.create(root, b"f", 0o644).unwrap();
    assert_eq!(v.store.take_unread(), None, "after a change");
    v.store.test_node_cache().unread = Some((99, NxfsError::Io));
    v.store.test_node_cache().clear();
    assert_eq!(v.store.take_unread(), None, "after clearing the cache");
}

/// A call that was undone gives the room of its new nodes back to the cache.
#[test]
fn an_undone_call_keeps_no_room_in_the_node_cache() {
    let mut v = vol(8192);
    v.set_durability(BATCHED).unwrap();
    let root = v.root().unwrap();
    for i in 0..2000 {
        v.create(root, format!("file{i}").as_bytes(), 0o644)
            .unwrap();
    }
    v.sync().unwrap();
    v.store.begin().unwrap();
    let before = v.store.test_node_cache().out;
    let sp = v.store.savepoint().unwrap();
    v.store
        .insert(SV, Key::new(1 << 40, T_XATTR, 0), &[0; 8])
        .unwrap();
    assert_ne!(v.store.test_node_cache().out, before, "no node was taken");
    v.store.rollback(sp);
    assert_eq!(v.store.test_node_cache().out, before);
    v.store.abort();
}

/// Going from read-only to writable reclaims what a crash left, as a mount
/// does; without room for writes, none is promised.
#[test]
fn a_remount_to_writable_reclaims() {
    let mut v = vol(8192);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![1; 400 * B]).unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"f").unwrap();
    let used = v.statfs().1;
    let mut v = Volume::mount(v.into_dev(), true, T).unwrap();
    assert_eq!(v.cached_room(), 0, "read-only");
    v.remount(false, T).unwrap();
    assert!(
        v.statfs().1 + 400 <= used,
        "the deleted file is still there"
    );
    assert!(v.cached_room() > 0);
    assert!(v.check().ok());
}

/// A visitor that wants no more names is not told about later ones, nor about
/// damage in an item behind them. An item is read as a whole: a damaged one
/// tells no name at all.
#[test]
fn a_list_of_attributes_ends_where_its_visitor_ends_it() {
    let mut v = vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_xattr(f, b"user.a", b"1", 0).unwrap();
    v.set_xattr(f, b"user.b", b"2", 0).unwrap();
    let names = v.list_xattr(f).unwrap();
    let (lo, hi) = (Key::new(f.ino, T_XATTR, 0), Key::new(f.ino, T_XATTR + 1, 0));
    let items = v.store.range(SV, lo, hi, 2).unwrap();
    let list = |v: &Volume<MemoryDisk>, most: usize| {
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let r = v.list_xattr_visit_shared(f, |n| {
            seen.push(n.to_vec());
            seen.len() < most
        });
        (r, seen)
    };
    // The second item, then the first one: a name of six bytes, cut off.
    for (key, item) in items.into_iter().rev() {
        assert_eq!(list(&v, 1), (Ok(()), names[..1].to_vec()));
        let cut = [&item[..], &[6, b'b']].concat();
        v.store.begin().unwrap();
        v.store.insert(SV, key, &cut).unwrap();
        v.store.commit(T).unwrap();
        assert_eq!(list(&v, 9).0, Err(NxfsError::Corrupted));
    }
    assert_eq!(list(&v, 1), (Err(NxfsError::Corrupted), Vec::new()));
}

/// The generation in the root pointer of a snapshot is wrong, and is that of the
/// next commit: no commit takes the pointer for its own.
#[test]
fn a_damaged_pointer_with_the_next_generation_stops_no_commit() {
    let mut v = vol(4096);
    let root = v.root().unwrap();
    v.create(root, b"f", 0o644).unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    let key = Key::new(snap, T_SUBVOL, 0);
    let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
    raw[8..16].copy_from_slice(&(v.store.generation() + 2).to_le_bytes());
    v.store.begin().unwrap();
    v.store.insert(ROOT_TREE, key, &raw).unwrap();
    v.store.commit(T).unwrap();
    for name in [b"a", b"b", b"c"] {
        v.create(root, name, 0o644).unwrap();
    }
    v.delete_subvol(snap).unwrap();
    v.lookup(root, b"c").unwrap();
}
