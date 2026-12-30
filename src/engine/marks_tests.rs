// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Marks of unfinished work, `(0, PENDING, inode)` in the tree of the
//! subvolume that has it, and its flag for them (FORMAT 7.5).

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::repair_lost_tests::{hurt, leaves};
use super::send::{ReceiveOptions, SendOptions};
use crate::format::items::subvol::SUBVOL_WORK;
use crate::storage::MemoryDisk;

const B: u64 = BLOCK as u64;
type Vol = Volume<MemoryDisk>;

/// Work waits for `reclaim`, and one step takes four items.
fn slow_vol() -> Vol {
    let mut v = vol(4096, 1024);
    v.reclaim_items_per_txn = 4;
    v.reclaim_on_request = true;
    v
}

/// A mount that begins no work.
fn mount_lazy(dev: MemoryDisk) -> Vol {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(dev, false, (5000, 0), &opts).unwrap()
}

/// `n` extents of one block, with a hole after each.
fn scattered(v: &mut Vol, name: &[u8], n: u64) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name, 0o644).unwrap();
    for i in 0..n {
        v.write_at(f, 2 * i * B, &[0xee; BLOCK]).unwrap();
    }
    f
}

/// Whether block `b` of a file is preallocated.
fn is_promised(v: &mut Vol, f: InodeRef, b: u64) -> bool {
    let at = Key::new(f.ino, T_EXTENT_DATA, b * B);
    let found = v.store.seek_le(FIRST_SUBVOL, &at).unwrap();
    found.is_some_and(|(k, val)| {
        let e = FileExtent::decode(&val).unwrap();
        k.objectid == f.ino && e.kind == EXT_PREALLOC && b * B < k.offset + e.num_bytes
    })
}

fn flag(v: &mut Vol, sv: u64) -> bool {
    v.subvol_item(sv).unwrap().flags & SUBVOL_WORK != 0
}

/// Change the volume behind its back.
fn raw(v: &mut Vol, change: impl FnOnce(&mut Vol)) {
    v.store.begin().unwrap();
    change(v);
    v.store.commit((2000, 0)).unwrap();
}

fn edit_inode(v: &mut Vol, ino: u64, change: impl FnOnce(&mut InodeItem)) {
    let k = Key::new(ino, T_INODE, 0);
    let old = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let mut i = InodeItem::decode(&old).unwrap();
    change(&mut i);
    v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
}

fn finish(v: &mut Vol) {
    for _ in 0..1000 {
        if !v.reclaim_pending().unwrap() {
            return;
        }
        v.reclaim(1).unwrap();
    }
    panic!("the work never ends");
}

/// The flag is there from the first mark to the last.
#[test]
fn the_flag_goes_with_the_last_mark() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    let a = scattered(&mut v, b"a", 10);
    let b = scattered(&mut v, b"b", 10);
    assert!(!flag(&mut v, FIRST_SUBVOL));
    v.unlink(root, b"a").unwrap();
    v.truncate(b, 0).unwrap();
    assert_eq!(v.store.marks(FIRST_SUBVOL), [a.ino, b.ino]);
    assert!(flag(&mut v, FIRST_SUBVOL));
    clean(&mut v);
    while v.store.marks(FIRST_SUBVOL).len() == 2 {
        v.reclaim(1).unwrap();
        assert!(flag(&mut v, FIRST_SUBVOL));
        clean(&mut v);
    }
    finish(&mut v);
    assert!(v.store.marks(FIRST_SUBVOL).is_empty());
    assert!(!flag(&mut v, FIRST_SUBVOL));
    clean(&mut v);
}

/// Without the flag nobody looks for the marks: the check says so, and repair
/// sets it.
#[test]
fn a_mark_without_the_flag_is_found_and_repaired() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    let a = scattered(&mut v, b"a", 10);
    v.unlink(root, b"a").unwrap();
    raw(&mut v, |v| v.store.work_flag(FIRST_SUBVOL, false).unwrap());
    let mut v = mount_lazy(v.into_dev());
    v.reclaim(100).unwrap();
    assert_eq!(v.store.marks(FIRST_SUBVOL), [a.ino]);
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("its flag is not set")),
        "{:#?}",
        r.problems
    );
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.actions
            .iter()
            .any(|a| a.contains("its flag for unfinished work was wrong")),
        "{log:#?}"
    );
    finish(&mut v);
    assert!(v.store.marks(FIRST_SUBVOL).is_empty());
    clean(&mut v);
}

