// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults of the engine that reviews found.

use crate::engine::fs::{Class, Cost};
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::{create_enc_root, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::send::{
    FLAG_FINAL, ReceiveOptions, Record, SendOptions, StreamReader, StreamWriter, TEST_RECEIVE_STEPS,
};
use crate::error::NxfsError;

const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;

fn batched() -> Durability {
    Durability::Batched {
        max_dirty_nodes: 1000,
    }
}

/// A group whose function says ok although one of its calls failed half way: the
/// group is undone, and the calls of the batch before it stay.
#[test]
fn a_group_that_hides_a_failed_change_is_undone() {
    for mode in [Durability::PerCall, batched()] {
        let mut v = vol(4096, 1024);
        v.set_durability(mode).unwrap();
        let root = v.root().unwrap();
        v.create(root, b"before", 0o644).unwrap();
        let r = v.grouped(Class::Adding, Cost::CREATE.times(3), |v| {
            v.create(root, b"in", 0o644)?;
            // No node takes an item of this size.
            let key = Key::new(1 << 40, T_XATTR, 0);
            assert!(
                v.store
                    .insert(v.store.selected(), key, &[0; BLOCK])
                    .is_err()
            );
            Ok(())
        });
        assert_eq!(r, Err(NxfsError::Invalid), "{mode:?}");
        v.create(root, b"after", 0o644).unwrap();
        v.sync().unwrap();
        let mut v = Volume::mount(v.into_dev(), false, (2000, 0)).unwrap();
        let root = v.root().unwrap();
        assert!(v.lookup(root, b"before").is_ok());
        assert!(v.lookup(root, b"after").is_ok());
        assert_eq!(v.lookup(root, b"in"), Err(NxfsError::NotFound));
        clean(&mut v);
    }
}

/// A group in a group is a part of it, and nothing commits half of one.
#[test]
fn a_group_in_a_group_is_undone_with_it() {
    for mode in [Durability::PerCall, batched()] {
        let mut v = vol(4096, 1024);
        v.set_durability(mode).unwrap();
        let root = v.root().unwrap();
        v.create(root, b"before", 0o644).unwrap();
        let r: Result<()> = v.grouped(Class::Adding, Cost::CREATE.times(3), |v| {
            v.create(root, b"a", 0o644)?;
            v.grouped(Class::Adding, Cost::CREATE.times(3), |v| {
                v.create(root, b"b", 0o644)
            })?;
            v.create(root, b"c", 0o644)?;
            assert_eq!(v.sync(), Err(NxfsError::Invalid));
            assert_eq!(v.commit_batch(), Err(NxfsError::Invalid));
            Err(NxfsError::Exist)
        });
        assert_eq!(r, Err(NxfsError::Exist), "{mode:?}");
        v.sync().unwrap();
        for name in [b"a", b"b", b"c"] {
            assert_eq!(v.lookup(root, name), Err(NxfsError::NotFound), "{mode:?}");
        }
        assert!(v.lookup(root, b"before").is_ok());
        clean(&mut v);
    }
}

/// The change counter of an inode stops before the value that no reader takes.
#[test]
fn the_change_counter_does_not_make_an_inode_unreadable() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut i = v.inode(f.ino).unwrap();
    i.change_seq = u64::MAX - 3;
    v.txn_now(Class::Adding, |v| v.put_inode(f.ino, &mut i))
        .unwrap();
    for mode in [0o600, 0o640, 0o644, 0o600] {
        v.setattr(f, Some(mode), None, None, None, None).unwrap();
        assert_eq!(v.getattr(f).unwrap().mode & 0o777, mode);
    }
    clean(&mut v);
}

