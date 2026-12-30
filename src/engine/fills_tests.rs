// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Check and repair of the number of used bytes in the pointers to nodes, and of
//! neighbours that should be one node (REPAIR 2 and 3, step 2; SPACE 5).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_repair_tests::assert_ok;
use super::crypt_store_tests::{assert_clean, create_enc_root_flags, tamper};
use super::format::*;
use super::fs::{FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, InodeRef, RepairOptions, Volume};
use super::fs_tests::vol;
use super::node::Body;
use super::store::{BackRef, tag_tree_id};
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

/// Every second block of a file, so that each one is an extent.
fn scattered(v: &mut Vol, name: &[u8], n: u64) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name, 0o644).unwrap();
    for i in 0..n {
        v.write_at(f, i * 2 * BLOCK as u64, &[(i % 250) as u8 + 1; BLOCK])
            .unwrap();
    }
    f
}

fn assert_scattered(v: &mut Vol, f: InodeRef, n: u64) {
    let mut b = [0; BLOCK];
    for i in 0..n {
        assert_eq!(v.read_at(f, i * 2 * BLOCK as u64, &mut b), Ok(BLOCK));
        assert_eq!(b, [(i % 250) as u8 + 1; BLOCK], "block {i}");
    }
}

/// How many bytes the children of the root of `tree` use.
fn children(v: &mut Vol, tree: u64) -> Vec<u16> {
    let root = v.store.root_of(tree).unwrap().block;
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            if let Body::Internal(c) = &n.body
                && b == root
            {
                out.extend(c.iter().map(|c| c.1.fill));
            }
            Ok(())
        })
        .unwrap();
    out
}

fn idle(v: &mut Vol) {
    let log = v.repair(RepairOptions::default()).unwrap();
    assert_ok(&log);
    let odd = |l: &&String| l.contains("used bytes") || l.contains("nodes joined");
    assert!(log.actions.iter().find(odd).is_none(), "{:?}", log.actions);
}

#[test]
fn a_wrong_number_of_used_bytes_is_found_and_corrected() {
    let mut v = vol(16_384, 2048);
    let f = scattered(&mut v, b"plain", 250);
    let root = v.root().unwrap();
    let long = v.create(root, b"long", 0o644).unwrap();
    v.write_at(long, 0, &alloc::vec![9; 3000 * BLOCK]).unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    let (enc, key) = create_enc_root_flags(&mut v, b"vault", 0x33, 9, 0);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let g = scattered(&mut v, b"secret", 250);
    v.select_subvol(FIRST_SUBVOL).unwrap();
    idle(&mut v);
    let trees = [
        EXTENT_TREE,
        CSUM_TREE,
        FIRST_SUBVOL,
        snap,
        enc,
        tag_tree_id(enc),
    ];
    let mut wrong = 0;
    for tree in trees {
        let before = children(&mut v, tree);
        assert!(before.len() > 1, "tree {tree}: {before:?}");
        for i in [0, before.len() - 1] {
            let is = before[i];
            for says in [0, is + 1, u16::MAX] {
                let ctx = format!("tree {tree}, child {i} uses {is}, says {says}");
                tamper(&mut v, |v| v.store.test_set_fill(tree, i, says).unwrap());
                assert_eq!(children(&mut v, tree)[i], says, "{ctx}");
                let found = v.check().problems;
                assert!(
                    found.iter().any(|p| p.contains("its pointer says")),
                    "{ctx}: {found:?}"
                );
                let log = v.repair(RepairOptions::default()).unwrap();
                assert_ok(&log);
                assert!(log.refused.is_empty(), "{ctx}: {:?}", log.refused);
                idle(&mut v);
                wrong += 1;
                // (The trees of the volume get another shape by the repair.)
                if children(&mut v, tree).len() != before.len() {
                    break;
                }
            }
        }
    }
    assert!(wrong > 20, "{wrong}");
    assert_scattered(&mut v, f, 250);
    v.select_subvol(snap).unwrap();
    assert_scattered(&mut v, f, 250);
    v.select_subvol(enc).unwrap();
    assert_scattered(&mut v, g, 250);
    assert_clean(&mut v);
}

/// Neighbours that fit together stay apart if one of them cannot be read at the time. As
/// soon as it can, the check tells it and a repair joins them.
#[test]
fn neighbours_that_should_be_one_node_are_joined() {
    let mut v = vol(16_384, 2048);
    let f = scattered(&mut v, b"f", 400);
    // Leaves with nothing but blocks of the file, and which.
    let leaves = |v: &mut Vol| {
        let maps = v.extent_maps();
        let place = |k: &Key| match maps.data_extents.get(&k.objectid)?.1 {
            BackRef::Data { ino, offset, .. } if ino == f.ino => Some(offset),
            _ => None,
        };
        let mut leaves = Vec::new();
        v.store
            .walk(EXTENT_TREE, &mut |b, n| {
                if let Body::Leaf(items) = &n.body
                    && let Some(places) = items
                        .iter()
                        .map(|x| place(&x.0))
                        .collect::<Option<Vec<_>>>()
                {
                    leaves.push((b, places));
                }
                Ok(())
            })
            .unwrap();
        leaves
    };
    let punch = |v: &mut Vol, from: u64, last: u64| {
        let len = last + BLOCK as u64 - from;
        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, from, len)
            .unwrap();
        from..last + BLOCK as u64
    };
    // The last one half empty.
    let full = leaves(&mut v).pop().unwrap().1;
    let half = punch(&mut v, full[full.len() / 2], *full.last().unwrap());
    let leaves = leaves(&mut v);
    let [.., other, left, right] = &leaves[..] else {
        panic!("{leaves:?}");
    };
    v.set_cache_limit(0);
    let good = [other.0, right.0].map(|b| {
        let mut good = [0; BLOCK];
        v.store.dev.read_block(b, &mut good).unwrap();
        v.store.dev.write_block(b, &[7; BLOCK]).unwrap();
        (b, good)
    });
    let most = punch(&mut v, left.1[1], *left.1.last().unwrap());
    for (b, good) in good {
        v.store.dev.write_block(b, &good).unwrap();
    }

    let apart = |v: &mut Vol| {
        let found = v.check().problems;
        found.iter().filter(|p| p.contains("should be one")).count()
    };
    let nodes = |v: &mut Vol| {
        let mut n = 0;
        let count = &mut |_, _: &_| {
            n += 1;
            Ok(())
        };
        v.store.walk(EXTENT_TREE, count).unwrap();
        n
    };
    let before = nodes(&mut v);
    assert!(apart(&mut v) > 0);
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.actions.iter().any(|l| l.contains("nodes joined")));
    assert_eq!(apart(&mut v), 0);
    assert!(nodes(&mut v) < before);
    assert_clean(&mut v);
    idle(&mut v);
    let mut b = [0; BLOCK];
    for i in 0..400 {
        let at = i * 2 * BLOCK as u64;
        assert_eq!(v.read_at(f, at, &mut b), Ok(BLOCK));
        let hole = most.contains(&at) || half.contains(&at);
        assert_eq!(
            b,
            [if hole { 0 } else { (i % 250) as u8 + 1 }; BLOCK],
            "block {i}"
        );
    }
}
