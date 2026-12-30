// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Volumes whose extents are small and scattered: the space trees are large,
//! and one small change copies most of them.

use crate::engine::fs::Class;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::tests::Rng;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const BLOCKS: u64 = 16_384;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;

/// A volume full of single blocks. Its reserve is 1 % as on a large volume;
/// a small one has more, and hides the problem.
fn aged(mode: Durability, seed: u64) -> (Volume<MemoryDisk>, InodeRef, u64) {
    let mut v = vol(BLOCKS as usize, 1024);
    v.store.committed.reserve_blocks = BLOCKS / 100;
    v.set_durability(mode).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    // Every second block of the file, so that no two of them are one extent.
    let mut n = 0;
    while v
        .write_at(f, 2 * n * BLOCK as u64, &[n as u8 | 1; BLOCK])
        .is_ok()
    {
        n += 1;
    }
    v.sync().unwrap();
    let mut rng = Rng(seed);
    for at in (0..n).step_by(16) {
        v.fallocate(f, PUNCH, 2 * at * BLOCK as u64, BLOCK as u64)
            .unwrap();
    }
    v.sync().unwrap();
    for _ in 0..n / 20 {
        let at = 2 * (rng.next() % n) * BLOCK as u64;
        match v.write_at(f, at, &[7; BLOCK]) {
            Ok(_) | Err(NxfsError::NoSpace) => {}
            Err(e) => panic!("{e:?}"),
        }
    }
    v.sync().unwrap();
    (v, f, n)
}

const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 2048,
};

/// Writes until the volume is full: a batch that was accepted is never lost.
#[test]
fn a_full_aged_volume_keeps_its_batches() {
    for seed in 1..3 {
        let (mut v, _, _) = aged(BATCHED, seed);
        let root = v.root().unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        let mut want: Vec<u8> = Vec::new();
        for len in [64 * BLOCK, 8 * BLOCK, BLOCK] {
            loop {
                let data = vec![want.len() as u8 ^ (want.len() >> 12) as u8 | 1; len];
                match v.write_at(g, want.len() as u64, &data) {
                    Ok(k) => want.extend_from_slice(&data[..k]),
                    Err(e) => {
                        assert_eq!(e, NxfsError::NoSpace, "seed {seed}");
                        break;
                    }
                }
            }
            v.sync().unwrap_or_else(|e| panic!("seed {seed}: {e:?}"));
        }
        assert!(want.len() > 256 * BLOCK, "seed {seed}: {}", want.len());
        let mut have = vec![0; want.len()];
        v.read_at(g, 0, &mut have).unwrap();
        assert!(have == want, "seed {seed}");
        clean(&mut v);
    }
}

/// Everything can be deleted on a full aged volume, also what a snapshot has,
/// and then the snapshot, and then there is room again.
#[test]
fn a_full_aged_volume_can_be_emptied() {
    for mode in [Durability::PerCall, BATCHED] {
        let (mut v, f, n) = aged(mode, 3);
        let root = v.root().unwrap();
        // Room for the snapshot, and for some blocks that only the file has.
        for at in (1..n).step_by(8) {
            v.fallocate(f, PUNCH, 2 * at * BLOCK as u64, BLOCK as u64)
                .unwrap();
        }
        v.sync().unwrap();
        let snap = v.snapshot(b"snap", true).unwrap();
        let mut i = 0;
        while v.write_at(f, 2 * i * BLOCK as u64, &[9; BLOCK]).is_ok() {
            i += 1;
        }
        assert!(i > 100, "{mode:?}: {i}");
        let free = |v: &Volume<MemoryDisk>| v.statfs().0 - v.statfs().1;
        let step = |v: &mut Volume<MemoryDisk>, what: &str, r: Result<()>| {
            r.and_then(|()| v.sync())
                .unwrap_or_else(|e| panic!("{mode:?}: {what}, {} free: {e:?}", free(v)));
        };
        for at in [2, 3, 5, n - 3] {
            let r = v.fallocate(f, PUNCH, 2 * at * BLOCK as u64, BLOCK as u64);
            step(&mut v, "punch", r);
        }
        let r = v.truncate(f, n * BLOCK as u64);
        step(&mut v, "truncate", r);
        let r = v.unlink(root, b"f");
        step(&mut v, "unlink", r);
        let r = v.delete_subvol(snap);
        step(&mut v, "delete the snapshot", r);
        assert!(v.statfs().1 < 100, "{mode:?}: {:?}", v.statfs());
        clean(&mut v);
    }
}

/// The numbers in the slot are the ones that the check finds.
#[test]
fn the_nodes_of_the_volume_trees_are_counted_right() {
    let (mut v, f, n) = aged(BATCHED, 4);
    let mut rng = Rng(5);
    for i in 0..600u64 {
        let at = 2 * (rng.next() % n) * BLOCK as u64;
        let r = match rng.next() % 4 {
            0 => v.fallocate(f, PUNCH, at, (rng.next() % 40 + 1) * 4096),
            1 => v.truncate(f, 2 * n * BLOCK as u64 - (rng.next() % 100) * 4096),
            _ => v.write_at(f, at, &[i as u8; 3 * BLOCK]).map(|_| ()),
        };
        assert!(matches!(r, Ok(()) | Err(NxfsError::NoSpace)), "{i}: {r:?}");
        if i % 60 == 0 {
            v.sync().unwrap();
            clean(&mut v);
        }
    }
    v.sync().unwrap();
    clean(&mut v);
    let full = v.store.committed.counts;
    assert!(full.nodes[1] > 10 && full.extents > n / 2, "{full:?}");
    v.truncate(f, 0).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    let empty = v.store.committed.counts;
    assert!(empty.nodes[1] < 4 && empty.extents < 20, "{empty:?}");
    // One count that is wrong is a finding.
    v.store.committed.counts.nodes[3] += 1;
    v.store.committed.counts.extents -= 1;
    v.store.committed.counts.heights[0] = 0;
    let said = v.check().problems;
    let slot = said.iter().filter(|p| p.starts_with("commit slot: "));
    assert_eq!((slot.count(), said.len()), (3, 3), "{said:?}");
}

/// Where a snapshot has every block, such deletions free nothing. They stop before
/// they use up what the deletion of the snapshot needs.
#[test]
fn deletions_that_free_nothing_leave_room_for_the_snapshot() {
    let (mut v, f, n) = aged(Durability::PerCall, 7);
    for at in (1..n).step_by(8) {
        v.fallocate(f, PUNCH, 2 * at * BLOCK as u64, BLOCK as u64)
            .unwrap();
    }
    v.sync().unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    let mut own = 0;
    while v.write_at(f, 2 * own * BLOCK as u64, &[9; BLOCK]).is_ok() {
        own += 1;
    }
    let d = v.unmount().unwrap();
    let mut v = Volume::mount(d, false, (2, 0)).unwrap();
    v.store.committed.reserve_blocks = BLOCKS / 100;
    let mut rng = Rng(8);
    let mut done = 0;
    for _ in 0..400 {
        let at = 2 * (own + rng.next() % (n - own)) * BLOCK as u64;
        match v.fallocate(f, PUNCH, at, BLOCK as u64) {
            Ok(()) => done += 1,
            Err(e) => assert_eq!(e, NxfsError::NoSpace),
        }
        v.sync().unwrap();
        let (total, used, _) = v.statfs();
        assert!(total - used >= v.store.test_floor(Class::Giving), "{used}");
    }
    assert!(done > 20, "{done}");
    v.delete_subvol(snap).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    v.truncate(f, 0).unwrap();
    v.sync().unwrap();
    clean(&mut v);
}
