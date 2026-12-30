// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Store-level tests.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::format::*;
use super::fsck;
use super::store::{Class, Cost, Store};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

pub(crate) const UUID: [u8; 16] = [0x5a; 16];
pub(crate) const HKEY: [u8; 16] = [0x11; 16];

pub(crate) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Cases of a long matrix that this process runs, counted in the order in
/// which `mine` is asked. `NXFS_SHARD=i/n` takes every n-th one from the i-th
/// on (0..n), so n processes together run each case once; without it, all.
pub(crate) struct Shard {
    i: u64,
    n: u64,
    pub seen: u64,
    pub ran: u64,
}

impl Shard {
    pub fn new() -> Self {
        let (i, n) = std::env::var("NXFS_SHARD").map_or((0, 1), |s| {
            let (i, n) = s.split_once('/').expect("NXFS_SHARD=i/n");
            (i.parse().unwrap(), n.parse().unwrap())
        });
        assert!(i < n, "NXFS_SHARD={i}/{n}");
        let (seen, ran) = (0, 0);
        Self { i, n, seen, ran }
    }

    /// Every n-th case from the i-th on: a sample for the normal suite.
    pub fn nth(i: u64, n: u64) -> Self {
        let (seen, ran) = (0, 0);
        Self { i, n, seen, ran }
    }

    pub fn mine(&mut self) -> bool {
        self.seen += 1;
        let mine = (self.seen - 1) % self.n == self.i;
        self.ran += u64::from(mine);
        mine
    }

    /// scripts/test-run.py adds these up.
    pub fn report(&self) {
        std::println!("SHARD ran {} of {} cases", self.ran, self.seen);
    }
}

pub(crate) fn assert_clean(s: &mut Store<MemoryDisk>) {
    let r = fsck::check(s);
    assert!(r.ok(), "fsck problems: {:#?}", r.problems);
}

fn fresh(blocks: usize, group: u32) -> Store<MemoryDisk> {
    Store::format_with(MemoryDisk::new(blocks), UUID, HKEY, 1000, group).unwrap()
}

fn remount(s: Store<MemoryDisk>) -> Store<MemoryDisk> {
    Store::mount(s.into_dev(), false).unwrap()
}

const TY: u8 = 200;

fn model_matches(s: &mut Store<MemoryDisk>, m: &BTreeMap<Key, Vec<u8>>) {
    let got: BTreeMap<Key, Vec<u8>> = s
        .range(
            FIRST_SUBVOL,
            Key::new(0, TY, 0),
            Key::new(u64::MAX, TY, u64::MAX),
            usize::MAX,
        )
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.ty == TY)
        .collect();
    assert_eq!(got.len(), m.len());
    assert!(got == *m, "tree contents differ from model");
}

#[test]
fn format_and_mount_empty_volume() {
    let mut s = fresh(2048, MIN_GROUP);
    assert_clean(&mut s);
    let g = s.generation();
    let mut s = remount(s);
    assert_eq!(s.generation(), g);
    assert!(!s.is_read_only());
    assert_clean(&mut s);
    assert!(
        s.get(FIRST_SUBVOL, &Key::new(ROOT_INO, T_INODE, 0))
            .unwrap()
            .is_some()
    );
}

const MIN_GROUP: u32 = super::format::MIN_GROUP_BLOCKS;

#[test]
fn multi_group_volume_is_consistent() {
    let mut s = fresh(4096, 512);
    assert_clean(&mut s);
    let groups = s.block_groups().unwrap();
    assert_eq!(groups.len(), (4096 - 64 - 5_u64).div_ceil(512) as usize);
    let mut s = remount(s);
    assert_clean(&mut s);
}

