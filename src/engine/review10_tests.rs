// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Pages that a frontend has accepted on a full volume under a snapshot, names that
//! `repair --salvage` finds no room for, and a deletion that stops half way.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::space_tests::down_to_the_floor;
use super::store::{TEST_NO_NEW_ITEMS, TEST_NO_SPACE_IN};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const B: u64 = BLOCK as u64;
/// `NXFS_PAGE_CHARGE` of the kernel module.
const PAGE_CHARGE: u64 = 8;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 2048,
};

/// `files` copies (`cp --reflink`) of a file with `n` mappings of three blocks each, and
/// a snapshot of it all. `full`: holes were punched into them until the last mapping of
/// each stands in a full leaf.
fn reflinked(
    blocks: usize,
    files: usize,
    n: u64,
    full: bool,
) -> (Volume<MemoryDisk>, Vec<InodeRef>) {
    let mut v = vol(blocks, 2048);
    v.set_durability(BATCHED).unwrap();
    let root = v.root().unwrap();
    let base = v.create(root, b"base", 0o644).unwrap();
    for i in (0..n).step_by(2).chain((1..n).step_by(2)) {
        v.write_at(base, 3 * i * B, &[7; 3 * BLOCK]).unwrap();
    }
    v.commit_batch().unwrap();
    let mut all = Vec::new();
    for i in 0..files {
        let f = v
            .create(root, format!("copy{i}").as_bytes(), 0o644)
            .unwrap();
        assert_eq!(v.clone_range(base, 0, f, 0, 3 * n * B).unwrap(), 3 * n * B);
        all.push(f);
    }
    v.commit_batch().unwrap();
    // (Every second one is written: the neighbour of a file can share a node with it.)
    let written: Vec<InodeRef> = all.iter().copied().step_by(2).collect();
    if full {
        let sv = v.store.selected();
        let last = |k: &Key| k.offset == 3 * (n - 1) * B;
        let mut punch = Vec::new();
        v.store
            .walk(sv, &mut |_, node| {
                if let super::node::Body::Leaf(items) = &node.body {
                    let data = |k: &Key| k.ty == T_EXTENT_DATA;
                    let target = items.iter().map(|i| i.0).find(|k| data(k) && last(k));
                    let used: usize = items.iter().map(|i| i.1.len() + 21).sum();
                    let room = (BLOCK - crate::format::node::Shape::Plain.entries() - used) / 70;
                    let Some(t) = target else { return Ok(()) };
                    let keys = items.iter().map(|i| i.0);
                    let more = keys.filter(|k| *k != t && data(k));
                    punch.extend(more.take(room).map(|k| (k.objectid, k.offset + B)));
                }
                Ok(())
            })
            .unwrap();
        for (ino, at) in punch {
            if let Some(f) = all.iter().find(|f| f.ino == ino) {
                v.fallocate(*f, PUNCH, at, B).unwrap();
            }
        }
        v.commit_batch().unwrap();
    }
    v.snapshot(b"snap", true).unwrap();
    (v, written)
}

/// What the kernel module does with the pages it has accepted
/// (`nxfs_make_room`, `nxfs_write_folio`): after `NoSpace` a commit and once more,
/// then with the promise.
fn write_back(v: &mut Volume<MemoryDisk>, f: InodeRef, page: u64) -> Result<bool> {
    let a = SetAttr::default();
    let data = vec![9; BLOCK];
    for (commit, promised) in [(false, false), (true, false), (false, true)] {
        if commit {
            v.commit_batch()?;
        }
        match v.write_cached(f, page * B, &data, &a, promised) {
            Err(NxfsError::NoSpace) => {}
            r => return r.map(|_| promised),
        }
    }
    v.commit_batch()?;
    v.write_cached(f, page * B, &data, &a, true).map(|_| true)
}

/// How many blocks a page takes for good: the middle of the last mapping. (Far less than
/// it is charged for.)
#[test]
fn what_a_page_takes() {
    for (n, full) in [(20, false), (40, false), (40, true), (60, true)] {
        let (mut v, files) = reflinked(16384, 200, n, full);
        let used = v.statfs().1;
        for f in &files {
            v.write_cached(*f, (3 * n - 2) * B, &[9; BLOCK], &SetAttr::default(), false)
                .unwrap();
        }
        v.commit_batch().unwrap();
        let took = v.statfs().1 - used;
        let pages = files.len() as u64;
        assert!(
            took <= pages * 5,
            "{n} mappings, full leaves {full}: {took} blocks for {pages} pages"
        );
    }
}