/// A plain snapshot is sent as what it is, whatever subvolume is selected: with
/// an encrypted one its compressed data and long attributes were taken for
/// encrypted.
#[test]
fn a_plain_snapshot_is_sent_while_an_encrypted_subvolume_is_selected() {
    let mut v = vol_features(8192, 1024, WITH_INLINE | WITH_LZ4);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    v.write_at(f, 0, &vec![7u8; 100_000]).unwrap();
    v.set_xattr(f, b"user.long", &[9u8; 5000], 0).unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    v.write_at(f, 50_000, &vec![8u8; 30_000]).unwrap();
    let later = v.snapshot(b"later", true).unwrap();
    let send = |v: &mut Volume<_>, id, from| {
        let mut out: Vec<u8> = Vec::new();
        v.send(id, from, &SendOptions::new(), &mut out)
            .map(|()| out)
    };
    let want = [
        send(&mut v, snap, None).unwrap(),
        send(&mut v, later, Some(snap)).unwrap(),
    ];
    let (enc, key) = create_enc_root(&mut v, b"secret", 0x51, 3);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert!(send(&mut v, snap, None) == Ok(want[0].clone()), "full");
    assert!(
        send(&mut v, later, Some(snap)) == Ok(want[1].clone()),
        "changes only"
    );
    // And the selection is as it was.
    let root = v.root().unwrap();
    assert_eq!(v.lookup(root, b"f"), Err(NxfsError::NotFound));
}

/// `stream` with all holes that follow each other as one.
fn with_one_hole(stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut w = StreamWriter::new(&mut out, false);
    let mut from = stream;
    let mut r = StreamReader::new(&mut from);
    let mut hole: Option<(u64, u64, u64)> = None;
    let mut merged = 0;
    while let Some((rec, flags)) = r.next_record_with_flags().unwrap() {
        if let Record::Hole {
            ino,
            offset,
            length,
        } = rec
        {
            merged += 1;
            let first = hole.map_or(offset, |h| h.1);
            hole = Some((ino, first, offset + length));
            continue;
        }
        if let Some((ino, offset, end)) = hole.take() {
            let length = end - offset;
            w.write_record(&Record::Hole {
                ino,
                offset,
                length,
            })
            .unwrap();
        }
        match rec {
            Record::End(_) => break,
            Record::Inode(i) if flags & FLAG_FINAL != 0 => w.write_inode_final(&i).unwrap(),
            rec => w.write_record(&rec).unwrap(),
        }
    }
    w.finish().unwrap();
    assert!(merged > 100, "{merged} holes");
    out
}

/// A received hole over many extents takes several transactions, and is whole.
#[test]
fn a_received_hole_over_many_extents_is_made_in_steps() {
    let mut src = vol(8192, 1024);
    let root = src.root().unwrap();
    let f = src.create(root, b"f", 0o644).unwrap();
    // Every second block, so that each is an extent of its own.
    for i in 0..120u64 {
        src.write_at(f, i * 8192, &[i as u8 + 1; BLOCK]).unwrap();
    }
    let a = src.snapshot(b"a", true).unwrap();
    src.fallocate(f, PUNCH, 5000, 900_000).unwrap();
    let b = src.snapshot(b"b", true).unwrap();
    let mut streams = [Vec::new(), Vec::new()];
    let opts = SendOptions::new();
    src.send(a, None, &opts, &mut streams[0]).unwrap();
    src.send(b, Some(a), &opts, &mut streams[1]).unwrap();
    let mut want = vec![0u8; 120 * 8192];
    let n = src.read_at(f, 0, &mut want).unwrap();
    // `send` writes a hole for each extent. Another writer need not, and here the
    // file can be in more pieces than there.
    streams[1] = with_one_hole(&streams[1]);
    let mut dst = vol(8192, 1024);
    dst.set_reclaim_items_per_txn(5).unwrap();
    let mut id = 0;
    let mut steps = 0;
    for (s, name) in streams.iter().zip(["a", "b"]) {
        let opts = ReceiveOptions::new().with_name(name.as_bytes().to_vec());
        TEST_RECEIVE_STEPS.set(0);
        id = dst.receive(&mut &s[..], &opts).unwrap();
        steps = TEST_RECEIVE_STEPS.get();
    }
    // The hole is over some 110 extents, 5 at a time.
    assert!(steps >= 20, "{steps} steps");
    dst.select_subvol(id).unwrap();
    let root = dst.root().unwrap();
    let f = dst.lookup(root, b"f").unwrap();
    let mut have = vec![0u8; 120 * 8192];
    assert_eq!(dst.read_at(f, 0, &mut have), Ok(n));
    assert!(have == want, "contents");
    clean(&mut dst);
}

