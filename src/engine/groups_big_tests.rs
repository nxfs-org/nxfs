// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Groups with eight bitmap blocks (SPACE 2 and 9.9, REPAIR 3 step 2): one of them
//! is lost, alone or beside other damage.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt::SlotKey;
use super::crypt_store_tests::{create_enc_root, node_key};
use super::format::*;
use super::fs::*;
use super::space_model::Watched;
use super::store::{BackRef, ExtentItem};
use super::tests::{HKEY, UUID};
use crate::storage::{BlockDevice, MemoryDisk};

/// Blocks of one bitmap block, and of a group.
const PART: u64 = 8 * BLOCK as u64;
const G: u64 = 8 * PART;
/// The second group is short and has two parts.
const TOTAL: u64 = G + 40_000;
const MASTER: u8 = 9;
const TRUST: RepairOptions = RepairOptions {
    raise_refcounts: true,
    trust_data: true,
    salvage: false,
    drop_tree: None,
};

/// Of the eight parts, those that lose their bitmap block.
fn lost_ones() -> impl Iterator<Item = usize> {
    (0..8).step_by(if cfg!(debug_assertions) { 3 } else { 1 })
}

type Extents = Vec<(u64, u64)>;

fn mount<D: BlockDevice>(dev: D) -> Volume<D> {
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    // (A commit here compares 300,000 blocks.)
    let many = Durability::Batched {
        max_dirty_nodes: 2048,
    };
    v.set_durability(many).unwrap();
    v
}

fn extents<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Extents {
    let key = |ty| Key::new(f.ino, ty, 0);
    let maps = v
        .store
        .range(SV, key(T_EXTENT_DATA), key(T_EXTENT_DATA + 1), usize::MAX);
    let maps = maps.unwrap();
    let maps = maps.iter().map(|(_, b)| FileExtent::decode(b).unwrap());
    maps.map(|e| (e.disk_start, e.disk_len)).collect()
}

fn write<D: BlockDevice>(v: &mut Volume<D>, name: &str, byte: u8, blocks: usize) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    assert_eq!(
        v.write_at(f, 0, &vec![byte; blocks * BLOCK]),
        Ok(blocks * BLOCK)
    );
    f
}

fn assert_file<D: BlockDevice>(v: &mut Volume<D>, name: &str, byte: u8, blocks: usize) {
    let root = v.root().unwrap();
    let f = v.lookup(root, name.as_bytes()).unwrap();
    let mut data = vec![0; blocks * BLOCK];
    assert_eq!(v.read_at(f, 0, &mut data), Ok(data.len()));
    assert!(data.iter().all(|b| *b == byte), "{name}");
}

/// The bitmap blocks that count in the first group, one for each part.
fn bitmaps(v: &mut Volume<MemoryDisk>) -> Vec<u64> {
    let mut all: Vec<u64> = v
        .store
        .valid_bitmaps(0, G)
        .unwrap()
        .iter()
        .map(|b| b.0)
        .collect();
    // (The first copies of all parts come before the second ones.)
    all.sort_by_key(|b| (b - FIRST_DATA_BLOCK) % 8);
    let parts: Vec<u64> = all.iter().map(|b| (b - FIRST_DATA_BLOCK) % 8).collect();
    assert_eq!(parts, [0, 1, 2, 3, 4, 5, 6, 7], "not all were written");
    all
}

/// A node of the encrypted subvolume that nothing names without the key: it is not the
/// root, and it has no checksum as data has.
fn hidden_node(v: &mut Volume<MemoryDisk>, enc: u64) -> u64 {
    let root = v.subvol_item(enc).unwrap().root.block;
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let hidden = items.unwrap().into_iter().find(|(k, v)| {
        let owner = match ExtentItem::decode(k, v).unwrap().backref {
            BackRef::Meta { owner, .. } => owner,
            _ => return false,
        };
        owner == enc && k.objectid != root
    });
    hidden.expect("only a root").0.objectid
}

/// The first group gives blocks. (The second one may have its turn before.)
fn assert_gives_again<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let f = v.create(root, b"after", 0o644).unwrap();
    let again = (0..60).any(|i| {
        let len = 1000 * BLOCK as u64;
        let _ = v.fallocate(f, 0, i * len, len);
        extents(v, f).iter().any(|e| e.0 < G)
    });
    assert!(again, "the group is not used again");
    v.sync().unwrap();
}

/// Files in all eight parts of the first group, free blocks between them, and an
/// encrypted subvolume in the first part.
struct Big {
    disk: MemoryDisk,
    enc: u64,
    key: SlotKey,
    /// The bitmap blocks that count.
    bitmaps: Vec<u64>,
}

