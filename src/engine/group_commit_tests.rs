// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Group commit.

use alloc::vec;
use alloc::vec::Vec;

use super::format::RING_SLOTS;
use super::fs::{
    Durability, MIN_RECLAIM_ITEMS_PER_TXN, MountOptions, RECLAIM_ITEMS_PER_TXN, Volume,
};
use super::fs_tests::{clean, vol};
use super::pool::{PoolError, PoolOptions};
use super::store::DISCARD_RANGES_PER_COMMIT;
use super::tests::{HKEY, UUID};
use super::windows_tests::{in_use, peak_of};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, MemoryDisk};

#[test]
fn batch_pending_tracks_the_running_batch() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    assert!(!v.batch_pending());
    v.create(root, b"a", 0o644).unwrap();
    assert!(!v.batch_pending());

    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    assert!(!v.batch_pending());
    v.create(root, b"b", 0o644).unwrap();
    assert!(v.batch_pending());
    v.sync().unwrap();
    assert!(!v.batch_pending());
    clean(&mut v);
}

#[test]
fn unlink_commit_cost_per_call_and_batched() {
    // Per-call: unlink commits removing the name + adding the orphan item,
    // then immediately commits orphan reclamation.
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.open(f).unwrap();
    v.write_at(f, 0, &[0xAB; 4096]).unwrap();
    v.release(f).unwrap();
    let g0 = v.store.generation();
    v.unlink(root, b"f").unwrap();
    // Commit 1 removes the dir entry and records the orphan; commit 2 reclaims the orphan and its 4 KiB extent.
    assert_eq!(v.store.generation() - g0, 2);
    clean(&mut v);

    // Batched: create, write, release, and unlink accumulate without committing until sync().
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let g0 = v.store.generation();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.open(f).unwrap();
    v.write_at(f, 0, &[0xAB; 4096]).unwrap();
    v.release(f).unwrap();
    v.unlink(root, b"f").unwrap();
    assert_eq!(v.store.generation(), g0);
    assert!(v.batch_pending());
    v.sync().unwrap();
    assert!(v.store.generation() > g0);
    assert!(!v.batch_pending());
    clean(&mut v);
}