/// A changed attribute filter ends with the call that set it, not before.
#[test]
fn a_filter_in_a_filter_gives_the_outer_one_back() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o6755).unwrap();
    let outer = Strip {
        mode: 0o6000,
        ..Strip::default()
    };
    v.with_strip(outer, |v| {
        v.with_strip(Strip::default(), |v| v.getattr(f)).unwrap();
        v.write_at(f, 0, b"x").unwrap();
    });
    assert_eq!(v.getattr(f).unwrap().mode & 0o7777, 0o755);
    v.setattr(f, Some(0o6755), None, None, None, None).unwrap();
    v.write_at(f, 0, b"y").unwrap();
    assert_eq!(v.getattr(f).unwrap().mode & 0o7777, 0o6755);
}

/// A receive that runs out of space leaves a good volume, however far it came.
#[test]
fn a_receive_without_space_leaves_no_damage() {
    let mut src = vol(8192, 1024);
    let root = src.root().unwrap();
    let mut chain = Vec::new();
    let mut last = None;
    for round in 0..3u8 {
        for i in 0..6 {
            let name = format!("f{i}");
            let _ = src.unlink(root, name.as_bytes());
            let f = src.create(root, name.as_bytes(), 0o644).unwrap();
            src.write_at(f, 0, &vec![round * 10 + i + 1; 200_000])
                .unwrap();
        }
        let id = src.snapshot(format!("s{round}").as_bytes(), true).unwrap();
        let mut out = Vec::new();
        src.send(id, last, &SendOptions::new(), &mut out).unwrap();
        chain.push(out);
        last = Some(id);
    }
    // Smaller and smaller, until it cannot fit at all: never half a volume.
    let mut fits = Vec::new();
    for blocks in (1024..2400).step_by(16) {
        let mut dst = vol(blocks, 1024);
        let mut done = 0;
        for (i, s) in chain.iter().enumerate() {
            let opts = ReceiveOptions::new().with_name(format!("r{i}").into_bytes());
            match dst.receive(&mut &s[..], &opts) {
                Ok(_) => done += 1,
                Err(NxfsError::NoSpace) => break,
                Err(e) => panic!("{blocks} blocks, stream {i}: {e:?}"),
            }
        }
        dst.sync().unwrap();
        clean(&mut dst);
        if done == chain.len() {
            fits.push(blocks);
        }
    }
    assert!(fits.len() > 20 && fits[0] > 1024, "{fits:?}");
}

/// A name that leads to an inode without links, or to none: the stream would have
/// the name and not the file, and nobody could receive it.
#[test]
fn a_backup_that_nobody_can_receive_is_an_error() {
    for missing in [false, true] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        v.create(root, b"good", 0o644).unwrap();
        let first = v.snapshot(b"first", true).unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, b"data").unwrap();
        // A deleted file that is still open has no name: no fault.
        let open = v.create(root, b"open", 0o644).unwrap();
        v.open(open).unwrap();
        v.unlink(root, b"open").unwrap();
        let ok = v.snapshot(b"ok", true).unwrap();
        let tree = v.store.selected();
        v.txn_now(Class::Adding, |v| {
            let mut i = v.inode(f.ino)?;
            i.nlink = 0;
            if missing {
                v.store
                    .delete(tree, &Key::new(f.ino, T_INODE, 0))
                    .map(|_| ())
            } else {
                v.put_inode(f.ino, &mut i)
            }
        })
        .unwrap();
        let bad = v.snapshot(b"bad", true).unwrap();
        let mut send = |id, from| {
            let mut out: Vec<u8> = Vec::new();
            v.send(id, from, &SendOptions::new(), &mut out)
                .map(|()| out)
        };
        for from in [None, Some(first)] {
            assert!(send(ok, from).is_ok());
            let r = send(bad, from).map(|s| s.len());
            assert_eq!(r, Err(NxfsError::Corrupted), "missing {missing}, {from:?}");
        }
        let mut dst = vol(4096, 1024);
        let whole = send(ok, None).unwrap();
        dst.receive(&mut &whole[..], &ReceiveOptions::new())
            .unwrap();
        clean(&mut dst);
    }
}

