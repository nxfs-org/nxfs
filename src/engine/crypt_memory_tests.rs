// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What was decrypted is overwritten before its memory is given back.

use alloc::vec::Vec;

use super::crypt::{CRYPT_FLAG_LZ4, SlotKey};
use super::crypt_store_tests::{create_enc_root, create_enc_root_flags, vol_features, vol_inline};
use super::format::{
    BLOCK, Key, NODE_ENCRYPTED, T_EXTENT_DATA, T_XATTR, TreePtr, WITH_INLINE, WITH_LZ4,
};
use super::fs::{FileExtent, InodeRef, Volume};
use super::ncache::NodeArc;
use super::node::{Body, Node, TreeSort};
use super::store::CUR_SUBVOL;
use super::windows_tests::{leaves_nothing, only_clear_memory};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

static SECRET: [u8; 8] = [0xa7, 0x5b, 0x1d, 0xe2, 0x39, 0xc4, 0x86, 0x70];

/// Many of it. (Static, so that no copy is on the stack: what stands there gets
/// into the unused bytes of anything.)
static SECRETS: [u8; 400] = {
    let mut all = [0; 400];
    let mut i = 0;
    while i < all.len() {
        all[i] = SECRET[i % SECRET.len()];
        i += 1;
    }
    all
};

fn unlocked(seed: u8) -> (Volume<MemoryDisk>, u64, SlotKey) {
    only_clear_memory();
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"memory", seed, seed);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    (v, enc, key)
}

/// An item that no check knows, behind all others.
fn item(i: u64) -> Key {
    Key::new(1 << 40, T_XATTR, i)
}

/// Items with the secret, enough for many leaves.
fn put(v: &mut Volume<MemoryDisk>, enc: u64, from: u64, n: u64) {
    for i in from..from + n {
        v.store.insert(enc, item(i), &SECRETS).unwrap();
    }
}

#[test]
fn nodes_leave_nothing_in_memory() {
    let (mut v, enc, _) = unlocked(0x41);
    leaves_nothing(&SECRET, || {
        // Splits, replaced and removed items, merges; then the commit, which
        // hands the nodes to the cache.
        v.store.begin().unwrap();
        put(&mut v, enc, 0, 60);
        put(&mut v, enc, 10, 5);
        for i in 20..50 {
            assert!(v.store.delete(enc, &item(i)).unwrap());
        }
        v.store.commit((2000, 0)).unwrap();
        // The cached nodes are changed (moved out of the cache, or copied).
        v.store.begin().unwrap();
        put(&mut v, enc, 5, 2);
        v.store.commit((2001, 0)).unwrap();
        // Read again, one for the other.
        v.set_cache_limit(1);
        for i in (0..20).chain(50..60) {
            let found = |value: Option<&[u8]>| Ok(value == Some(&SECRETS[..]));
            assert!(v.store.get_with_shared(enc, &item(i), found).unwrap());
        }
        v.set_cache_limit(100);
    });
}

/// Not only the values: the keys have inode numbers, places and hashes of names.
#[test]
fn keys_and_pointers_of_a_node_are_wiped() {
    only_clear_memory();
    let number = u64::from_le_bytes(SECRET);
    let mut ptr = TreePtr::open(number, 9, 0, NODE_ENCRYPTED);
    ptr.tag = SECRETS[..16].try_into().unwrap();
    let key = Key::new(number, T_XATTR, number);
    for tree in [TreeSort::Encrypted, TreeSort::Tags] {
        for body in [
            Body::Leaf(alloc::vec![(key, SECRETS.to_vec()); 3]),
            Body::Internal(alloc::vec![(key, ptr); 3]),
        ] {
            let mut n = Node::new_leaf(7, key, Some(key));
            (n.sort, n.body) = (tree, body);
            leaves_nothing(&SECRET, || {
                let shared = NodeArc::try_new(n).unwrap();
                let copy = shared.try_clone().unwrap();
                drop(shared.clone());
                drop(shared);
                drop(copy);
            });
        }
    }
}