/// A snapshot has the marks of its original, and finishes the work itself, also
/// if it is read-only. What is left behind the end never shows up.
#[test]
fn a_snapshot_finishes_the_work_it_began_with() {
    for read_only in [false, true] {
        let mut v = slow_vol();
        let free = v.statfs().1;
        let root = v.root().unwrap();
        let open = scattered(&mut v, b"open", 20);
        v.open(open).unwrap();
        v.unlink(root, b"open").unwrap();
        let cut = scattered(&mut v, b"cut", 20);
        v.truncate(cut, 5).unwrap();
        let marks = [open.ino, cut.ino];
        let s = v.snapshot(b"s", read_only).unwrap();
        assert_eq!(v.store.marks(FIRST_SUBVOL), marks);
        assert_eq!(v.store.marks(s), marks);
        assert!(flag(&mut v, s));
        clean(&mut v);
        // The handle keeps the file in the original only.
        for _ in 0..200 {
            v.reclaim(1).unwrap();
        }
        assert_eq!(v.store.marks(FIRST_SUBVOL), [open.ino], "{read_only}");
        assert!(v.store.marks(s).is_empty(), "{read_only}");
        assert!(!flag(&mut v, s));
        clean(&mut v);
        let mut buf = [0; BLOCK];
        assert_eq!(v.read_at(open, 38 * B, &mut buf), Ok(BLOCK));
        assert_eq!(buf, [0xee; BLOCK]);
        assert_eq!(v.read_at_in(s, cut, 0, &mut buf), Ok(5));
        assert_eq!(buf[..5], [0xee; 5]);
        v.release(open).unwrap();
        finish(&mut v);
        clean(&mut v);
        v.delete_subvol(s).unwrap();
        v.unlink(root, b"cut").unwrap();
        finish(&mut v);
        clean(&mut v);
        let left = free.abs_diff(v.statfs().1);
        assert!(left < 16, "{read_only}: {left} blocks are gone");
    }
}

/// A deleted file that is still open is a file like any other: what a truncate
/// has left behind its end never shows up, and what `fallocate` has promised
/// there stays, also when it takes many steps to free what is before it.
#[test]
fn a_deleted_open_file_keeps_its_promised_blocks() {
    for (what, n) in [("few", 3), ("many", 40)] {
        let mut v = slow_vol();
        let root = v.root().unwrap();
        let f = scattered(&mut v, b"f", n);
        v.open(f).unwrap();
        v.unlink(root, b"f").unwrap();
        v.fallocate(f, FALLOC_KEEP_SIZE, 1000 * B, 10 * B).unwrap();
        v.truncate(f, 5).unwrap();
        // (A truncate itself takes all behind the new end, step by step.)
        v.fallocate(f, FALLOC_KEEP_SIZE, 1000 * B, 10 * B).unwrap();
        let promised = |v: &mut Vol| (1000..1010).filter(|&b| is_promised(v, f, b)).count();
        assert_eq!(promised(&mut v), 10, "{what}");
        v.write_at(f, 500 * B, b"x").unwrap();
        assert_eq!(promised(&mut v), 10, "{what}");
        let mut b = vec![0; 500 * BLOCK + 1];
        assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
        assert_eq!(b[..5], [0xee; 5], "{what}");
        assert!(
            b[5..500 * BLOCK].iter().all(|&x| x == 0),
            "{what}: old data"
        );
        clean(&mut v);
        v.release(f).unwrap();
        finish(&mut v);
        clean(&mut v);
    }
}