/// A file that is deleted and still open in the parent snapshot, and has its name in the
/// snapshot that is sent: the receiver does not have it, so it needs all of it.
#[test]
fn a_file_that_the_parent_has_as_an_orphan_is_sent_whole() {
    for dir in [false, true] {
        let mut v = vol(8192, 1024);
        v.reclaim_on_request = true;
        let top = v.store.selected();
        let root = v.root().unwrap();
        let f = if dir {
            v.mkdir(root, b"f", 0o755).unwrap()
        } else {
            let f = v.create(root, b"f", 0o644).unwrap();
            v.write_at(f, 0, &[7; 9000]).unwrap();
            f
        };
        v.set_xattr(f, b"user.same", b"both have it", 0).unwrap();
        v.set_xattr(f, b"security.capability", &[4; 20], 0).unwrap();
        let before = v.snapshot(b"before", true).unwrap();
        // (It stays for a while: `reclaim_on_request`.)
        if dir {
            v.rmdir(root, b"f").unwrap();
        } else {
            v.unlink(root, b"f").unwrap();
        }
        let after = v.snapshot(b"after", true).unwrap();
        v.select_subvol(before).unwrap();
        let clone = v.snapshot(b"clone", false).unwrap();
        v.select_subvol(clone).unwrap();
        let next = v.snapshot(b"next", true).unwrap();
        v.select_subvol(top).unwrap();
        let mut dst = vol(8192, 1024);
        let mut id = 0;
        for (snap, from) in [(after, None), (next, Some(after))] {
            let mut out: Vec<u8> = Vec::new();
            v.send(snap, from, &SendOptions::new(), &mut out).unwrap();
            let opts = ReceiveOptions::new().with_name(format!("r{snap}").into_bytes());
            id = dst.receive(&mut &out[..], &opts).unwrap();
        }
        dst.select_subvol(id).unwrap();
        let root = dst.root().unwrap();
        let f = dst.lookup(root, b"f").unwrap();
        let names = [&b"user.same"[..], b"security.capability"];
        for (name, want) in names.into_iter().zip([&b"both have it"[..], &[4; 20]]) {
            let have = dst.get_xattr(f, name);
            assert_eq!(have.as_deref(), Ok(want), "dir {dir}, {name:?}");
        }
        clean(&mut dst);
    }
}

/// A hole in the last block of a file of the largest size.
#[test]
fn a_hole_at_the_largest_offset_can_be_received() {
    let mut src = vol(4096, 1024);
    let root = src.root().unwrap();
    let f = src.create(root, b"f", 0o644).unwrap();
    let last = (i64::MAX as u64) / BLOCK as u64 * BLOCK as u64;
    src.write_at(f, last, b"at the end").unwrap();
    src.truncate(f, i64::MAX as u64).unwrap();
    let a = src.snapshot(b"a", true).unwrap();
    src.truncate(f, last).unwrap();
    src.truncate(f, i64::MAX as u64).unwrap();
    let b = src.snapshot(b"b", true).unwrap();
    let mut dst = vol(4096, 1024);
    let mut id = 0;
    for (snap, from) in [(a, None), (b, Some(a))] {
        let mut out: Vec<u8> = Vec::new();
        src.send(snap, from, &SendOptions::new(), &mut out).unwrap();
        let opts = ReceiveOptions::new().with_name(format!("r{snap}").into_bytes());
        id = dst.receive(&mut &out[..], &opts).unwrap();
    }
    dst.select_subvol(id).unwrap();
    let root = dst.root().unwrap();
    let f = dst.lookup(root, b"f").unwrap();
    assert_eq!(dst.getattr(f).unwrap().size, i64::MAX as u64);
    let mut have = [1u8; 100];
    assert_eq!(dst.read_at(f, last, &mut have), Ok(100));
    assert_eq!(have, [0; 100]);
    clean(&mut dst);
}

