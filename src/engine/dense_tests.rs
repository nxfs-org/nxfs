// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The last leaf of a tree is cut 5 : 1, so what was written in order has full leaves.
//! Then each later change of an item in the middle can split one. What SPACE.md promises
//! has to hold for such trees too, also when the volume is full.

use alloc::format;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::node::{Body, HEADER_LEN, LEAF_ENTRY, Node};
use super::tests::Shard;
use crate::error::NxfsError;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Leaves and items of a tree.
fn shape(v: &mut Volume<crate::storage::MemoryDisk>, tree: u64) -> (usize, usize) {
    let (mut leaves, mut items) = (0, 0);
    v.store
        .walk(tree, &mut |_, n| {
            if let Body::Leaf(x) = &n.body {
                leaves += 1;
                items += x.len();
            }
            Ok(())
        })
        .unwrap();
    (leaves, items)
}

/// Fill in order to the last block, change things on the full volume, then delete all.
fn one(seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let blocks = [3000, 9000, 20_000][(seed % 3) as usize];
    let mut v = vol(blocks, [1024, 4096][(seed / 3 % 2) as usize]);
    let base = v.statfs().1;
    let mode = match seed / 6 % 3 {
        0 => Durability::Batched {
            max_dirty_nodes: 64,
        },
        1 => Durability::Batched {
            max_dirty_nodes: 100_000,
        },
        _ => Durability::PerCall,
    };
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 512,
    })
    .unwrap();
    let root = v.root().unwrap();
    let what = format!("seed {seed}");
    let mut files = Vec::new();
    // Pieces in order: each write makes an extent of its own.
    let most = [1u64, 1, 4, 12][rng.below(4) as usize];
    let mut full = 0;
    let mut i = 0;
    while full < 3 {
        i += 1;
        let name = format!("file{i:07}");
        let f = match v.create(root, name.as_bytes(), 0o644) {
            Ok(f) => f,
            Err(NxfsError::NoSpace) => {
                full += 1;
                continue;
            }
            Err(e) => panic!("{what}: {e:?}"),
        };
        files.push((name, f));
        for k in 0..1 + rng.below(most) {
            match v.write_at(f, k * 4096, &[i as u8; 4096]) {
                Ok(_) => {}
                Err(NxfsError::NoSpace) => full += 1,
                Err(e) => panic!("{what}: {e:?}"),
            }
        }
    }
    v.sync().unwrap();
    clean(&mut v);
    let (l0, n0) = shape(&mut v, EXTENT_TREE);
    v.set_durability(mode).unwrap();
    // On the full volume.
    for step in 0..400u64 {
        let f = files[rng.below(files.len() as u64) as usize].1;
        let r = match rng.below(6) {
            0..3 => v.write_at(f, 0, &[step as u8; 4096]).map(|_| ()),
            3 => v.set_xattr(f, b"user.x", &[7; 40], 0),
            4 => v
                .setattr(f, Some(0o600), None, None, None, None)
                .map(|_| ()),
            _ => v.commit_batch(),
        };
        match r {
            Ok(()) | Err(NxfsError::NoSpace) => {}
            Err(e) => panic!("{what} step {step}: {e:?}"),
        }
    }
    v.sync().unwrap_or_else(|e| panic!("{what}: {e:?}"));
    clean(&mut v);
    // Everything can be deleted, in any order, whoever syncs when.
    match rng.below(4) {
        0 => {}
        1 => files.reverse(),
        2 => {
            for k in (1..files.len()).rev() {
                files.swap(k, rng.below(k as u64 + 1) as usize);
            }
        }
        _ => {
            let n = files.len();
            files.sort_by_key(|(name, _)| {
                let k: usize = name[4..].parse().unwrap();
                (k * 53 % 50, k % n)
            });
        }
    }
    let every = [1, 7, 1000][rng.below(3) as usize];
    let (mut least, count) = (0, files.len());
    for (k, (name, _)) in files.iter().enumerate() {
        v.unlink(root, name.as_bytes())
            .unwrap_or_else(|e| panic!("{what}: unlink {k} of {count}: {e:?}"));
        if k % every == 0 {
            v.fsync(root)
                .unwrap_or_else(|e| panic!("{what}: fsync at {k}: {e:?}"));
        }
        if k % (count / 12 + 1) == 0 {
            v.sync()
                .unwrap_or_else(|e| panic!("{what}: sync at {k}: {e:?}"));
            clean(&mut v);
            let (l, n) = shape(&mut v, EXTENT_TREE);
            // SPACE 5: the leaves alone are fewer than all nodes.
            assert!(l <= n / 18 + 2, "{what}: {l} leaves, {n} items");
            least = least.max(l);
        }
    }
    v.sync().unwrap();
    v.reclaim(u64::MAX).unwrap();
    clean(&mut v);
    let used = v.statfs().1;
    assert!(used <= base + 8, "{what}: {used} used, {base} before");
    std::eprintln!(
        "{what}: {blocks} blocks, {count} files; extent leaves {l0} for {n0} items, at most {least} later"
    );
}

#[test]
fn a_full_volume_with_dense_trees_can_be_emptied() {
    for seed in 0..18 {
        one(seed);
    }
}

#[test]
#[ignore = "long"]
fn a_full_volume_with_dense_trees_can_be_emptied_long() {
    let mut shard = Shard::new();
    for seed in (100..460).filter(|_| shard.mine()) {
        one(seed);
    }
    shard.report();
}

/// The last leaf is always cut into two that fit, whatever the items are, and those of
/// the extent tree need not be joined again.
#[test]
fn the_last_leaf_is_cut_into_two() {
    let mut rng = Rng(77);
    let mut three = 0;
    for round in 0..200_000u64 {
        let most = [40usize, 56, 200, 1967][(round % 4) as usize];
        let mut items = Vec::new();
        let mut used = 0;
        let room = BLOCK - HEADER_LEN;
        while used <= room {
            let len = match round % 8 {
                0..4 => most,
                _ => 1 + rng.below(most as u64) as usize,
            };
            items.push((Key::new(items.len() as u64, 1, 0), alloc::vec![0u8; len]));
            used += LEAF_ENTRY + len;
        }
        let node = Node {
            body: Body::Leaf(items),
            ..Node::new_leaf(EXTENT_TREE, Key::MIN, None)
        };
        let parts = super::store::split_node(node).unwrap();
        assert!(parts.iter().all(|p| p.fits() && !p.is_empty()));
        three += usize::from(parts.len() > 2);
        if parts.len() == 2 {
            let sum: usize = parts.iter().map(|p| usize::from(p.fill())).sum();
            assert!(sum > super::store::JOINED_FILL);
            if round % 4 < 2 && round % 8 < 4 {
                assert!(usize::from(parts[0].fill()) > super::store::JOINED_FILL);
            }
        }
    }
    assert_eq!(three, 0);
}