/// The same with old extents that are still there when the blocks behind them
/// are promised, as a volume can hold them after a power cut in a truncate.
#[test]
fn growing_over_an_old_tail_keeps_the_promise_behind_it() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    let f = scattered(&mut v, b"f", 40);
    v.open(f).unwrap();
    v.fallocate(f, FALLOC_KEEP_SIZE, 1000 * B, 10 * B).unwrap();
    v.unlink(root, b"f").unwrap();
    raw(&mut v, |v| edit_inode(v, f.ino, |i| i.size = BLOCK as u64));
    clean(&mut v);
    v.write_at(f, 500 * B, b"x").unwrap();
    let mut b = vec![0; 500 * BLOCK + 1];
    assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
    assert!(b[BLOCK..500 * BLOCK].iter().all(|&x| x == 0), "old data");
    assert!(is_promised(&mut v, f, 1009));
    clean(&mut v);
    v.release(f).unwrap();
    finish(&mut v);
    clean(&mut v);
}

/// A file with a name whose item says that it has no links, with a mark: repair
/// keeps it, with its data, and frees only what is behind its end.
#[test]
fn repair_keeps_a_named_file_that_is_marked_as_deleted() {
    for tail in [false, true] {
        let mut v = slow_vol();
        let f = scattered(&mut v, b"f", 10);
        raw(&mut v, |v| {
            edit_inode(v, f.ino, |i| {
                i.nlink = 0;
                if tail {
                    i.size = 3 * B;
                }
            });
            v.store.mark_set(FIRST_SUBVOL, f.ino).unwrap();
        });
        let mut v = mount_lazy(v.into_dev());
        assert!(!v.check().ok(), "{tail}");
        v.repair(RepairOptions::default()).unwrap();
        finish(&mut v);
        clean(&mut v);
        let root = v.root().unwrap();
        let f = v.lookup(root, b"f").unwrap();
        let a = v.getattr(f).unwrap();
        let blocks = if tail { 3 } else { 19 };
        assert_eq!((a.nlink, a.size), (1, blocks * B), "{tail}");
        let mut buf = vec![0; a.size as usize];
        v.read_at(f, 0, &mut buf).unwrap();
        for (n, b) in buf.chunks(BLOCK).enumerate() {
            let want = if n % 2 == 0 { 0xee } else { 0 };
            assert!(b.iter().all(|&x| x == want), "{tail}: block {n}");
        }
    }
}

/// Space that `fallocate` has promised behind the end of a file is no unfinished
/// work: repair removes a stray mark, and the space stays.
#[test]
fn repair_keeps_promised_blocks_when_it_removes_a_mark() {
    let mut v = slow_vol();
    let f = scattered(&mut v, b"f", 2);
    v.fallocate(f, FALLOC_KEEP_SIZE, 10 * B, 5 * B).unwrap();
    clean(&mut v);
    raw(&mut v, |v| v.store.mark_set(FIRST_SUBVOL, f.ino).unwrap());
    v.repair(RepairOptions::default()).unwrap();
    assert!(v.store.marks(FIRST_SUBVOL).is_empty());
    assert!(!flag(&mut v, FIRST_SUBVOL));
    assert!(is_promised(&mut v, f, 14));
    clean(&mut v);
}