/// A symlink that is being reclaimed has no target any more: no damage.
#[test]
fn a_symlink_that_is_being_reclaimed_is_no_damage() {
    let mut v = vol(4096, 1024);
    v.reclaim_on_request = true;
    let root = v.root().unwrap();
    for i in 0..100 {
        v.symlink(root, format!("l{i}").as_bytes(), &[b'x'; 300])
            .unwrap();
    }
    for i in 0..100 {
        v.unlink(root, format!("l{i}").as_bytes()).unwrap();
    }
    v.sync().unwrap();
    for _ in 0..400 {
        v.reclaim(1).unwrap();
        clean(&mut v);
    }
}

/// A call that makes a file longer over a long truncate tail does not free all of it
/// in its own transaction: on a nearly full volume that took the batch's last room.
#[test]
fn a_long_truncate_tail_is_freed_in_steps() {
    const LEN: u64 = 6000;
    let end = LEN * BLOCK as u64;
    type Call = fn(&mut Volume<crate::storage::MemoryDisk>, InodeRef, InodeRef, u64) -> Result<()>;
    let calls: [(&str, Call); 5] = [
        ("truncate", |v, f, _, end| v.truncate(f, end)),
        ("write", |v, f, _, end| v.write_at(f, end, b"x").map(|_| ())),
        ("fallocate", |v, f, _, end| {
            v.fallocate(f, 0, end - 4096, 4096)
        }),
        ("zero", |v, f, _, end| {
            v.fallocate(f, FALLOC_ZERO_RANGE, end - 4096, 4096)
        }),
        ("clone", |v, f, g, end| {
            v.clone_range(g, 0, f, end - 4096, 4096).map(|_| ())
        }),
    ];
    for (name, call) in calls {
        let mut v = vol(16384, 1024);
        v.reclaim_on_request = true;
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 100_000,
        })
        .unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        v.write_at(g, 0, &[5; BLOCK]).unwrap();
        for b in (0..LEN).step_by(2) {
            v.write_at(f, b * BLOCK as u64, &[b as u8 | 1; BLOCK])
                .unwrap();
        }
        v.sync().unwrap();
        v.truncate(f, 0).unwrap();
        v.sync().unwrap();
        let before = v.store.generation();
        call(&mut v, f, g, end).unwrap();
        // 3000 extents, 64 in one step.
        let steps = v.store.generation() - before;
        assert!(steps >= 40, "{name}: {steps} steps");
        let mut have = vec![1u8; 64 * BLOCK];
        for at in [0, end / 2, end - 65 * BLOCK as u64] {
            v.read_at(f, at, &mut have).unwrap();
            assert!(have.iter().all(|&x| x == 0), "{name}: old data at {at}");
        }
        v.sync().unwrap();
        clean(&mut v);
    }
}

/// Space that `fallocate` has given is there on a full volume, too.
#[test]
fn preallocated_space_can_be_written_on_a_full_volume() {
    for mode in [Durability::PerCall, batched()] {
        // (On a small one the trees could need more than is left for that.)
        let mut v = vol(32_768, 1024);
        v.set_durability(mode).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.fallocate(f, 0, 0, 1 << 20).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        let mut at = 0;
        for len in [1 << 20, 1 << 14, BLOCK] {
            while let Ok(n) = v.write_at(g, at, &vec![3; len]) {
                at += n as u64;
            }
        }
        let mut n = 0;
        while v
            .create(root, format!("empty{n}").as_bytes(), 0o644)
            .is_ok()
        {
            n += 1;
        }
        v.sync().unwrap();
        // Every second block, so that each write makes a new extent.
        let mut want = vec![0u8; 1 << 20];
        for b in (0..256).step_by(2) {
            let data = [b as u8 | 1; BLOCK];
            v.write_at(f, b * BLOCK as u64, &data)
                .unwrap_or_else(|e| panic!("{mode:?}: block {b}, {n} files: {e:?}"));
            want[b as usize * BLOCK..][..BLOCK].copy_from_slice(&data);
        }
        v.sync().unwrap();
        let mut have = vec![1u8; 1 << 20];
        v.read_at(f, 0, &mut have).unwrap();
        assert!(have == want);
        // And things can still be deleted.
        v.unlink(root, b"g").unwrap();
        v.sync().unwrap();
        clean(&mut v);
    }
}
