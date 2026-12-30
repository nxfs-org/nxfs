// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults of the file layer that the review of 25 December 2026 found.

use crate::engine::fs::{Class, Cost};
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::create_enc_root;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool::Pool;
use super::pool_test_help::*;
use super::send::{ReceiveOptions, Record, SendOptions, StreamReader, StreamWriter};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const BS: u64 = BLOCK as u64;

/// `n` single blocks with holes between them.
fn scattered(v: &mut Volume<MemoryDisk>, f: InodeRef, n: u64) {
    for b in 0..n {
        v.write_at(f, b * 2 * BS, &[b as u8 | 1; BLOCK]).unwrap();
    }
}

/// A deleted file that is still open is cut short and then made longer. The rest
/// of its old extents was skipped as the work of its reclamation, and the call
/// waited for it for ever.
#[test]
fn a_deleted_open_file_can_be_cut_and_grow_again() {
    type Call = fn(&mut Volume<MemoryDisk>, InodeRef, InodeRef);
    let calls: [(&str, Call); 4] = [
        ("truncate", |v, f, _| v.truncate(f, 400 * BS).unwrap()),
        ("write", |v, f, _| {
            v.write_at(f, 400 * BS, b"x").unwrap();
        }),
        ("zero", |v, f, _| {
            v.fallocate(f, FALLOC_ZERO_RANGE, 0, 400 * BS).unwrap()
        }),
        ("clone", |v, f, g| {
            v.clone_range(g, 0, f, 399 * BS, BS).unwrap();
        }),
    ];
    for (name, call) in calls {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        v.write_at(g, 0, &[5; BLOCK]).unwrap();
        v.sync().unwrap();
        let empty = v.statfs().1;
        let f = v.create(root, b"f", 0o644).unwrap();
        scattered(&mut v, f, 200);
        v.open(f).unwrap();
        v.unlink(root, b"f").unwrap();
        v.truncate(f, 0).unwrap();
        call(&mut v, f, g);
        let mut have = vec![1; 300 * BLOCK];
        v.read_at(f, 0, &mut have).unwrap();
        assert!(have.iter().all(|&x| x == 0), "{name}: old data");
        v.release(f).unwrap();
        v.reclaim(u64::MAX).unwrap();
        assert!(!v.reclaim_pending().unwrap(), "{name}");
        assert!(v.statfs().1 <= empty + 4, "{name}: space is lost");
        clean(&mut v);
    }
}

/// Zeros are not written where zeros are.
#[test]
fn a_punch_in_a_hole_takes_no_space() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.truncate(f, 1000 * BS).unwrap();
    v.fallocate(f, 0, 500 * BS, 10 * BS).unwrap();
    v.write_at(f, 700 * BS, &[3; BLOCK]).unwrap();
    let before = v.getattr(f).unwrap().blocks;
    let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    for b in [0, 1, 501, 505, 900] {
        v.fallocate(f, punch, b * BS + 100, 100).unwrap();
        v.fallocate(f, punch, b * BS + 4000, 200).unwrap();
    }
    assert_eq!(v.getattr(f).unwrap().blocks, before);
    // In data they are.
    v.fallocate(f, punch, 700 * BS + 100, 100).unwrap();
    let mut have = [0; BLOCK];
    v.read_at(f, 700 * BS, &mut have).unwrap();
    assert!(have[100..200].iter().all(|&x| x == 0));
    assert!(have[..100].iter().chain(&have[200..]).all(|&x| x == 3));
    clean(&mut v);
}

/// Blocks that a truncate has left behind the end are no reserved space.
#[test]
fn a_cut_off_reservation_does_not_count() {
    let mut v = vol(8192, 1024);
    v.reclaim_on_request = true;
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    scattered(&mut v, f, 100);
    v.fallocate(f, 0, 300 * BS, 50 * BS).unwrap();
    assert_eq!(v.test_prealloc_blocks(f, 290, 360), 50);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    v.truncate(f, 0).unwrap();
    assert_eq!(v.test_prealloc_blocks(f, 290, 360), 0);
    v.sync().unwrap();
    clean(&mut v);
}