#[test]
fn btree_matches_model_across_commits_and_remounts() {
    let mut s = fresh(8192, 1024);
    let base_used = s.used_blocks();
    let mut m: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for round in 0..60 {
        s.begin().unwrap();
        for _ in 0..80 {
            let k = Key::new(rng.below(3000), TY, rng.below(4));
            if rng.below(3) == 0 {
                let present = m.remove(&k).is_some();
                assert_eq!(s.delete(FIRST_SUBVOL, &k).unwrap(), present);
            } else {
                let len = rng.below(700) as usize;
                let v: Vec<u8> = (0..len).map(|i| (i as u64 ^ k.objectid) as u8).collect();
                s.insert(FIRST_SUBVOL, k, &v).unwrap();
                m.insert(k, v);
            }
        }
        model_matches(&mut s, &m); // transaction view
        s.commit((2000 + round, 0)).unwrap();
        assert_clean(&mut s);
        if round % 7 == 6 {
            s = remount(s);
            model_matches(&mut s, &m);
        }
    }
    let mut depth = 0;
    s.walk(FIRST_SUBVOL, &mut |_, n| {
        depth = depth.max(n.level);
        Ok(())
    })
    .unwrap();
    assert!(
        depth >= 2,
        "stress must reach a multi-level tree (depth {depth})"
    );
    // Delete everything: trees collapse and all space comes back.
    let keys: Vec<Key> = m.keys().copied().collect();
    for chunk in keys.chunks(150) {
        s.begin().unwrap();
        for k in chunk {
            assert!(s.delete(FIRST_SUBVOL, k).unwrap());
            m.remove(k);
        }
        s.commit((9000, 0)).unwrap();
        assert_clean(&mut s);
    }
    model_matches(&mut s, &m);
    let mut s = remount(s);
    assert_clean(&mut s);
    assert_eq!(
        s.used_blocks(),
        base_used,
        "space not fully returned after deleting all items"
    );
}

#[test]
fn abort_leaves_committed_state_untouched() {
    let mut s = fresh(4096, 1024);
    s.begin().unwrap();
    for i in 0..500 {
        s.insert(FIRST_SUBVOL, Key::new(i, TY, 0), &[7u8; 300])
            .unwrap();
    }
    s.commit((1, 0)).unwrap();
    let g0 = s.generation();
    let used = s.used_blocks();
    s.begin().unwrap();
    for i in 0..500 {
        s.delete(FIRST_SUBVOL, &Key::new(i, TY, 0)).unwrap();
    }
    for i in 1000..1500 {
        s.insert(FIRST_SUBVOL, Key::new(i, TY, 0), &[9u8; 300])
            .unwrap();
    }
    s.abort();
    assert_eq!(s.generation(), g0);
    assert_eq!(s.used_blocks(), used);
    assert_clean(&mut s);
    for i in 0..500 {
        assert_eq!(
            s.get(FIRST_SUBVOL, &Key::new(i, TY, 0)).unwrap().unwrap(),
            [7u8; 300]
        );
    }
    assert!(
        s.get(FIRST_SUBVOL, &Key::new(1000, TY, 0))
            .unwrap()
            .is_none()
    );
    // The volume keeps working after an abort.
    s.begin().unwrap();
    s.insert(FIRST_SUBVOL, Key::new(5, TY, 1), b"after")
        .unwrap();
    s.commit((2, 0)).unwrap();
    assert_clean(&mut s);
    let mut s = remount(s);
    assert_clean(&mut s);
}

#[test]
fn enospc_is_clean_and_reserve_allows_deletes() {
    let mut s = fresh(1024, 256);
    let mut i = 0u64;
    // Fill with committed batches until a batch hits NoSpace.
    let err = loop {
        // (The calls ask this before they change something.)
        if !s.has_room(Class::Adding, &Cost::items(40, 40)) {
            break NxfsError::NoSpace;
        }
        s.begin().unwrap();
        let mut res = Ok(());
        for _ in 0..40 {
            res = s.insert(FIRST_SUBVOL, Key::new(i, TY, 0), &[3u8; 1500]);
            if res.is_err() {
                break;
            }
            i += 1;
        }
        match res.and_then(|_| s.commit((i, 0))) {
            Ok(()) => assert_clean(&mut s),
            Err(e) => {
                s.abort();
                break e;
            }
        }
    };
    assert_eq!(err, NxfsError::NoSpace);
    assert_clean(&mut s);
    let committed = s.generation();
    let mut s = remount(s);
    assert_eq!(s.generation(), committed);
    assert_clean(&mut s);
    // Deletes may use the reserve and must succeed on a full volume.
    s.begin().unwrap();
    let mut k = 0;
    while let Some((key, _)) = s.seek_ge(FIRST_SUBVOL, &Key::new(k, TY, 0)).unwrap() {
        if key.ty != TY {
            break;
        }
        assert!(s.has_room(Class::Freeing, &Cost::items(1, 0).unshared()));
        if let Err(e) = s.delete(FIRST_SUBVOL, &key) {
            panic!("{e:?} at {k}: {}", s.test_space());
        }
        k = key.objectid + 1;
        // In steps, as the engine frees: what one commit frees can be used after it.
        if k.is_multiple_of(100) {
            let space = s.test_space();
            s.commit((98, 0)).expect(&space);
            s.begin().unwrap();
        }
    }
    let space = s.test_space();
    s.commit((99, 0)).expect(&space);
    assert_clean(&mut s);
}