/// If the marks of one subvolume cannot be read, the others go on, and so does
/// every `sync`.
#[test]
fn unreadable_marks_stop_only_their_own_subvolume() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    // (Two leaves at least, so that the root node stays readable.)
    for i in 0..200u32 {
        let name = alloc::format!("a file with a rather long name, number {i}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    let f = scattered(&mut v, b"f", 10);
    v.unlink(root, b"f").unwrap();
    let s = v.snapshot(b"s", false).unwrap();
    // The clone gets a first leaf of its own.
    v.select_subvol(s).unwrap();
    let sroot = v.root().unwrap();
    v.create(sroot, b"of the clone", 0o644).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert_eq!(v.store.marks(s), [f.ino]);
    let first = leaves(&mut v, s)[0].0;
    assert_ne!(first, leaves(&mut v, FIRST_SUBVOL)[0].0);
    let mut v = hurt(v, &[first]);
    assert_eq!(v.damaged_pending(), 1);
    assert!(v.store.marks(FIRST_SUBVOL).is_empty(), "not reclaimed");
    assert_eq!(v.reclaim_pending(), Ok(false));
    let root = v.root().unwrap();
    for i in 0..5u8 {
        let g = v.create(root, &[b'n', b'0' + i], 0o644).unwrap();
        v.write_at(g, 0, &[i; 9000]).unwrap();
        v.unlink(root, &[b'n', b'0' + i]).unwrap();
        v.sync().unwrap();
    }
    assert!(v.store.marks(FIRST_SUBVOL).is_empty());
}

/// A stream on top of a snapshot that still has unfinished work.
#[test]
fn receive_on_a_base_with_unfinished_work() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    let open = scattered(&mut v, b"open", 20);
    v.open(open).unwrap();
    v.unlink(root, b"open").unwrap();
    let cut = scattered(&mut v, b"cut", 20);
    v.truncate(cut, 5).unwrap();
    let s1 = v.snapshot(b"s1", true).unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, b"new").unwrap();
    v.truncate(cut, 30 * B).unwrap();
    let s2 = v.snapshot(b"s2", true).unwrap();
    let mut stream = Vec::new();
    v.send(s2, Some(s1), &SendOptions::new(), &mut stream)
        .unwrap();
    assert_eq!(v.store.marks(s1), [open.ino, cut.ino]);
    let opts = ReceiveOptions::new().with_name(b"r".to_vec());
    let r = v.receive(&mut &stream[..], &opts).unwrap();
    clean(&mut v);
    v.release(open).unwrap();
    finish(&mut v);
    clean(&mut v);
    v.select_subvol(r).unwrap();
    let root = v.root().unwrap();
    let mut names: Vec<_> = v.readdir(root, 0, 100).unwrap();
    names.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<_> = names.into_iter().map(|e| e.name).collect();
    assert_eq!(names, [b"cut".to_vec(), b"g".to_vec()]);
    let c = v.lookup(root, b"cut").unwrap();
    let mut b = vec![1; 30 * BLOCK];
    assert_eq!(v.read_at(c, 0, &mut b), Ok(b.len()));
    assert_eq!(b[..5], [0xee; 5]);
    assert!(b[5..].iter().all(|&x| x == 0), "old data");
}

/// Put the mark of `ino` into the field of the subvolume, in the place of its
/// item, as a deletion does that may add no item (SPACE 5).
fn to_field(v: &mut Vol, sv: u64, ino: u64) {
    raw(v, |v| {
        assert!(v.store.mark_clear(sv, ino).unwrap());
        assert!(v.store.mark_set_in_field(sv, ino).unwrap());
        // Twice is the same as once.
        assert!(v.store.mark_set_in_field(sv, ino).unwrap());
    });
    assert_eq!(v.store.pending_ino(sv), Ok(ino));
}

/// The field holds one mark, whatever the items hold, and all are done.
#[test]
fn one_mark_can_stand_in_the_field_of_the_subvolume() {
    for first in [true, false] {
        let mut v = slow_vol();
        let free = v.statfs().1;
        let root = v.root().unwrap();
        let a = scattered(&mut v, b"a", 10);
        let b = scattered(&mut v, b"b", 10);
        v.unlink(root, b"a").unwrap();
        v.truncate(b, 0).unwrap();
        let (field, item) = if first { (a, b) } else { (b, a) };
        to_field(&mut v, FIRST_SUBVOL, field.ino);
        assert_eq!(v.store.marks(FIRST_SUBVOL), [a.ino, b.ino]);
        assert!(flag(&mut v, FIRST_SUBVOL));
        clean(&mut v);
        // The place is taken for another one. One that has an item needs none.
        raw(&mut v, |v| {
            assert_eq!(v.store.mark_set_in_field(FIRST_SUBVOL, root.ino), Ok(false));
            assert_eq!(v.store.mark_set_in_field(FIRST_SUBVOL, item.ino), Ok(true));
        });
        assert_eq!(v.store.pending_ino(FIRST_SUBVOL), Ok(field.ino));
        let mut v = mount_lazy(v.into_dev());
        v.reclaim_items_per_txn = 4;
        assert_eq!(v.store.marks(FIRST_SUBVOL), [a.ino, b.ino]);
        while !v.store.marks(FIRST_SUBVOL).is_empty() {
            assert!(flag(&mut v, FIRST_SUBVOL));
            v.reclaim(1).unwrap();
            clean(&mut v);
        }
        assert_eq!(v.store.pending_ino(FIRST_SUBVOL), Ok(0));
        assert!(!flag(&mut v, FIRST_SUBVOL));
        v.unlink(root, b"b").unwrap();
        finish(&mut v);
        clean(&mut v);
        let left = free.abs_diff(v.statfs().1);
        assert!(left < 16, "{first}: {left} blocks are gone");
    }
}