/// The dearest page: the one behind a tiny file whose data stood in the tree and has to
/// move out of it. Long names and attributes keep the inode, the data and the next file
/// in leaves of their own, and `thin` deletes most of what is between them.
#[test]
fn what_a_page_behind_inline_data_takes() {
    for thin in [0, 60] {
        let mut v = vol(65536, 2048);
        v.set_durability(BATCHED).unwrap();
        v.set_inline(true);
        let root = v.root().unwrap();
        let dirs: Vec<InodeRef> = (0..3)
            .map(|i| v.mkdir(root, format!("d{i}").as_bytes(), 0o755).unwrap())
            .collect();
        let mut files = Vec::new();
        for n in 0..100 {
            let name = |i: usize| format!("{n:03}-{i}-{}", "x".repeat(230));
            let f = v.create(dirs[0], name(0).as_bytes(), 0o644).unwrap();
            for d in &dirs {
                for i in 1..8 {
                    v.link(f, *d, name(i).as_bytes()).unwrap();
                }
            }
            v.write_at(f, 0, b"1").unwrap();
            for i in 0..3 {
                v.set_xattr(f, format!("user.{i}").as_bytes(), &[1; 1200], 0)
                    .unwrap();
            }
            files.push(f);
            let between: Vec<String> = (0..thin).map(|i| format!("t{n}-{i}")).collect();
            for t in &between {
                let t = v.create(root, t.as_bytes(), 0o644).unwrap();
                v.set_xattr(t, b"user.a", &[1; 1900], 0).unwrap();
            }
            for t in &between {
                v.unlink(root, t.as_bytes()).unwrap();
            }
        }
        v.commit_batch().unwrap();
        v.snapshot(b"snap", true).unwrap();
        let used = v.statfs().1;
        for f in &files {
            v.write_cached(*f, B, &[9; BLOCK], &SetAttr::default(), false)
                .unwrap();
        }
        v.commit_batch().unwrap();
        let took = v.statfs().1 - used;
        let pages = files.len() as u64;
        std::println!("thin {thin}: {took} blocks for {pages} pages");
        assert!(took <= pages * 5, "{took} blocks for {pages} pages");
    }
}

/// Pages that `cached_room` has admitted, one in each of many files that a snapshot
/// holds, can be written.
#[test]
fn admitted_pages_find_room() {
    let mut lost = 0;
    for (files, n, full) in [(1600, 40, false), (1600, 40, true)] {
        let (mut v, files) = reflinked(24576, files, n, full);
        let root = v.root().unwrap();
        let fill = v.create(root, b"fill", 0o644).unwrap();
        let want = files.len() as u64 * PAGE_CHARGE;
        let mut at = 0;
        loop {
            v.commit_batch().unwrap();
            let more = v.cached_room().saturating_sub(want);
            if more < 4 {
                break;
            }
            let len = (more / 2).clamp(1, 256);
            v.write_at(fill, at, &vec![3; (len * B) as usize]).unwrap();
            at += len * B;
        }
        let room = v.cached_room();
        let floors = (
            v.store.test_room(),
            v.store.test_floor(Class::Adding),
            v.store.test_floor(Class::Giving),
        );
        let pages = (room / PAGE_CHARGE).min(files.len() as u64) as usize;
        let (mut promised, mut failed) = (0, 0);
        for f in &files[..pages] {
            match write_back(&mut v, *f, 3 * n - 2) {
                Ok(p) => promised += usize::from(p),
                Err(NxfsError::NoSpace) => failed += 1,
                Err(e) => panic!("{e:?}"),
            }
        }
        std::println!(
            "{n} mappings, full leaves {full}: room {room}, {pages} pages admitted (room, R1, R2: {floors:?}), {promised} by the promise, {failed} lost"
        );
        lost += failed;
    }
    assert_eq!(lost, 0);
}