#[test]
fn commit_ring_rotates_and_older_slots_remain_valid() {
    let mut s = fresh(2048, 1024);
    for g in 0..RING_SLOTS + 4 {
        s.begin().unwrap();
        s.insert(FIRST_SUBVOL, Key::new(g, TY, 0), b"x").unwrap();
        s.commit((g, 0)).unwrap();
    }
    let g0 = s.generation();
    let total = s.committed.total_blocks;
    let mut seen = Vec::new();
    for slot in 0..RING_SLOTS {
        let mut b = [0u8; BLOCK];
        for blk in slot_blocks(total, slot) {
            crate::storage::BlockDevice::read_block(&s.dev, blk, &mut b).unwrap();
            seen.push(CommitSlot::decode(&b, &UUID).unwrap().generation);
        }
    }
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen, (g0 + 1 - RING_SLOTS..=g0).collect::<Vec<_>>());
}

#[test]
fn global_reserve_follows_spec_formula() {
    use super::store::reserve_for;
    // 1 %, at most 1 GiB (4 KiB blocks).
    assert_eq!(reserve_for(1 << 20), 10_485);
    assert_eq!(reserve_for(10 << 20), (10 << 20) / 100);
    assert_eq!(reserve_for(1 << 28), 262_144);
    assert_eq!(reserve_for(2000), 20);
}

/// The number of leaves of `tree`, and the fill of those that are less than a quarter
/// full. The last leaf does not count: it is the one that is being filled.
fn leaf_fill(s: &mut Store<MemoryDisk>, tree: u64) -> (usize, Vec<usize>) {
    let mut fills = Vec::new();
    s.walk(tree, &mut |_, n| {
        if n.is_leaf() {
            fills.push(n.used_bytes());
        }
        Ok(())
    })
    .unwrap();
    let count = fills.len();
    fills.pop();
    fills.retain(|&u| u < BLOCK / 4);
    (count, fills)
}

/// A leaf over-full by one item split into halves plus a one-item remainder
/// (27 + 27 + 1 for 74-byte entries), and only a delete merges leaves, so
/// such leaves stayed: NexOS saw the extent tree grow by stray leaves under
/// LZ4. A split now cuts at the byte midpoint.
#[test]
fn leaf_splits_never_leave_a_near_empty_leaf() {
    use super::node::{Body, HEADER_LEN, LEAF_ENTRY, MAX_ITEM, Node};
    let cap = BLOCK - HEADER_LEN;
    // Uniform sizes, including the extent item's 53 bytes, mixed sizes and
    // the largest value an insert accepts.
    let shapes: [&dyn Fn(usize) -> usize; 5] = [
        &|_| 53,
        &|_| 0,
        &|_| 8,
        &|i| [53, 0, 300, 9, 700][i % 5],
        &|i| if i % 2 == 0 { MAX_ITEM } else { 40 },
    ];
    for (si, shape) in shapes.iter().enumerate() {
        // The smallest over-full leaf of this shape, then a few more items.
        let mut n_fit = 0;
        let mut used = 0;
        while used + LEAF_ENTRY + shape(n_fit) <= cap {
            used += LEAF_ENTRY + shape(n_fit);
            n_fit += 1;
        }
        for extra in 1..=3 {
            let items: Vec<(Key, Vec<u8>)> = (0..n_fit + extra)
                .map(|i| (Key::new(i as u64, TY, 0), alloc::vec![7u8; shape(i)]))
                .collect();
            let total: usize = items.iter().map(|(_, v)| LEAF_ENTRY + v.len()).sum();
            let node = Node {
                body: Body::Leaf(items),
                ..Node::new_leaf(FIRST_SUBVOL, Key::MIN, None)
            };
            assert!(!node.fits());
            // The last leaf of a tree: most of it stays together.
            let parts = super::store::split_node(node.try_clone().unwrap()).unwrap();
            let sizes: Vec<usize> = parts.iter().map(|p| p.used_bytes() - HEADER_LEN).collect();
            assert!(parts.iter().all(|p| p.fits() && !p.is_empty()));
            assert_eq!(sizes.iter().sum::<usize>(), total);
            if shape(0) <= 53 && si < 3 {
                assert!(sizes.len() == 2 && sizes[0] >= cap * 4 / 5, "{sizes:?}");
                assert!(sizes[1] >= cap / 7, "{sizes:?}");
            }
            let node = Node {
                high: Some(Key::MAX),
                ..node
            };
            let parts = super::store::split_node(node).unwrap();
            let sizes: Vec<usize> = parts.iter().map(|p| p.used_bytes() - HEADER_LEN).collect();
            assert!(parts.iter().all(|p| p.fits() && !p.is_empty()));
            let biggest = (0..n_fit + extra)
                .map(|i| LEAF_ENTRY + shape(i))
                .max()
                .unwrap();
            // Small items: the fewest parts that hold the bytes (2 here).
            if biggest <= cap / 8 {
                assert_eq!(
                    parts.len(),
                    total.div_ceil(cap).max(2),
                    "shape {si} +{extra}: {total} bytes split as {sizes:?}"
                );
            }
            // Every shape: parts are near-equal shares, so no part is a
            // near-empty remainder (each within one item of total / parts).
            let share = total / parts.len();
            assert!(
                sizes.iter().all(|&z| z + biggest >= share),
                "shape {si} +{extra}: unbalanced split {sizes:?}"
            );
        }
    }
}

