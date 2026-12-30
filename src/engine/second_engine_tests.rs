// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Damage that stops more than it has to: a salvage that says "no space" although there is
//! plenty, files beside a damaged leaf (#122, #123, #125), and two old points checked again.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::format::*;
use super::fs::*;
use super::pool::{Pool, PoolOptions, PoolShape};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice};

type Res = core::result::Result<(), i32>;
type PoolVol = Volume<Pool<Disk>>;

const NOW: (u64, u32) = (1000, 0);
const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// A disk whose blocks can be made wrong or unreadable. A block that is not in the map
/// is all zeros.
#[derive(Clone)]
struct Disk {
    /// `None`: it cannot be read.
    blocks: Rc<RefCell<BTreeMap<u64, Option<[u8; BLOCK_SIZE]>>>>,
    size: u64,
}

impl Disk {
    fn new(size: u64) -> Self {
        Self {
            blocks: Rc::default(),
            size,
        }
    }

    fn spoil(&self, b: u64) {
        let mut blocks = self.blocks.borrow_mut();
        let old = blocks.entry(b).or_insert(Some([0; BLOCK_SIZE]));
        if let Some(old) = old {
            old[100] ^= 4;
        }
    }

    fn make_unreadable(&self, b: u64) {
        self.blocks.borrow_mut().insert(b, None);
    }

    /// The same contents, with a life of its own.
    fn copy(&self) -> Self {
        Self {
            blocks: Rc::new(RefCell::new(self.blocks.borrow().clone())),
            size: self.size,
        }
    }
}

impl BlockDevice for Disk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Res {
        match self.blocks.borrow().get(&b) {
            Some(None) => return Err(-5),
            Some(Some(d)) => *buf = *d,
            None => buf.fill(0),
        }
        if b < self.size { Ok(()) } else { Err(-5) }
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Res {
        if b >= self.size {
            return Err(-5);
        }
        self.blocks.borrow_mut().insert(b, Some(*buf));
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        self.size
    }

    fn flush(&mut self) -> Res {
        Ok(())
    }
}

fn pool(profile: u8, n: usize) -> (Vec<Disk>, PoolVol) {
    let disks: Vec<Disk> = (0..n).map(|_| Disk::new(16_000)).collect();
    let shape = PoolShape::of(profile, 2048).unwrap();
    let v = Volume::format_pool(disks.clone(), &shape, UUID, HKEY, NOW, 0).unwrap();
    (disks, v)
}

fn mount(disks: Vec<Disk>) -> PoolVol {
    let options = PoolOptions {
        read_only: false,
        degraded: true,
        part: None,
    };
    Volume::mount_pool_with(disks, NOW, &MountOptions::default(), &options).unwrap()
}

/// `n` files, the first 50 with data, in one commit after the other.
fn fill<D: BlockDevice>(v: &mut Volume<D>, n: usize) {
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 40,
    })
    .unwrap();
    let root = v.root().unwrap();
    for i in 0..n {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        if i < 50 {
            v.write_at(f, 0, &[i as u8 + 1; 9000]).unwrap();
        }
    }
    v.sync().unwrap();
}

/// The leaves of subvolume `id`: the block, its first and its last key.
fn leaves<D: BlockDevice>(v: &mut Volume<D>, id: u64) -> Vec<(u64, Key, Key)> {
    let mut out = Vec::new();
    v.store
        .walk(id, &mut |b, n| {
            if let super::node::Body::Leaf(items) = &n.body {
                out.push((b, items[0].0, items[items.len() - 1].0));
            }
            Ok(())
        })
        .unwrap();
    out.sort_by_key(|l| l.1);
    out
}

fn bitmaps<D: BlockDevice>(v: &mut Volume<D>) -> Vec<u64> {
    let end = v.store.dev.total_blocks();
    let all = v.store.valid_bitmaps(0, end).unwrap();
    all.into_iter().map(|b| b.0).collect()
}