/// A clone that stays inside the last block of a file leaves the rest of a long
/// truncate for later, as a write there does.
#[test]
fn a_clone_in_the_last_block_does_not_free_a_long_tail() {
    let mut v = vol(8192, 1024);
    v.reclaim_on_request = true;
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &[5; BLOCK]).unwrap();
    scattered(&mut v, f, 400);
    v.truncate(f, 100).unwrap();
    let left = v.getattr(f).unwrap().blocks;
    assert!(left > 200, "{left}");
    v.clone_range(g, 0, f, 0, 500).unwrap();
    assert!(v.getattr(f).unwrap().blocks >= left - 1);
    let mut have = [0; BLOCK];
    assert_eq!(v.read_at(f, 0, &mut have).unwrap(), 500);
    assert!(have[..500].iter().all(|&x| x == 5));
    v.truncate(f, 700 * BS).unwrap();
    let mut have = vec![1; 600 * BLOCK];
    v.read_at(f, BS, &mut have).unwrap();
    assert!(have.iter().all(|&x| x == 0), "old data");
    v.sync().unwrap();
    v.reclaim(u64::MAX).unwrap();
    clean(&mut v);
}

/// A snapshot that is being sent does not change, whatever else is reclaimed.
#[test]
fn reclaiming_does_not_touch_a_snapshot_that_is_sent() {
    let mut v = vol(8192, 1024);
    v.reclaim_on_request = true;
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    scattered(&mut v, f, 300);
    v.truncate(f, 0).unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    v.pin_subvol(snap);
    let was = v.store.root_of(snap).unwrap();
    while v.reclaim_pending().unwrap() {
        v.reclaim(1).unwrap();
    }
    assert_eq!(v.store.root_of(snap).unwrap(), was);
    v.unpin_subvol(snap);
    assert!(v.reclaim_pending().unwrap());
    v.reclaim(u64::MAX).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    let mut out: Vec<u8> = Vec::new();
    v.send(snap, None, &SendOptions::new(), &mut out).unwrap();
    clean(&mut v);
}

/// A plain subvolume is deleted by its own rules, also while an encrypted one is
/// selected.
#[test]
fn a_plain_subvolume_is_dropped_beside_a_selected_encrypted_one() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    scattered(&mut v, f, 200);
    v.set_xattr(f, b"user.long", &[9; 5000], 0).unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    v.unlink(root, b"f").unwrap();
    let (enc, key) = create_enc_root(&mut v, b"secret", 0x51, 3);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let r = v.root().unwrap();
    let s = v.create(r, b"s", 0o644).unwrap();
    v.write_at(s, 0, &[8; 5 * BLOCK]).unwrap();
    v.sync().unwrap();
    super::store::Store::<MemoryDisk>::test_reset_tag_removals();
    v.delete_subvol(snap).unwrap();
    assert_eq!(super::store::Store::<MemoryDisk>::test_tag_removals(), 0);
    assert_eq!(v.store.selected(), enc);
    let mut have = [0; BLOCK];
    v.read_at(s, 4 * BS, &mut have).unwrap();
    assert_eq!(have, [8; BLOCK]);
    clean(&mut v);
}

/// What is wrong with a file is said, also on a full volume.
#[test]
fn truncate_of_a_deleted_file_is_not_a_lack_of_space() {
    let mut v = vol(1024, 1024);
    let root = v.root().unwrap();
    let old = v.create(root, b"old", 0o644).unwrap();
    v.unlink(root, b"old").unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut at = 0;
    while v.write_at(f, at, &[7; BLOCK]).is_ok() {
        at += BS;
    }
    // No room for new names either.
    let mut n = 0;
    while v.create(root, format!("n{n}").as_bytes(), 0o644).is_ok() {
        n += 1;
    }
    let e = v.truncate(old, 10).unwrap_err();
    assert!(e != NxfsError::NoSpace, "{e:?}");
}