/// A file in many pieces that a snapshot holds is cut, and pages behind the cut are
/// accepted on a volume that is nearly full. The rest of the old pieces has to go first.
#[test]
fn admitted_pages_behind_a_cut_find_room() {
    let mut bad = Vec::new();
    for (pieces, pages) in [(100, 1), (1000, 1), (1000, 8), (3000, 8), (3000, 40)] {
        let mut v = vol(24576, 2048);
        v.set_durability(BATCHED).unwrap();
        v.set_reclaim_on_request(true);
        let root = v.root().unwrap();
        let f = v.create(root, b"cut", 0o644).unwrap();
        for i in 0..pieces {
            v.write_at(f, 2 * i * B, &[7; BLOCK]).unwrap();
        }
        v.commit_batch().unwrap();
        v.snapshot(b"snap", true).unwrap();
        v.truncate(f, 0).unwrap();
        let fill = v.create(root, b"fill", 0o644).unwrap();
        let mut at = 0;
        loop {
            v.commit_batch().unwrap();
            let more = v.cached_room().saturating_sub(pages * PAGE_CHARGE);
            if more < 4 {
                break;
            }
            let len = (more / 2).clamp(1, 256);
            v.write_at(fill, at, &vec![3; (len * B) as usize]).unwrap();
            at += len * B;
        }
        assert!(v.cached_room() >= pages * PAGE_CHARGE);
        // (Pieces of the old file wait still.)
        assert!(pieces <= 100 || v.getattr(f).unwrap().blocks > 0);
        for n in 0..pages {
            let page = 2 * pieces - 1 - n * (2 * pieces / pages);
            if let Err(e) = write_back(&mut v, f, page) {
                bad.push(format!("{pieces} pieces, page {n} of {pages}: {e:?}"));
            }
        }
        v.commit_batch().unwrap();
        let r = v.check();
        assert!(r.ok(), "{:?}", r.problems);
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// What `d/precious` has lost, or that the inode of the root folder is gone, or that
/// and all entries in it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lost {
    /// Both items in the folder: only the reference back is left.
    Both,
    Hash,
    Index,
    Root,
    Bare,
}

const ALL: [Lost; 5] = [Lost::Both, Lost::Hash, Lost::Index, Lost::Root, Lost::Bare];
const SALVAGE: RepairOptions = RepairOptions {
    salvage: true,
    raise_refcounts: false,
    trust_data: false,
    drop_tree: None,
};

fn with_lost_items(lost: Lost) -> MemoryDisk {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"precious", 0o644).unwrap();
    v.write_at(f, 0, &[7; 3 * BLOCK]).unwrap();
    v.create(root, b"top", 0o644).unwrap();
    lose(&mut v, d, lost);
    v.into_dev()
}

fn lose(v: &mut Volume<MemoryDisk>, d: InodeRef, lost: Lost) {
    let dir = if lost == Lost::Bare { ROOT_INO } else { d.ino };
    let (lo, hi) = (Key::new(dir, 0, 0), Key::new(dir + 1, 0, 0));
    let items = v.store.range(SV, lo, hi, usize::MAX).unwrap();
    let gone = |k: &Key| match k.ty {
        T_DIR_HASH => matches!(lost, Lost::Both | Lost::Hash | Lost::Bare),
        T_DIR_INDEX => matches!(lost, Lost::Both | Lost::Index | Lost::Bare),
        _ => false,
    };
    let mut gone: Vec<Key> = items.iter().map(|i| i.0).filter(gone).collect();
    if matches!(lost, Lost::Root | Lost::Bare) {
        gone.push(Key::new(ROOT_INO, T_INODE, 0));
    }
    assert!(!gone.is_empty());
    v.store.begin().unwrap();
    for k in gone {
        assert!(v.store.delete(SV, &k).unwrap());
    }
    v.store.commit((2000, 0)).unwrap();
}