/// One leaf of the files is bad in every copy. Most of the disks is still unused, so
/// there is room for the new tree, also if it does not fit into the chunks there are.
#[test]
fn a_salvage_of_a_pool_makes_room_for_itself() {
    let mut bad = Vec::new();
    for (profile, n) in [(PROFILE_MIRROR2, 2), (PROFILE_RAIDZ1, 3)] {
        for files in [5_000, 10_000, 15_000, 20_000] {
            let (disks, mut v) = pool(profile, n);
            fill(&mut v, files);
            let all = leaves(&mut v, FIRST_SUBVOL);
            let leaf = all[all.len() / 2].0;
            for (m, at) in v.store.dev.holders(leaf) {
                disks[m].spoil(at);
            }
            let space = v.statfs();
            drop(v);
            let mut v = mount(disks);
            match v.repair(SALVAGE) {
                Ok(l) => assert!(l.stopped.is_none() && l.refused.is_empty(), "{l:?}"),
                Err(e) => bad.push(format!(
                    "profile {profile}, {files} files, {space:?}: {e:?}"
                )),
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A repair that says "no space" whatever there is does not turn all of the pool into
/// chunks for nodes, which nobody could take back.
#[test]
fn a_repair_that_cannot_succeed_leaves_the_free_space() {
    let (_, mut v) = pool(PROFILE_MIRROR2, 2);
    fill(&mut v, 60);
    let (all, tried) = (v.statfs(), core::cell::Cell::new(0));
    let r = v.txn_with_chunks::<()>(&mut |_| {
        tried.set(tried.get() + 1);
        Err(NxfsError::NoSpace)
    });
    assert_eq!(r, Err(NxfsError::NoSpace));
    assert!((1..=3).contains(&tried.get()), "{tried:?}");
    let chunks = v.store.dev.chunks.len();
    assert!(
        chunks <= 4,
        "{chunks} chunks, before {all:?}, now {:?}",
        v.statfs()
    );
}

/// One block of a bitmap is bad in every copy, and nothing else. A plain repair makes it
/// again, so one with `--salvage` has to do that, too.
#[test]
fn a_lost_bitmap_does_not_stop_a_salvage() {
    let mut bad = Vec::new();
    for (profile, n) in [(PROFILE_MIRROR2, 2), (PROFILE_RAIDZ1, 3)] {
        let (disks, mut v) = pool(profile, n);
        fill(&mut v, 60);
        let all: Vec<_> = bitmaps(&mut v)
            .into_iter()
            .map(|b| (b, v.store.dev.holders(b)))
            .collect();
        drop(v);
        for (b, places) in all {
            let disks: Vec<Disk> = disks.iter().map(Disk::copy).collect();
            for (m, at) in places {
                disks[m].spoil(at);
            }
            let r = mount(disks.iter().map(Disk::copy).collect()).repair(RepairOptions::default());
            assert!(r.is_ok_and(|l| l.after.ok()), "a plain repair");
            if let Err(e) = mount(disks).repair(SALVAGE) {
                bad.push(format!("profile {profile}, bitmap {b}: {e:?}"));
            }
        }
    }
    // A disk with a single block group: up to 128 MiB with the usual size.
    let disk = Disk::new(3000);
    let mut v = Volume::format_with(disk.clone(), UUID, HKEY, NOW, 4096).unwrap();
    fill(&mut v, 60);
    let b = bitmaps(&mut v)[0];
    drop(v);
    disk.spoil(b);
    let mut v = Volume::mount(disk, false, NOW).unwrap();
    if let Err(e) = v.repair(SALVAGE) {
        bad.push(format!("one disk: {e:?}"));
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The same, and an extent of a file has no item either: only the mapping tells that its
/// blocks are in use, so the salvage must not take them for its own nodes.
#[test]
fn a_salvage_with_a_lost_bitmap_leaves_blocks_without_an_item_alone() {
    let disk = Disk::new(3000);
    let mut v = Volume::format_with(disk.clone(), UUID, HKEY, NOW, 4096).unwrap();
    fill(&mut v, 60);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f49").unwrap();
    let e = v.extent_at(f.ino, 0).unwrap().unwrap().1;
    v.store.begin().unwrap();
    let key = Key::new(e.disk_start, T_EXTENT, e.disk_len);
    assert!(v.store.delete(EXTENT_TREE, &key).unwrap());
    v.store.commit(NOW).unwrap();
    let b = bitmaps(&mut v)[0];
    drop(v);
    disk.spoil(b);
    let mut v = Volume::mount(disk, false, NOW).unwrap();
    v.repair(SALVAGE).unwrap();
    let mut data = [0; 9000];
    assert_eq!(v.read_at(f, 0, &mut data), Ok(9000));
    assert!(data == [50; 9000]);
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// #31: a sector of the padding of a row cannot be read, and another disk is replaced.
#[test]
fn a_rebuild_goes_on_past_padding_that_cannot_be_read() {
    for (profile, n) in [(PROFILE_RAIDZ1, 3), (PROFILE_RAIDZ2, 4)] {
        for gone in 0..n {
            let (disks, mut v) = pool(profile, n);
            let root = v.root().unwrap();
            let f = v.create(root, b"a", 0o644).unwrap();
            v.write_at(f, 0, &[9; BLOCK]).unwrap();
            v.sync().unwrap();
            let b = v.extent_at(f.ino, 0).unwrap().unwrap().1.disk_start;
            let z = v.store.dev.rz_pos(b).unwrap();
            let (m, at) = v.store.dev.holders(b)[z.p + 1];
            assert_ne!(v.store.dev.rz_row_blocks(&z)[1], b);
            drop(v);
            if m == gone {
                continue;
            }
            disks[m].make_unreadable(at);
            let others = disks.iter().enumerate().filter(|d| d.0 != gone);
            let mut v = mount(others.map(|d| d.1.clone()).collect());
            v.replace_member(gone as u16, Disk::new(16_000), [0x21; 16])
                .unwrap();
            while !v.rebuild(1000).unwrap().done {}
            let mut data = [0; BLOCK];
            v.read_at(f, 0, &mut data).unwrap();
            assert!(data == [9; BLOCK], "profile {profile}, disk {gone}");
            assert_eq!(v.lost_blocks(), [], "profile {profile}, disk {gone}");
        }
    }
}

/// #32: one copy of the label is torn, also on a device that has become larger.
#[test]
fn a_torn_label_leaves_a_volume_that_mounts() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, NOW).unwrap();
    fill(&mut v, 60);
    drop(v);
    let labels = label_blocks(4096);
    for more in [0, 1, 1000, 100_000] {
        for b in labels {
            for unreadable in [false, true] {
                let mut disk = disk.copy();
                disk.size += more;
                match unreadable {
                    true => disk.make_unreadable(b),
                    false => disk.spoil(b),
                }
                let mut v = Volume::mount(disk.clone(), false, NOW).unwrap();
                let root = v.root().unwrap();
                v.lookup(root, b"f59").unwrap();
                v.create(root, b"new", 0o644).unwrap();
                v.unmount().unwrap();
                let v = Volume::mount(disk, false, NOW).unwrap();
                assert!(!v.is_read_only(), "{more} blocks more, label {b}");
            }
        }
    }
}

/// A file whose last item is the last one of its leaf, and the next leaf is bad: nothing
/// of the file is in it, so it can be read, and an empty folder can be removed.
#[test]
fn a_damaged_leaf_does_not_stop_what_ends_before_it() {
    let mut bad = Vec::new();
    let mut tried = [0, 0];
    for (step, folders) in [(1, false), (3, false), (7, false), (1, true), (3, true)] {
        let disk = Disk::new(8192);
        let mut v = Volume::format(disk.clone(), UUID, HKEY, NOW).unwrap();
        let root = v.root().unwrap();
        let name = |i: u64| format!("{i}{}", "x".repeat((i * step % 11) as usize));
        let mut first = 0;
        for i in 0..600 {
            let r = if folders {
                v.mkdir(root, name(i).as_bytes(), 0o755).unwrap()
            } else {
                let f = v.create(root, name(i).as_bytes(), 0o644).unwrap();
                v.write_at(f, 0, &[7; 5000]).unwrap();
                f
            };
            if i == 0 {
                first = r.ino;
            }
        }
        v.sync().unwrap();
        for l in leaves(&mut v, FIRST_SUBVOL) {
            // One that begins with an inode, and is not the first one.
            if l.1.ty != T_INODE || l.1.objectid <= first {
                continue;
            }
            tried[usize::from(folders)] += 1;
            let i = l.1.objectid - 1 - first;
            let disk = disk.copy();
            disk.spoil(l.0);
            let mut v = Volume::mount(disk, false, NOW).unwrap();
            let r = if folders {
                v.rmdir(root, name(i).as_bytes()).map(|_| 5000)
            } else {
                v.lookup(root, name(i).as_bytes())
                    .and_then(|f| v.read_at(f, 0, &mut [0; 5000]))
            };
            if r != Ok(5000) {
                bad.push(format!("step {step}, folders {folders}, number {i}: {r:?}"));
            }
        }
    }
    assert!(tried[0] > 0 && tried[1] > 0, "{tried:?}");
    assert!(bad.is_empty(), "{} of {tried:?}: {bad:#?}", bad.len());
}

/// The range of all keys of a type ends where the next type, or the next number, begins.
#[test]
fn all_keys_of_a_type() {
    for id in [0, 256, u64::MAX - 1, u64::MAX] {
        for ty in [0, 1, 254, u8::MAX] {
            let (lo, hi) = Key::all_of(id, ty);
            let inside = |k: Key| lo <= k && k < hi;
            assert!(inside(Key::new(id, ty, 0)));
            // (The very last key is never one of an item.)
            let last = Key::new(id, ty, u64::MAX);
            assert_eq!(inside(last), last != Key::NO_LIMIT);
            let next = match (ty, id) {
                (u8::MAX, u64::MAX) => continue,
                (u8::MAX, _) => Key::new(id + 1, 0, 0),
                _ => Key::new(id, ty + 1, 0),
            };
            assert!(!inside(next), "{id} {ty}");
        }
    }
}