/// Insert-only trees (random and ascending keys, uniform and mixed sizes,
/// across commits): no leaf is ever below the merge threshold.
#[test]
fn insert_only_trees_keep_every_leaf_at_least_a_quarter_full() {
    for (case, ascending, mixed) in [(0, false, false), (1, true, false), (2, false, true)] {
        let mut s = fresh(8192, 1024);
        let mut rng = Rng(0x5eed_0000 + case);
        let mut next = 0u64;
        for round in 0..20 {
            s.begin().unwrap();
            for _ in 0..150 {
                let obj = if ascending {
                    next += 1;
                    next
                } else {
                    rng.below(1 << 40)
                };
                let len = if mixed { rng.below(400) as usize } else { 53 };
                s.insert(FIRST_SUBVOL, Key::new(obj, TY, 0), &alloc::vec![3u8; len])
                    .unwrap();
            }
            s.commit((3000 + round, 0)).unwrap();
        }
        assert_clean(&mut s);
        let (leaves, small) = leaf_fill(&mut s, FIRST_SUBVOL);
        assert!(leaves > 20, "case {case}: too few leaves ({leaves})");
        assert!(
            small.is_empty(),
            "case {case}: {} of {leaves} leaves under a quarter full: {small:?}",
            small.len()
        );
        if ascending {
            // 74 bytes for each item: four parts of five are used.
            assert!(leaves <= 3000 * 74 * 5 / 4 / 4000 + 1, "{leaves} leaves");
        }
    }
}

/// New files go to the end of the tree, and data written in order to the end of the
/// checksum tree. Their leaves must not stay half empty.
#[test]
fn trees_filled_in_order_are_dense() {
    let mut v = super::fs_tests::vol(65_536, 4096);
    v.set_durability(super::fs::Durability::Batched {
        max_dirty_nodes: 512,
    })
    .unwrap();
    let root = v.root().unwrap();
    for i in 0..4000 {
        let f = v
            .create(root, std::format!("f{i}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 5000]).unwrap();
    }
    v.commit_batch().unwrap();
    let (files, _) = leaf_fill(&mut v.store, FIRST_SUBVOL);
    let (sums, _) = leaf_fill(&mut v.store, super::format::CSUM_TREE);
    let (extents, _) = leaf_fill(&mut v.store, super::format::EXTENT_TREE);
    // (705, 17 and 183 when each leaf is cut in the middle.)
    assert!(
        files <= 520 && sums <= 13 && extents <= 120,
        "{files} {sums} {extents}"
    );
}