/// A snapshot copies the field with the item it stands in, and so does a stream
/// that is received on top of such a snapshot.
#[test]
fn snapshots_and_received_subvolumes_have_the_mark_in_the_field_too() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    let gone = scattered(&mut v, b"gone", 20);
    v.unlink(root, b"gone").unwrap();
    to_field(&mut v, FIRST_SUBVOL, gone.ino);
    let s1 = v.snapshot(b"s1", true).unwrap();
    assert_eq!(v.store.pending_ino(s1), Ok(gone.ino));
    assert!(flag(&mut v, s1));
    v.create(root, b"g", 0o644).unwrap();
    let s2 = v.snapshot(b"s2", true).unwrap();
    let mut stream = Vec::new();
    v.send(s2, Some(s1), &SendOptions::new(), &mut stream)
        .unwrap();
    assert_eq!(v.store.pending_ino(s1), Ok(gone.ino), "sent too late");
    let opts = ReceiveOptions::new().with_name(b"r".to_vec());
    let r = v.receive(&mut &stream[..], &opts).unwrap();
    clean(&mut v);
    finish(&mut v);
    clean(&mut v);
    for sv in [FIRST_SUBVOL, s1, s2, r] {
        assert!(v.store.marks(sv).is_empty(), "{sv}");
        assert_eq!(v.store.pending_ino(sv), Ok(0), "{sv}");
        assert!(!flag(&mut v, sv), "{sv}");
        let k = Key::new(gone.ino, T_INODE, 0);
        assert_eq!(v.store.get(sv, &k), Ok(None), "{sv}");
    }
}

/// Check and repair look at the field like at the items: a missing flag, an inode
/// that does not exist, one that has nothing to free.
#[test]
fn mistakes_in_the_field_are_found_and_repaired() {
    let mut v = slow_vol();
    let root = v.root().unwrap();
    let a = scattered(&mut v, b"a", 10);
    v.unlink(root, b"a").unwrap();
    to_field(&mut v, FIRST_SUBVOL, a.ino);
    raw(&mut v, |v| v.store.work_flag(FIRST_SUBVOL, false).unwrap());
    assert!(!v.check().ok());
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.actions
            .iter()
            .any(|a| a.contains("its flag for unfinished work was wrong")),
        "{log:#?}"
    );
    finish(&mut v);
    assert_eq!(v.store.pending_ino(FIRST_SUBVOL), Ok(0));
    clean(&mut v);

    let live = scattered(&mut v, b"live", 3);
    for (ino, bad) in [(9999, true), (live.ino, false)] {
        raw(&mut v, |v| {
            assert_eq!(v.store.mark_set_in_field(FIRST_SUBVOL, ino), Ok(true));
        });
        assert_eq!(v.check().ok(), !bad, "{ino}");
        v.repair(RepairOptions::default()).unwrap();
        assert_eq!(v.store.pending_ino(FIRST_SUBVOL), Ok(0), "{ino}");
        assert!(!flag(&mut v, FIRST_SUBVOL), "{ino}");
        clean(&mut v);
    }
    let mut buf = [0; BLOCK];
    assert_eq!(v.read_at(live, 4 * B, &mut buf), Ok(BLOCK));
    assert_eq!(buf, [0xee; BLOCK]);
}