/// The same without a made-up error: the volume is as full as work of class 2 may make
/// it. The user repairs, makes room, and repairs again.
#[test]
fn names_outlive_a_repair_without_room() {
    let mut bad = Vec::new();
    for lost in ALL {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        v.create(d, b"precious", 0o644).unwrap();
        let fill = v.mkdir(root, b"fill", 0o755).unwrap();
        let big = v.create(fill, b"big", 0o644).unwrap();
        let more = down_to_the_floor(&mut v, big);
        v.sync().unwrap();
        lose(&mut v, d, lost);
        let first = v.repair(SALVAGE).map(|l| (l.actions, l.refused, l.stopped));
        // Make room: its data goes.
        v.truncate(big, 0).unwrap();
        v.sync().unwrap();
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{log:?}");
        let root = v.root().unwrap();
        let found = v.lookup(root, b"d").and_then(|d| v.lookup(d, b"precious"));
        if found.is_err() || more.iter().any(|n| v.lookup(root, n.as_bytes()).is_err()) {
            bad.push(format!("{lost:?}: {first:#?}, then {:#?}", log.actions));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Repair with `--salvage`, in which allocation `n` finds no room, for every `n`, and
/// once more with room. All names are there after it.
fn repaired_on_a_full_volume(lost: Lost) {
    let disk = with_lost_items(lost);
    let mut bad = Vec::new();
    for n in 1.. {
        assert!(n < 1000);
        let mut v = Volume::mount(disk.clone(), false, (3000, 0)).unwrap();
        TEST_NO_SPACE_IN.with(|c| c.set(n));
        let r = v.repair(SALVAGE);
        let left = TEST_NO_SPACE_IN.with(|c| c.replace(0));
        let failed = r.is_err();
        let mut acts = r.map_or(Vec::new(), |log| log.actions);
        if failed {
            // (In a commit, where room is never missing in truth.)
            v = Volume::mount(v.into_dev(), false, (4000, 0)).unwrap();
        }
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{log:?}");
        acts.extend(log.actions);
        let root = v.root().unwrap();
        let found = v.lookup(root, b"d").and_then(|d| v.lookup(d, b"precious"));
        let top = v.lookup(root, b"top");
        if found.is_err() || top.is_err() {
            bad.push(format!("no room for allocation {n}: {acts:#?}"));
        }
        if left > 0 {
            break;
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_full_volume_does_not_take_a_name_with_a_reference_only() {
    repaired_on_a_full_volume(Lost::Both);
}

#[test]
fn a_full_volume_does_not_take_a_name_without_its_hash_item() {
    repaired_on_a_full_volume(Lost::Hash);
}

#[test]
fn a_full_volume_does_not_take_a_name_without_its_index_item() {
    repaired_on_a_full_volume(Lost::Index);
}

#[test]
fn a_full_volume_does_not_take_the_names_in_a_root_folder_without_inode() {
    repaired_on_a_full_volume(Lost::Root);
}

#[test]
fn a_full_volume_does_not_take_the_names_of_a_root_folder_that_is_gone() {
    repaired_on_a_full_volume(Lost::Bare);
}

/// The same for as long as the repair runs: nothing that is there can grow by an item.
#[test]
fn names_outlive_a_repair_that_can_add_nothing() {
    let mut bad = Vec::new();
    for lost in ALL {
        let mut v = Volume::mount(with_lost_items(lost), false, (3000, 0)).unwrap();
        let first = repair_without_new_items(&mut v);
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{log:?}");
        let root = v.root().unwrap();
        let found = v.lookup(root, b"d").and_then(|d| v.lookup(d, b"precious"));
        if found.is_err() || v.lookup(root, b"top").is_err() {
            bad.push(format!("{lost:?}: {first:#?}, then {:#?}", log.actions));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

fn repair_without_new_items(v: &mut Volume<MemoryDisk>) -> Vec<String> {
    TEST_NO_NEW_ITEMS.with(|c| c.set(true));
    let r = v.repair(SALVAGE);
    TEST_NO_NEW_ITEMS.with(|c| c.set(false));
    let log = r.unwrap();
    assert!(!log.refused.is_empty(), "{log:?}");
    log.actions
}

/// A file has two names, and a full volume has no room for the one that was lost. The
/// user deletes the other one before the next repair: the file is still there.
#[test]
fn a_name_that_waits_for_room_counts_as_a_link() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"precious", 0o644).unwrap();
    v.link(f, root, b"other").unwrap();
    lose(&mut v, d, Lost::Both);
    repair_without_new_items(&mut v);
    let d = v.lookup(root, b"d").unwrap();
    assert!(v.lookup(d, b"precious").is_err(), "there was room");
    v.unlink(root, b"other").unwrap();
    v.sync().unwrap();
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{log:?}");
    let d = v.lookup(root, b"d").unwrap();
    let f = v.lookup(d, b"precious").unwrap();
    assert_eq!(v.getattr(f).unwrap().nlink, 1);
}

/// The power fails between two steps of deleting a file with many attributes: what is
/// left is right.
#[test]
fn a_deleted_file_that_has_lost_some_attributes_is_right() {
    let mut v = vol(4096, 1024);
    v.set_reclaim_on_request(true);
    v.set_reclaim_items_per_txn(4).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    for i in 0..12 {
        v.set_xattr(f, format!("user.{i}").as_bytes(), &[1; 100], 0)
            .unwrap();
    }
    v.unlink(root, b"f").unwrap();
    v.sync().unwrap();
    for step in 0..20 {
        let r = v.check();
        assert!(r.ok(), "after step {step}: {:?}", r.problems);
        v.reclaim(1).unwrap();
    }
}