fn big() -> Big {
    let dev = MemoryDisk::new(TOTAL as usize);
    let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), G as u32).unwrap();
    let (enc, key) = create_enc_root(&mut v, b"vault", MASTER, 4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    for i in 0..5 {
        write(&mut v, &format!("s{i}"), 0xe0 + i, 7);
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let root = v.root().unwrap();
    for part in 0..8u8 {
        // Most of the part before this one is only preallocated: that costs no memory.
        let room = v
            .create(root, format!("room{part}").as_bytes(), 0o644)
            .unwrap();
        let start = u64::from(part) * PART;
        v.fallocate(room, 0, 0, 200 * BLOCK as u64).unwrap();
        loop {
            let last = extents(&mut v, room)
                .iter()
                .map(|e| e.0 + e.1)
                .max()
                .unwrap();
            if last >= start {
                break;
            }
            let (at, len) = (v.getattr(room).unwrap().size, (start - last).min(4000));
            v.fallocate(room, 0, at, len * BLOCK as u64).unwrap();
        }
        let at = v.getattr(room).unwrap().size;
        v.fallocate(room, 0, at, 200 * BLOCK as u64).unwrap();
        for i in 0..6u8 {
            let f = write(&mut v, &format!("p{part}-{i}"), 8 * part + i, 10);
            assert!(extents(&mut v, f).iter().all(|e| e.0 / PART == part.into()));
        }
    }
    for part in 0..8 {
        v.unlink(root, format!("p{part}-5").as_bytes()).unwrap();
        let f = v.lookup(root, format!("room{part}").as_bytes()).unwrap();
        let (mode, at) = (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 50 * BLOCK as u64);
        v.fallocate(f, mode, at, 30 * BLOCK as u64).unwrap();
    }
    v.reclaim(u64::MAX).unwrap();
    super::fs_tests::clean(&mut v);
    let bitmaps = bitmaps(&mut v);
    Big {
        disk: v.into_dev(),
        enc,
        key,
        bitmaps,
    }
}

impl Big {
    /// All that `big` wrote and nobody changed.
    fn assert_content(&self, v: &mut Volume<impl BlockDevice>, files: core::ops::Range<u8>) {
        v.select_subvol(FIRST_SUBVOL).unwrap();
        for part in 0..8 {
            for i in files.clone() {
                assert_file(v, &format!("p{part}-{i}"), 8 * part + i, 10);
            }
        }
        if !v.crypt_is_unlocked(self.enc) {
            return;
        }
        v.select_subvol(self.enc).unwrap();
        for i in 0..5 {
            assert_file(v, &format!("s{i}"), 0xe0 + i, 7);
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
    }
}

/// Each of the eight is lost once. The group gives nothing, all else goes on in it, and
/// after each commit the other seven and `used` are right (`Watched` compares them).
/// One repair opens it, also while an encrypted subvolume is locked.
#[test]
fn one_lost_bitmap_block_of_eight_closes_the_group() {
    let big = big();
    let hole = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    for lost in lost_ones() {
        let mut dev = Watched::over(big.disk.clone(), G as u32, node_key(MASTER));
        dev.look_now();
        dev.lose(big.bitmaps[lost]);
        let mut v = mount(dev);
        assert_eq!(v.store.closed_groups().unwrap(), [(0, G)]);
        let root = v.root().unwrap();
        for part in 0..8u8 {
            let name = |i| format!("p{part}-{i}");
            v.unlink(root, name(0).as_bytes()).unwrap();
            let f = v.lookup(root, name(1).as_bytes()).unwrap();
            v.write_at(f, 3 * BLOCK as u64, &[1; 2 * BLOCK]).unwrap();
            v.fallocate(f, hole, 6 * BLOCK as u64, BLOCK as u64)
                .unwrap();
            let g = v.lookup(root, name(2).as_bytes()).unwrap();
            v.clone_range(f, 0, g, 0, 5 * BLOCK as u64).unwrap();
            v.truncate(f, 4 * BLOCK as u64).unwrap();
            // Written in place: this takes no block.
            let f = v.lookup(root, format!("room{part}").as_bytes()).unwrap();
            v.write_at(f, 100 * BLOCK as u64, &[2; BLOCK]).unwrap();
            if part % 3 == 0 {
                v.sync().unwrap();
            }
        }
        v.snapshot(b"snap", false).unwrap();
        for i in 0..20 {
            write(&mut v, &format!("new{i}"), 0x77, 30);
        }
        v.unlink(root, b"new3").unwrap();
        v.reclaim(u64::MAX).unwrap();
        v.sync().unwrap();
        assert_eq!(v.store.closed_groups().unwrap(), [(0, G)]);
        big.assert_content(&mut v, 3..5);

        // (Without the key the view is not complete, but all numbers fit.)
        let mut v = mount(v.into_dev());
        let log = v.repair(TRUST).unwrap();
        assert!(v.store.closed_groups().unwrap().is_empty(), "{log:#?}");
        assert_gives_again(&mut v);
        v.crypt_unlock(big.enc, &big.key).unwrap();
        super::fs_tests::clean(&mut v);
        big.assert_content(&mut v, 3..5);
    }
}

/// What is wrong beside the lost bitmap block.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Wrong {
    /// A free block has the bit 1, and `used` counts it.
    TooMany,
    /// A block in use has the bit 0, and `used` does not count it.
    Missing,
    /// The same, but `used` counts it.
    OnlyTheBit,
    Used,
    /// `Missing`, and the extent item of a node of the locked subvolume has gone. Only the numbers
    /// show that, and they must not be made to fit.
    AndAnItem,
}

/// While a subvolume is locked nobody can say what a second fault means: the group stays
/// closed, and repeated repairs change nothing. Only where a missing bit is all, the
/// numbers fit once it is set, and the next repair opens the group. With the key all is
/// made right.
#[test]
fn a_lost_bitmap_block_beside_a_wrong_one_waits_for_the_key() {
    let big = big();
    let all = [
        Wrong::TooMany,
        Wrong::Missing,
        Wrong::OnlyTheBit,
        Wrong::Used,
        Wrong::AndAnItem,
    ];
    for (lost, wrong) in lost_ones().flat_map(|i| all.map(|w| (i, w))) {
        let ctx = format!("lost {lost}, {wrong:?}");
        let mut v = mount(big.disk.clone());
        let part = (lost as u64 + 3) % 8;
        let hidden = hidden_node(&mut v, big.enc);
        let root = v.root().unwrap();
        let used = |v: &mut Volume<MemoryDisk>| v.store.test_counts()[0].2;
        match wrong {
            Wrong::TooMany => {
                let runs = v.store.free_runs().unwrap();
                let run = runs.iter().find(|r| r.0 / PART == part && r.1 > 3).unwrap();
                v.store.test_mark(&[(run.0 + 1, 1)], true).unwrap();
            }
            Wrong::Missing | Wrong::OnlyTheBit | Wrong::AndAnItem => {
                let n = used(&mut v);
                let f = v.lookup(root, format!("p{part}-3").as_bytes()).unwrap();
                let block = extents(&mut v, f)[0].0;
                v.store.test_mark(&[(block + 2, 1)], false).unwrap();
                if wrong == Wrong::OnlyTheBit {
                    v.store.test_count(&[(0, n)]).unwrap();
                }
                if wrong == Wrong::AndAnItem {
                    v.store.begin().unwrap();
                    let key = Key::new(hidden, T_EXTENT, 1);
                    assert!(v.store.delete(EXTENT_TREE, &key).unwrap());
                    v.store.commit((5000, 0)).unwrap();
                }
            }
            Wrong::Used => {
                let n = used(&mut v);
                v.store.test_count(&[(0, n + 2)]).unwrap();
            }
        }
        let bitmap = bitmaps(&mut v)[lost];
        let mut dev = v.into_dev();
        let secret = |dev: &MemoryDisk| {
            let mut b = [0; BLOCK];
            dev.read_block(hidden, &mut b).unwrap();
            b
        };
        let before = secret(&dev);
        dev.write_block(bitmap, &[0x33; BLOCK]).unwrap();
        let mut v = mount(dev);
        let mut last = None;
        for round in 0..3 {
            let log = v.repair(TRUST).unwrap();
            let closed = v.store.closed_groups().unwrap();
            let opens = wrong == Wrong::Missing && round > 0;
            assert_eq!(closed.is_empty(), opens, "{ctx}, round {round}: {log:#?}");
            // (All CRCs, so all bits.)
            let now = (
                used(&mut v),
                v.store.valid_bitmaps(0, G).unwrap(),
                log.after.problems,
            );
            if round > 1 || (round == 1 && !opens) {
                assert_eq!(last, Some(now.clone()), "{ctx}, round {round}");
            }
            last = Some(now);
            if round == 1 {
                v = mount(v.into_dev());
            }
        }
        let root = v.root().unwrap();
        for i in 0..20 {
            let f = write(&mut v, &format!("new{i}"), 0x77, 30);
            let outside = extents(&mut v, f).iter().all(|e| e.0 >= G);
            assert!(outside || wrong == Wrong::Missing, "{ctx}");
        }
        v.unlink(root, b"p2-0").unwrap();
        v.reclaim(u64::MAX).unwrap();
        v.sync().unwrap();
        let closed = v.store.closed_groups().unwrap();
        assert_eq!(closed.is_empty(), wrong == Wrong::Missing, "{ctx}");
        assert_eq!(secret(&v.store.dev), before, "{ctx}: written over");
        big.assert_content(&mut v, 1..5);

        v.crypt_unlock(big.enc, &big.key).unwrap();
        let log = v.repair(TRUST).unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{ctx}: {log:#?}");
        assert!(v.store.closed_groups().unwrap().is_empty());
        assert_gives_again(&mut v);
        big.assert_content(&mut v, 1..5);
        v.sync().unwrap();
        Watched::over(v.into_dev(), G as u32, node_key(MASTER)).look_now();
    }
}