/// Cutting at a block boundary writes no data. On a RAID-Z pool, whose data part
/// has no reserve, it was refused when that part was full: there was no way to
/// make a file shorter.
#[test]
fn a_full_raidz_pool_takes_cuts_and_holes() {
    let mut v = new_pool(3, PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut at = 0;
    for len in [64 * BLOCK, BLOCK] {
        while let Ok(n) = v.write_at(f, at, &vec![7; len]) {
            at += n as u64;
        }
    }
    v.sync().unwrap();
    let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    v.fallocate(f, punch, 0, 128 * BS).unwrap();
    clean(&mut v);
    while v.write_at(f, at, &[7; BLOCK]).is_ok() {
        at += BS;
    }
    v.truncate(f, 0).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert_eq!(v.getattr(f).unwrap().blocks, 0);
    clean(&mut v);
}

/// A pool that makes its chunks when they are needed has room for a snapshot as
/// long as the devices have room.
#[test]
fn a_snapshot_gets_a_new_chunk() {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    assert!(v.store.growable() > 0);
    let chunks = |v: &Volume<Pool<MemoryDisk>>| v.store.dev.chunks.len();
    let had = chunks(&v);
    let root = v.root().unwrap();
    // Fill what is there, and stop before a call makes a chunk.
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut at = 0;
    let next = Cost::items(4, 3) + Cost::write(1, 5, 5) + Cost::SNAPSHOT;
    while v.store.has_room_with_chunk(Class::Adding, &next) {
        v.write_at(f, at, &[7; BLOCK]).unwrap();
        v.sync().unwrap();
        at += BS;
    }
    while v.store.has_room_with_chunk(Class::Adding, &Cost::CREATE) {
        v.create(root, alloc::format!("n{at}").as_bytes(), 0o644)
            .unwrap();
        v.sync().unwrap();
        at += 1;
    }
    assert_eq!(chunks(&v), had);
    // (A snapshot can cost less than a file: the first ones may still fit.)
    let mut ids = Vec::new();
    while chunks(&v) == had {
        assert!(ids.len() < 500);
        let name = alloc::format!("s{}", ids.len());
        ids.push(v.snapshot(name.as_bytes(), true).unwrap());
    }
    for id in ids {
        v.delete_subvol(id).unwrap();
    }
    clean(&mut v);
}

/// A received hole over many extents is not freed in one transaction.
#[test]
fn a_received_hole_is_committed_in_steps() {
    let mut src = vol(8192, 1024);
    let root = src.root().unwrap();
    let f = src.create(root, b"f", 0o644).unwrap();
    scattered(&mut src, f, 200);
    let one = src.snapshot(b"one", true).unwrap();
    src.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 400 * BS)
        .unwrap();
    let two = src.snapshot(b"two", true).unwrap();
    let mut full: Vec<u8> = Vec::new();
    src.send(one, None, &SendOptions::new(), &mut full).unwrap();
    let mut diff: Vec<u8> = Vec::new();
    src.send(two, Some(one), &SendOptions::new(), &mut diff)
        .unwrap();
    // One record for the whole hole, as another sender may write it: the extents of
    // the receiver need not be those of the sender.
    let mut merged: Vec<u8> = Vec::new();
    let mut from = diff.as_slice();
    let mut reader = StreamReader::new(&mut from);
    let mut writer = StreamWriter::new(&mut merged, false);
    let mut done = false;
    while let Some((record, flags)) = reader.next_record_with_flags().unwrap() {
        match record {
            Record::End(_) => break,
            Record::Hole { ino, .. } if !done => {
                done = true;
                writer
                    .write_record(&Record::Hole {
                        ino,
                        offset: 0,
                        length: 400 * BS,
                    })
                    .unwrap();
            }
            Record::Hole { .. } => {}
            Record::Inode(i) => writer.write_inode_with_flags(&i, flags).unwrap(),
            other => writer.write_record(&other).unwrap(),
        }
    }
    assert!(done);
    writer.finish().unwrap();

    let mut dst = vol(8192, 1024);
    dst.receive(&mut full.as_slice(), &ReceiveOptions::new())
        .unwrap();
    dst.reclaim_items_per_txn = 4;
    let before = dst.store.generation();
    dst.receive(&mut merged.as_slice(), &ReceiveOptions::new())
        .unwrap();
    let commits = dst.store.generation() - before;
    assert!(commits >= 50, "{commits} commits");
    clean(&mut dst);
}