#[test]
fn packed_reclaim_of_many_small_orphans_uses_few_commits() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();

    for i in 0..200u32 {
        let name = alloc::format!("f{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x55; 4096]).unwrap();
    }
    v.sync().unwrap();

    for i in 0..200u32 {
        let name = alloc::format!("f{i}");
        v.unlink(root, name.as_bytes()).unwrap();
    }
    let g0 = v.store.generation();
    v.sync().unwrap();
    let delta = v.store.generation() - g0;
    let max = 1 + (200 * 3usize).div_ceil(RECLAIM_ITEMS_PER_TXN) as u64 + 1;
    assert!(
        delta <= max,
        "200-file reclaim commits: got {delta}, expected <= {max}"
    );
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

#[test]
fn packed_reclaim_skips_open_orphans() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    v.write_at(a, 0, &[0x11; 4096]).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    v.write_at(b, 0, &[0x22; 4096]).unwrap();
    let c = v.create(root, b"c", 0o644).unwrap();
    v.write_at(c, 0, &[0x33; 4096]).unwrap();

    v.open(a).unwrap();
    v.open(b).unwrap();
    v.open(c).unwrap();
    v.unlink(root, b"a").unwrap();
    v.unlink(root, b"b").unwrap();
    v.unlink(root, b"c").unwrap();
    v.forget_handle(a.ino);
    v.forget_handle(c.ino);

    let g0 = v.store.generation();
    let n = v.reclaim(u64::MAX).unwrap();
    assert_eq!(n, 2);
    assert_eq!(v.store.generation() - g0, 1);
    assert_eq!(v.inode_ref(a.ino), Err(NxfsError::NotFound));
    assert_eq!(v.inode_ref(c.ino), Err(NxfsError::NotFound));
    assert!(v.inode_ref(b.ino).is_ok());
    assert!(v.reclaim_pending().unwrap());

    v.release(b).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

#[test]
fn packed_reclaim_handles_a_huge_orphan_among_small_ones() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();

    for i in 0..10u32 {
        let name = alloc::format!("s{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x22; 4096]).unwrap();
    }
    let big = v.create(root, b"big", 0o644).unwrap();
    for i in 0..(RECLAIM_ITEMS_PER_TXN as u64 * 2 + 5) {
        v.write_at(big, i * 8192, &[(i % 200) as u8 + 1; 4096])
            .unwrap();
    }
    for i in 10..20u32 {
        let name = alloc::format!("s{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x33; 4096]).unwrap();
    }
    v.sync().unwrap();

    for i in 0..10u32 {
        let name = alloc::format!("s{i}");
        v.unlink(root, name.as_bytes()).unwrap();
    }
    v.unlink(root, b"big").unwrap();
    for i in 10..20u32 {
        let name = alloc::format!("s{i}");
        v.unlink(root, name.as_bytes()).unwrap();
    }

    let g0 = v.store.generation();
    v.sync().unwrap();
    let delta = v.store.generation() - g0;
    assert!(
        (3..=10).contains(&delta),
        "unexpected generation delta {delta}"
    );
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

#[test]
fn reclaim_budget_one_is_one_transaction() {
    let dev = Volume::format_with(MemoryDisk::new(8192), UUID, HKEY, (1000, 0), 1024)
        .unwrap()
        .into_dev();
    let mut v = Volume::mount_with(
        dev,
        false,
        (2000, 0),
        &MountOptions {
            reclaim_on_request: true,
            ..MountOptions::default()
        },
    )
    .unwrap();
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();

    for i in 0..50u32 {
        let name = alloc::format!("f{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x44; 4096]).unwrap();
    }
    v.sync().unwrap();

    for i in 0..50u32 {
        let name = alloc::format!("f{i}");
        v.unlink(root, name.as_bytes()).unwrap();
    }
    v.sync().unwrap();

    let g0 = v.store.generation();
    let n = v.reclaim(1).unwrap();
    assert!(
        n > 1,
        "reclaim(1) should finish multiple small orphans, got {n}"
    );
    assert_eq!(v.store.generation() - g0, 1);

    v.reclaim(u64::MAX).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

fn vol_recording(blocks: usize, group_blocks: u32) -> Volume<MemoryDisk> {
    let mut dev = MemoryDisk::new(blocks);
    dev.record_discards(true);
    let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), group_blocks).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    v
}

fn shuffled_blocks(n: usize, mut seed: u64) -> Vec<usize> {
    let mut out: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let r = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let j = (r % (i as u64 + 1)) as usize;
        out.swap(i, j);
    }
    out
}

#[test]
fn discard_is_capped_per_commit() {
    let mut v = vol_recording(65_536, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let log = v.create(root, b"log", 0o644).unwrap();

    let chunk = vec![0xAA; 64 * BLOCK_SIZE];
    for c in 0..64u64 {
        v.write_at(f, c * 64 * BLOCK_SIZE as u64, &chunk).unwrap();
    }
    v.sync().unwrap();

    let order = shuffled_blocks(4096, 0x9E37_79B9_7F4A_7C15);
    let g_before = v.store.generation();
    for &blk in &order[..3000] {
        v.write_at(f, blk as u64 * BLOCK_SIZE as u64, &[0xBB; BLOCK_SIZE])
            .unwrap();
    }
    v.sync().unwrap();
    assert_eq!(v.store.generation(), g_before + 1);

    let mut total_discarded_blocks = 0u64;
    let mut saw_backlog = false;
    for i in 0..12u64 {
        v.store.dev.discard_log.clear();
        v.write_at(log, i * BLOCK_SIZE as u64, &[0xCC; BLOCK_SIZE])
            .unwrap();
        v.fsync(log).unwrap();
        let ranges = v.store.dev.discard_log.len();
        assert!(
            ranges <= DISCARD_RANGES_PER_COMMIT,
            "commit {i}: discarded {ranges} ranges > cap {DISCARD_RANGES_PER_COMMIT}"
        );
        total_discarded_blocks += v.store.dev.discard_log.iter().map(|&(_, c)| c).sum::<u64>();
        if v.store.undiscarded_blocks() > 0 {
            saw_backlog = true;
        }
    }

    assert!(
        saw_backlog,
        "3000 scattered frees should leave an undiscarded backlog across commits"
    );
    assert!(
        total_discarded_blocks + v.store.undiscarded_blocks() >= 3000,
        "discarded ({total_discarded_blocks}) + remaining ({}) < 3000",
        v.store.undiscarded_blocks()
    );
    clean(&mut v);
}

#[test]
fn undiscarded_blocks_are_never_reused_before_discard() {
    let mut v = vol_recording(12288, 1024);
    v.store.dev.zero_discards(true);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();

    let mut expected = [0x11u8; 4096];
    let chunk = vec![0x11u8; 64 * BLOCK_SIZE];
    for c in 0..64u64 {
        v.write_at(f, c * 64 * BLOCK_SIZE as u64, &chunk).unwrap();
    }
    v.sync().unwrap();

    let order = shuffled_blocks(4096, 0xD1B5_4A32_D192_ED03);
    for &blk in &order[..3000] {
        v.write_at(f, blk as u64 * BLOCK_SIZE as u64, &[0x22u8; BLOCK_SIZE])
            .unwrap();
        expected[blk] = 0x22;
    }
    v.sync().unwrap();

    let mut read_buf = vec![0u8; 64 * BLOCK_SIZE];
    for round in 0..40usize {
        for j in 0..64usize {
            let blk = order[(round * 64 + j) % 4096];
            let val = (((round * 7 + blk * 13) % 251) + 1) as u8;
            expected[blk] = val;
            v.write_at(f, blk as u64 * BLOCK_SIZE as u64, &[val; BLOCK_SIZE])
                .unwrap();
        }
        v.fsync(f).unwrap();

        for c in 0..64usize {
            let n = v
                .read_at(f, (c * 64 * BLOCK_SIZE) as u64, &mut read_buf)
                .unwrap();
            assert_eq!(n, 64 * BLOCK_SIZE);
            for j in 0..64usize {
                let blk = c * 64 + j;
                let want = expected[blk];
                let slice = &read_buf[j * BLOCK_SIZE..(j + 1) * BLOCK_SIZE];
                assert!(
                    slice.iter().all(|&b| b == want),
                    "round {round} block {blk}: expected 0x{want:02x}, got 0x{:02x}",
                    slice[0]
                );
            }
        }
    }
    clean(&mut v);
}

#[test]
fn space_pressure_drains_undiscarded() {
    // (So large that all of it is one commit.)
    let mut v = vol_recording(12_288, 512);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let t = v.create(root, b"t", 0o644).unwrap();

    let chunk = vec![0x33u8; 64 * BLOCK_SIZE];
    for c in 0..25u64 {
        v.write_at(f, c * 64 * BLOCK_SIZE as u64, &chunk).unwrap();
    }
    v.sync().unwrap();

    for i in 0..700u64 {
        v.write_at(f, (i * 2) * BLOCK_SIZE as u64, &[0x44u8; BLOCK_SIZE])
            .unwrap();
    }
    v.sync().unwrap();

    for i in 0..3u64 {
        v.write_at(t, i * BLOCK_SIZE as u64, &[0x55u8; BLOCK_SIZE])
            .unwrap();
        v.fsync(t).unwrap();
    }
    assert!(
        v.store.undiscarded_blocks() > 0,
        "expected undiscarded backlog before space pressure"
    );

    let more = v.create(root, b"more", 0o644).unwrap();
    let extra = vec![0x66u8; 50 * BLOCK_SIZE];
    let mut at = 0;
    while let Ok(n) = v.write_at(more, at, &extra) {
        at += n as u64;
    }
    assert!(at > 9000 * BLOCK_SIZE as u64, "{at}");
    v.sync().unwrap();
    assert_eq!(v.store.undiscarded_blocks(), 0);
    clean(&mut v);
}

#[test]
fn clean_unmount_drops_backlog_and_remounts_clean() {
    let mut v = vol_recording(16384, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let log = v.create(root, b"log", 0o644).unwrap();

    let chunk = vec![0x77u8; 64 * BLOCK_SIZE];
    for c in 0..64u64 {
        v.write_at(f, c * 64 * BLOCK_SIZE as u64, &chunk).unwrap();
    }
    v.sync().unwrap();

    let order = shuffled_blocks(4096, 0x517C_C1B7_2722_0A95);
    for &blk in &order[..3000] {
        v.write_at(f, blk as u64 * BLOCK_SIZE as u64, &[0x88u8; BLOCK_SIZE])
            .unwrap();
    }
    v.sync().unwrap();

    for i in 0..3u64 {
        v.write_at(log, i * BLOCK_SIZE as u64, &[0x99u8; BLOCK_SIZE])
            .unwrap();
        v.fsync(log).unwrap();
    }
    assert!(
        v.store.undiscarded_blocks() > 0,
        "expected undiscarded backlog before clean unmount"
    );

    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    clean(&mut v);
}

#[test]
fn reclaim_items_per_txn_validation_and_getter() {
    assert_eq!(
        MountOptions::default().reclaim_items_per_txn,
        RECLAIM_ITEMS_PER_TXN
    );
    assert_eq!(MIN_RECLAIM_ITEMS_PER_TXN, 4);

    let seed = vol(4096, 1024).unmount().unwrap();
    for bad in [0usize, 1, 2, 3] {
        let opts = MountOptions {
            reclaim_items_per_txn: bad,
            ..MountOptions::default()
        };
        assert!(matches!(
            Volume::mount_with(seed.clone(), false, (2000, 0), &opts),
            Err(NxfsError::Invalid)
        ));
        let pool = Volume::mount_pool_with(
            Vec::<MemoryDisk>::new(),
            (2000, 0),
            &opts,
            &PoolOptions::default(),
        );
        assert_eq!(pool.err(), Some(PoolError::Fs(NxfsError::Invalid)));
    }

    let opts_16 = MountOptions {
        reclaim_items_per_txn: 16,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(seed, false, (2000, 0), &opts_16).unwrap();
    assert_eq!(v.reclaim_items_per_txn(), 16);

    for bad in [0usize, 3] {
        assert_eq!(v.set_reclaim_items_per_txn(bad), Err(NxfsError::Invalid));
        assert_eq!(v.reclaim_items_per_txn(), 16);
    }

    v.set_reclaim_items_per_txn(MIN_RECLAIM_ITEMS_PER_TXN)
        .unwrap();
    assert_eq!(v.reclaim_items_per_txn(), MIN_RECLAIM_ITEMS_PER_TXN);

    v.set_reclaim_items_per_txn(RECLAIM_ITEMS_PER_TXN).unwrap();
    assert_eq!(v.reclaim_items_per_txn(), RECLAIM_ITEMS_PER_TXN);
    clean(&mut v);
}

#[test]
fn reclaim_items_per_txn_min_4_drains_without_livelock() {
    let base = vol(16_384, 4096).unmount().unwrap();
    let opts = MountOptions {
        reclaim_on_request: true,
        reclaim_items_per_txn: MIN_RECLAIM_ITEMS_PER_TXN,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(base, false, (2000, 0), &opts).unwrap();
    assert_eq!(v.reclaim_items_per_txn(), 4);
    let root = v.root().unwrap();

    let kept = v.create(root, b"kept", 0o644).unwrap();
    v.write_at(kept, 0, &[0x11; 4096]).unwrap();

    // Open+truncated+unlinked orphan with a multi-extent tail.
    let to = v.create(root, b"trunc_orphan", 0o644).unwrap();
    v.open(to).unwrap();
    for i in 0..14u64 {
        v.write_at(to, i * 8192, &[0x22; 4096]).unwrap();
    }
    v.truncate(to, 0).unwrap();
    v.unlink(root, b"trunc_orphan").unwrap();
    v.release(to).unwrap();

    // Regular file with a marked tail (> 4 extents).
    let tail = v.create(root, b"tail_file", 0o644).unwrap();
    for i in 0..14u64 {
        v.write_at(tail, i * 8192, &[0x33; 4096]).unwrap();
    }
    v.truncate(tail, 0).unwrap();

    // Multi-extent closed orphan.
    let big_o = v.create(root, b"big_orphan", 0o644).unwrap();
    for i in 0..15u64 {
        v.write_at(big_o, i * 8192, &[0x44; 4096]).unwrap();
    }
    v.unlink(root, b"big_orphan").unwrap();

    // Packed small orphans across > 1 txn at limit 4.
    for i in 0..12u32 {
        let name = alloc::format!("small_{i:02}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x55; 4096]).unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
    }

    // Pending subvolume drop with > 4 items.
    let snap = v.snapshot(b"snap_drop", false).unwrap();
    for i in 0..10u32 {
        let name = alloc::format!("live_{i:02}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[0x66; 4096]).unwrap();
    }
    v.write_at(kept, 0, &[0x77; 4096]).unwrap();
    v.delete_subvol(snap).unwrap();

    assert!(v.reclaim_pending().unwrap());
    let mut steps = 0usize;
    while v.reclaim_pending().unwrap() {
        let gen_before = v.store.generation();
        let _ = v.reclaim(1).unwrap();
        assert!(
            v.store.generation() > gen_before,
            "reclaim(1) made no commit progress at step {steps}"
        );
        steps += 1;
        assert!(steps < 256, "reclaim livelocked at reclaim_items_per_txn=4");
    }
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

#[test]
fn reclaim_items_per_txn_bounds_heap_with_sibling_volumes() {
    // Two live sibling rw volumes sharing the same address space / heap tracker.
    let mut sib1 = vol(4096, 1024);
    let r1 = sib1.root().unwrap();
    for i in 0..16u32 {
        let f = sib1
            .create(r1, alloc::format!("s1_{i}").as_bytes(), 0o644)
            .unwrap();
        sib1.write_at(f, 0, &[0xA1; 3000]).unwrap();
    }
    let mut sib2 = vol(4096, 1024);
    let r2 = sib2.root().unwrap();
    for i in 0..16u32 {
        let f = sib2
            .create(r2, alloc::format!("s2_{i}").as_bytes(), 0o644)
            .unwrap();
        sib2.write_at(f, 0, &[0xB2; 3000]).unwrap();
    }

    // Target fixture: populated multi-leaf namespace + scattered orphans + multi-extent orphan.
    let base = {
        let mut v = Volume::mount_with(
            vol(24_576, 4096).unmount().unwrap(),
            false,
            (1500, 0),
            &MountOptions {
                reclaim_on_request: true,
                ..MountOptions::default()
            },
        )
        .unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        for i in 0..1200u32 {
            let f = v
                .create(root, alloc::format!("f{i:04}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &[i as u8; 3000]).unwrap();
        }
        let frag = v.create(root, b"frag", 0o644).unwrap();
        for i in 0..180u64 {
            v.write_at(frag, i * 8192, &[0xCD; 4096]).unwrap();
        }
        v.sync().unwrap();

        v.unlink(root, b"frag").unwrap();
        for idx in 0..240u32 {
            let name = alloc::format!("f{:04}", idx * 5);
            v.unlink(root, name.as_bytes()).unwrap();
        }
        v.sync().unwrap();
        assert!(v.reclaim_pending().unwrap());
        v.unmount().unwrap()
    };

    for n in [8usize, 16, RECLAIM_ITEMS_PER_TXN] {
        let opts = MountOptions {
            cache_limit: 64,
            reclaim_on_request: true,
            reclaim_items_per_txn: n,
            ..MountOptions::default()
        };
        let mut v = Volume::mount_with(base.clone(), false, (3000, 0), &opts).unwrap();
        let mut max_peak = 0usize;
        let mut steps = 0usize;
        while v.reclaim_pending().unwrap() {
            let (_, pk) = peak_of(|| v.reclaim(1).unwrap());
            max_peak = max_peak.max(pk);
            steps += 1;
            assert!(steps < 512, "reclaim(n={n}) exceeded 512 steps");
        }
        std::println!(
            "RECLAIM_HEAP n={n} cache_limit=64 max_peak={max_peak} B ({:.1} KiB) steps={steps}",
            max_peak as f64 / 1024.0
        );
        if n <= 16 {
            assert!(
                max_peak < 400 * 1024,
                "reclaim(1) peak heap at n={n} exceeded 400 KiB: {max_peak} B"
            );
        }
        assert_eq!(sib1.root().unwrap().ino, sib1.root().unwrap().ino);
        assert_eq!(sib2.root().unwrap().ino, sib2.root().unwrap().ino);
        clean(&mut v);
    }
}

/// The kernel module takes many items in one reclaim transaction. Where a
/// snapshot shares the leaves, each item can change the reference counts of
/// all extents in its leaf: `set_reclaim_blocks_per_txn` ends it in time.
#[test]
fn many_reclaimed_items_with_shared_leaves_are_bounded() {
    let opts = MountOptions {
        cache_limit: 1024,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(
        vol(65_536, 4096).unmount().unwrap(),
        false,
        (1500, 0),
        &opts,
    )
    .unwrap();
    let batched = Durability::Batched {
        max_dirty_nodes: 2048,
    };
    v.set_durability(batched).unwrap();
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..6000u32 {
        let f = v
            .create(root, alloc::format!("f{i:04}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 4096]).unwrap();
        files.push(f);
    }
    v.snapshot(b"s", true).unwrap();
    // One file in each leaf, about.
    for i in (0..6000u32).step_by(20) {
        v.unlink(root, alloc::format!("f{i:04}").as_bytes())
            .unwrap();
    }
    v.sync().unwrap();
    let base = v.unmount().unwrap();
    let run = |changes: Option<usize>| {
        let mut v = Volume::mount_with(base.clone(), false, (3000, 0), &opts).unwrap();
        v.set_reclaim_items_per_txn(2048).unwrap();
        v.set_reclaim_blocks_per_txn(changes);
        let (mut peak, mut steps) = (0, 0);
        while v.reclaim_pending().unwrap() {
            peak = peak.max(peak_of(|| v.reclaim(1).unwrap()).1);
            steps += 1;
            assert!(steps < 512, "{changes:?}");
        }
        clean(&mut v);
        let free = v.statfs().1;
        std::println!("RECLAIM_BLOCKS {changes:?} peak={peak} B steps={steps} free={free}");
        (peak, steps)
    };
    let (all, one) = run(None);
    let (some, more) = run(Some(512));
    assert!(
        more > one && some * 3 < all * 2,
        "{some} of {all}, {more} steps"
    );
}

#[test]
fn live_heap_per_mounted_volume_scaling() {
    let measure_mount =
        |dev: MemoryDisk, ro: bool, opts: &MountOptions| -> (Volume<MemoryDisk>, usize) {
            let before = in_use();
            let v = Volume::mount_with(dev, ro, (5000, 0), opts).unwrap();
            let live = in_use().saturating_sub(before);
            (v, live)
        };

    // 1. Volume size scaling (clean unmount -> ro vs rw).
    for (blocks, group) in [(4_096usize, 1_024u32), (16_384, 4_096), (65_536, 4_096)] {
        let disk = {
            let mut v = vol(blocks, group);
            let root = v.root().unwrap();
            for i in 0..20u32 {
                let f = v
                    .create(root, alloc::format!("s{i:02}").as_bytes(), 0o644)
                    .unwrap();
                v.write_at(f, 0, &[i as u8; 2048]).unwrap();
            }
            v.unmount().unwrap()
        };
        let def = MountOptions::default();
        let (v_ro, ro_live) = measure_mount(disk, true, &def);
        let ro_cache = v_ro.cache_bytes();
        let disk = v_ro.into_dev();
        let (v_rw, rw_live) = measure_mount(disk, false, &def);
        let rw_cache = v_rw.cache_bytes();
        let older = v_rw.store.older_slot_generations().len();
        std::println!(
            "LIVE_HEAP size blocks={blocks} ro={ro_live} B (cache={ro_cache}) rw={rw_live} B (cache={rw_cache}, older_slots={older})"
        );
        assert!(rw_live < 128 * 1024, "clean rw live heap grew: {rw_live} B");
        drop(v_rw);
    }

    // 2. Clean vs active ring (low vs heavy churn across RING_SLOTS commits).
    let populated = {
        let mut v = vol(16_384, 4_096);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        for i in 0..200u32 {
            let f = v
                .create(root, alloc::format!("f{i:03}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &[i as u8; 3000]).unwrap();
        }
        v.sync().unwrap();
        v.unmount().unwrap()
    };

    let low_churn = {
        let mut v = Volume::mount(populated.clone(), false, (2000, 0)).unwrap();
        let root = v.root().unwrap();
        let f = v.lookup(root, b"f000").unwrap();
        for round in 0..RING_SLOTS as u8 {
            v.write_at(f, 0, &[round; 4096]).unwrap();
        }
        v.into_dev()
    };

    let heavy_churn = {
        let mut v = Volume::mount(populated.clone(), false, (2000, 0)).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        for round in 0..RING_SLOTS as u32 {
            let base = round * 25;
            for i in base..base + 25 {
                let name = alloc::format!("f{:03}", i % 200);
                let f = v.lookup(root, name.as_bytes()).unwrap();
                v.write_at(f, 0, &[round as u8; 8192]).unwrap();
            }
            v.sync().unwrap();
        }
        v.into_dev()
    };

    let def = MountOptions::default();
    for (label, img) in [
        ("clean_200", populated.clone()),
        ("active_low_churn", low_churn),
        ("active_heavy_churn", heavy_churn.clone()),
    ] {
        let (v_ro, ro_live) = measure_mount(img.clone(), true, &def);
        let ro_cache = v_ro.cache_bytes();
        drop(v_ro);
        let (v_rw, rw_live) = measure_mount(img, false, &def);
        let rw_cache = v_rw.cache_bytes();
        let older = v_rw.store.older_slot_generations().len();
        std::println!(
            "LIVE_HEAP state={label:<18} ro={ro_live} B (cache={ro_cache}) rw={rw_live} B (cache={rw_cache}) delta_rw_minus_ro={} B older_slots={older}",
            rw_live.saturating_sub(ro_live),
        );
        drop(v_rw);
    }

    // Drain active ring by making RING_SLOTS tiny clean commits (or unmounting cleanly).
    {
        let mut v = Volume::mount(heavy_churn.clone(), false, (3000, 0)).unwrap();
        let root = v.root().unwrap();
        let touch = v.create(root, b"ring_adv", 0o644).unwrap();
        for r in 0..RING_SLOTS as u8 {
            v.write_at(touch, 0, &[r; 64]).unwrap();
        }
        let img = v.unmount().unwrap();
        let (v_rw, after_clear) = measure_mount(img, false, &def);
        let cache = v_rw.cache_bytes();
        std::println!("LIVE_HEAP state=after_ring_clear   rw={after_clear} B (cache={cache})");
        drop(v_rw);
    }

    // 3. Node cache cap scaling (at mount and warm after reading 200 files).
    for (label, opts) in [
        (alloc::format!("default(cap={})", def.cache_limit), def),
        (
            "cache_limit=64".into(),
            MountOptions {
                cache_limit: 64,
                ..def
            },
        ),
        (
            "cache_bytes=64KiB".into(),
            MountOptions {
                cache_bytes: Some(64 * 1024),
                ..def
            },
        ),
    ] {
        let img = heavy_churn.clone();
        let before = in_use();
        let mut v = Volume::mount_with(img, false, (4000, 0), &opts).unwrap();
        let at_mount = in_use().saturating_sub(before);
        let mount_cache = v.cache_bytes();
        let root = v.root().unwrap();
        let mut buf = [0u8; 64];
        for i in 100..200u32 {
            let f = v
                .lookup(root, alloc::format!("f{i:03}").as_bytes())
                .unwrap();
            let _ = v.read_at(f, 0, &mut buf).unwrap();
        }
        let warm = in_use().saturating_sub(before);
        let warm_cache = v.cache_bytes();
        std::println!(
            "LIVE_HEAP cache={label:<22} at_mount={at_mount} B (cache={mount_cache}) warm_reads={warm} B (cache={warm_cache})"
        );
        drop(v);
    }

    // 4. Higher deferred-free set scaling: multi-leaf / 1,200-block churn across RING_SLOTS commits.
    let populated_big = {
        let mut v = vol(24_576, 4_096);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        for i in 0..800u32 {
            let f = v
                .create(root, alloc::format!("b{i:03}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &[i as u8; 3000]).unwrap();
        }
        v.sync().unwrap();
        v.unmount().unwrap()
    };
    let big_churn = {
        let mut v = Volume::mount(populated_big, false, (2000, 0)).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        for round in 0..RING_SLOTS as u32 {
            let base = (round % 4) * 200;
            for i in base..base + 200 {
                let name = alloc::format!("b{i:03}");
                let f = v.lookup(root, name.as_bytes()).unwrap();
                v.write_at(f, 0, &[round as u8; 4096]).unwrap();
            }
            v.sync().unwrap();
        }
        v.into_dev()
    };
    {
        let img = big_churn.clone();
        let (v_ro, big_ro) = measure_mount(img, true, &def);
        let ro_cache = v_ro.cache_bytes();
        drop(v_ro);
        let img = big_churn.clone();
        let (v_rw, big_rw) = measure_mount(img, false, &def);
        let rw_cache = v_rw.cache_bytes();
        std::println!(
            "LIVE_HEAP state=active_800f_churn  ro={big_ro} B (cache={ro_cache}) rw={big_rw} B (cache={rw_cache}) delta_rw_minus_ro={} B",
            big_rw.saturating_sub(big_ro),
        );
        drop(v_rw);
    }

    // 5. Three concurrent rw mounted volumes (linear scaling check).
    let single_img = big_churn.clone();
    let (single_v, single_rw) = measure_mount(single_img, false, &def);
    drop(single_v);

    let imgs = (big_churn.clone(), big_churn.clone(), big_churn);
    let before = in_use();
    let v1 = Volume::mount_with(imgs.0, false, (5000, 0), &def).unwrap();
    let v2 = Volume::mount_with(imgs.1, false, (5000, 0), &def).unwrap();
    let v3 = Volume::mount_with(imgs.2, false, (5000, 0), &def).unwrap();
    let three_live = in_use().saturating_sub(before);
    std::println!(
        "LIVE_HEAP concurrent_3_rw={three_live} B (single_rw={single_rw} B, ratio={:.2}x)",
        three_live as f64 / single_rw.max(1) as f64
    );
    assert!(
        three_live <= 3 * single_rw + 16 * 1024,
        "3 concurrent rw volumes exceeded linear scaling: {three_live} vs 3*{single_rw}"
    );
    drop((v1, v2, v3));
}