#[test]
fn transactions_that_end_leave_nothing_in_memory() {
    let (mut v, enc, key) = unlocked(0x42);
    v.store.begin().unwrap();
    put(&mut v, enc, 0, 30);
    v.store.commit((2000, 0)).unwrap();
    // One call of a batch: kept, and undone.
    for undo in [false, true] {
        leaves_nothing(&SECRET, || {
            v.store.begin().unwrap();
            v.store.savepoint().unwrap();
            put(&mut v, enc, 3, 3);
            v.store.release_savepoint();
            let sp = v.store.savepoint().unwrap();
            put(&mut v, enc, 4, 1);
            assert!(v.store.delete(enc, &item(5)).unwrap());
            put(&mut v, enc, 6, 30);
            if undo {
                v.store.rollback(sp);
            } else {
                v.store.release_savepoint();
            }
            v.store.abort();
        });
    }
    // An open transaction when the subvolume is locked for a repair.
    leaves_nothing(&SECRET, || {
        v.store.begin().unwrap();
        put(&mut v, enc, 3, 3);
        let keys = v.store.park_root(enc).unwrap();
        assert!(!v.store.in_txn());
        v.store.register_crypt_keys(enc, keys);
        v.store.begin().unwrap();
        put(&mut v, enc, 3, 3);
        v.crypt_lock(enc).unwrap();
        v.crypt_unlock(enc, &key).unwrap();
        v.store.begin().unwrap();
        put(&mut v, enc, 3, 3);
        drop(v);
    });
}

#[test]
fn small_files_links_and_attributes_leave_nothing_in_memory() {
    let (mut v, _, _) = unlocked(0x43);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    leaves_nothing(&SECRET, || {
        v.write_at(f, 0, &SECRETS[..80]).unwrap();
        v.write_at(f, 80, &SECRETS).unwrap();
        v.truncate(f, 300).unwrap();
        v.truncate(f, 700).unwrap();
        v.write_at(f, 5000, b"no longer in the item").unwrap();
        v.symlink(root, b"link", &SECRETS).unwrap();
        for i in 0..8 {
            let name = [b'a' + i];
            v.set_xattr(f, &name, &SECRETS, 0).unwrap();
            v.set_xattr(f, &name, &SECRETS[..200], 0).unwrap();
        }
        v.remove_xattr(f, b"b").unwrap();
    });
    // (A buffer that is given to the caller is the caller's.)
    assert_eq!(v.get_xattr(f, b"a").unwrap(), SECRETS[..200]);
}

/// A volume with an empty file, and a compressed one that has only secrets.
fn compressed(seed: u8) -> (Volume<MemoryDisk>, InodeRef, InodeRef, Vec<u8>) {
    only_clear_memory();
    let lz4 = WITH_LZ4 | WITH_INLINE;
    let mut v = vol_features(4096, 1024, lz4);
    let (enc, key) = create_enc_root_flags(&mut v, b"memory", seed, seed, CRYPT_FLAG_LZ4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let c = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(c, true).unwrap();
    let all = SECRETS.repeat(160);
    v.write_at(c, 0, &all).unwrap();
    (v, f, c, all)
}

#[test]
fn file_data_leaves_nothing_in_memory() {
    let (mut v, f, c, _all) = compressed(0x44);
    leaves_nothing(&SECRET, || {
        for i in 0..160 {
            v.write_at(f, i * 400, &SECRETS).unwrap();
        }
    });
    leaves_nothing(&SECRET, || {
        assert_eq!(v.check().problems, [""; 0]);
        let mut some = [0; 100];
        v.read_at(c, 5000, &mut some).unwrap();
        v.read_at(f, 5000, &mut some).unwrap();
        drop(v);
    });
}

#[test]
fn a_write_that_fails_leaves_nothing_in_the_io_block() {
    let (mut v, _, c, all) = compressed(0x45);
    let ext = v.store.get(CUR_SUBVOL, &Key::new(c.ino, T_EXTENT_DATA, 0));
    let ext = FileExtent::decode(&ext.unwrap().unwrap()).unwrap();
    assert_ne!(ext.compression, 0);
    v.sync().unwrap();
    let dev = &mut v.store.dev;
    dev.write_block(ext.disk_start, &[0; BLOCK]).unwrap();
    // The first block is new; the second has to be read, and is damaged.
    let r = v.write_at(c, 0, &all[..BLOCK + 100]);
    assert_eq!(r, Err(NxfsError::Corrupted));
    let block = v.io_block.get_mut().as_ref().unwrap();
    assert!(!block.windows(SECRET.len()).any(|w| *w == SECRET));
}

#[test]
fn shrink_cache_wipes_evicted_encrypted_nodes() {
    let (mut v, enc, _) = unlocked(0x46);
    v.store.begin().unwrap();
    put(&mut v, enc, 0, 60);
    v.store.commit((2000, 0)).unwrap();
    let cached = v.cache_nodes();
    assert!(cached > 0, "expected cached encrypted nodes");
    leaves_nothing(&SECRET, || {
        let freed = v.shrink_cache(usize::MAX);
        assert_eq!(freed, cached);
        assert_eq!(v.cache_nodes(), 0);
    });
}
