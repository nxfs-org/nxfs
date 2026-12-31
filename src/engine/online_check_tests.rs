// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Tests for the pinned, resumable read-only online metadata check.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::create_enc_root;
use super::fallible::test_fail_allocations;
use super::format::{
    BLOCK, CSUM_TREE, EXTENT_TREE, FIRST_SUBVOL, GROUP_TREE, PROFILE_MIRROR2, PROFILE_RAIDZ1,
    PROFILE_SINGLE, WITH_LZ4,
};
use super::fs::{Durability, MountOptions, Volume};
use super::fs_tests::{clean, vol};
use super::fsck::{CheckOptions, Report};
use super::pool_test_help::{SIZE, new_pool, rebuild, remove};
use super::store::{Discards, MODE_DATA};
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

fn run_online<D: BlockDevice>(v: &mut Volume<D>, budget: usize, opts: &CheckOptions) -> Report {
    let mut cur = v.check_online_begin(opts).unwrap();
    let mut steps = 0usize;
    loop {
        steps += 1;
        assert!(steps < 100_000, "online check did not terminate");
        if v.check_online_step(&mut cur, budget).unwrap() {
            break;
        }
    }
    v.check_online_end(cur)
}

fn populate(v: &mut Volume<MemoryDisk>) {
    let root = v.root().unwrap();
    let dir = v.mkdir(root, b"dir", 0o755).unwrap();
    for i in 0..8 {
        let name = format!("f{i}");
        let f = v.create(dir, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![(i as u8) + 1; 3 * BLOCK]).unwrap();
        v.set_xattr(f, b"user.tag", b"online", 0).unwrap();
    }
    let big = v.create(root, b"big", 0o644).unwrap();
    v.write_at(big, 0, &vec![0x5a; 16 * BLOCK]).unwrap();
    v.snapshot(b"snap1", true).unwrap();
    v.sync().unwrap();
}

#[test]
fn online_metadata_check_matches_offline_check() {
    let mut v =
        Volume::format_features(MemoryDisk::new(8192), UUID, HKEY, (1000, 0), 1024, WITH_LZ4)
            .unwrap();
    populate(&mut v);
    let root = v.root().unwrap();
    let comp = v.create(root, b"comp", 0o644).unwrap();
    v.set_compression(comp, true).unwrap();
    v.write_at(comp, 0, &vec![0x11; 8 * BLOCK]).unwrap();
    v.sync().unwrap();

    let offline = super::fsck::check(&mut v.store);
    assert!(offline.ok(), "{:#?}", offline.problems);

    let opts = CheckOptions {
        window_blocks: 1024,
    };
    let online = run_online(&mut v, 3, &opts);
    assert!(online.ok(), "{:#?}", online.problems);
    assert!(!v.store.has_check_pin());
    assert_eq!(online.trees, offline.trees);
    assert_eq!(online.nodes, offline.nodes);
    assert_eq!(online.extents, offline.extents);
    assert_eq!(online.free_runs, offline.free_runs);
    assert!(
        online
            .notes
            .iter()
            .any(|n| n.contains("online metadata check of commit generation")),
        "{:#?}",
        online.notes
    );
}

#[test]
fn online_check_survives_over_20_commits_wrapping_slots_and_bitmaps() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    let g0 = v.store.generation();
    let opts = CheckOptions {
        window_blocks: 1024,
    };
    let mut cur = v.check_online_begin(&opts).unwrap();
    assert_eq!(cur.generation(), g0);

    let root = v.root().unwrap();
    let mut round = 0usize;
    let done = loop {
        // Interleave writes, overwrites, deletions, and commits (> 20 commits
        // wraps the 16-slot commit ring and overwrites both A and B bitmap copies).
        if round < 24 {
            let name = format!("live_{round}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &vec![round as u8; 4 * BLOCK]).unwrap();
            v.sync().unwrap();
            if round.is_multiple_of(2) {
                v.unlink(root, name.as_bytes()).unwrap();
                v.sync().unwrap();
            }
            if round == 4 {
                let _ = v.unlink(root, b"big");
                v.sync().unwrap();
            }
            round += 1;
        }
        if v.check_online_step(&mut cur, 2).unwrap() {
            break true;
        }
    };
    assert!(done);
    assert!(v.store.generation() >= g0 + 24);
    let r = v.check_online_end(cur);
    assert!(r.ok(), "false alarms: {:#?}", r.problems);
    assert!(!v.store.has_check_pin());
    clean(&mut v);
}

#[test]
fn online_check_works_with_open_batched_transaction() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    let root = v.root().unwrap();
    let u = v.create(root, b"uncommitted", 0o644).unwrap();
    v.write_at(u, 0, &vec![0x77; 4 * BLOCK]).unwrap();
    assert!(v.store.in_txn());
    let g0 = v.store.generation();

    let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    assert_eq!(cur.generation(), g0);
    // Pinning must not force a commit.
    assert!(v.store.in_txn());
    assert_eq!(v.store.generation(), g0);

    loop {
        let f = v.create(root, b"more", 0o644).unwrap();
        v.write_at(f, 0, &vec![0x88; BLOCK]).unwrap();
        let _ = v.unlink(root, b"more");
        if v.check_online_step(&mut cur, 2).unwrap() {
            break;
        }
    }
    let r = v.check_online_end(cur);
    assert!(r.ok(), "{:#?}", r.problems);
    assert!(v.store.in_txn());
    v.sync().unwrap();
    clean(&mut v);
}

#[test]
fn temp_file_churn_does_not_accumulate_in_pin_held() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    let cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    assert_eq!(v.store.check_pin_held_blocks(), 0);

    let root = v.root().unwrap();
    for i in 0..8 {
        let name = format!("tmp_{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![0x22; 16 * BLOCK]).unwrap();
        v.sync().unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
        v.sync().unwrap();
    }
    // Only small tree metadata nodes from G0 may be held; none of the 128
    // temporary data blocks created and deleted after G0 may be pinned.
    let held = v.store.check_pin_held_blocks();
    assert!(
        held < 64,
        "temp data blocks leaked into pin.held: {held} blocks"
    );
    let r = v.check_online_end(cur);
    assert!(r.ok(), "{:#?}", r.problems);
}

#[test]
fn full_volume_revokes_pin_so_writes_and_deletions_succeed() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..64 {
        let name = format!("fill_{i}");
        let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
            break;
        };
        if v.write_at(f, 0, &vec![0x33; 64 * BLOCK]).is_err() {
            let _ = v.unlink(root, name.as_bytes());
            break;
        }
        v.sync().unwrap();
        files.push(name);
    }
    assert!(!files.is_empty());

    let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    // Delete files so their G0 blocks enter pin.held, then write enough new
    // data that the allocator must revoke the online-check pin to reuse them.
    for name in &files {
        v.unlink(root, name.as_bytes()).unwrap();
        v.sync().unwrap();
    }
    assert!(v.store.check_pin_held_blocks() > 0);
    let mut wrote = false;
    for i in 0..64 {
        let name = format!("new_{i}");
        let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
            break;
        };
        if v.write_at(f, 0, &vec![0x44; 64 * BLOCK]).is_ok() {
            wrote = true;
        }
        v.sync().unwrap();
    }
    assert!(wrote);
    assert!(!v.store.has_check_pin());
    assert_eq!(v.check_online_step(&mut cur, 64), Err(NxfsError::NoSpace));
    let _ = v.check_online_end(cur);
    clean(&mut v);
}

#[test]
fn online_check_detects_real_corruption_under_live_writes() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    let counts = v.store.test_counts();
    let (gs, _, used) = counts[0];
    // (It commits by itself.)
    v.store.test_count(&[(gs, used + 1)]).unwrap();

    let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    let root = v.root().unwrap();
    for i in 0..6 {
        let name = format!("after_{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![0x99; 2 * BLOCK]).unwrap();
        v.sync().unwrap();
    }
    loop {
        if v.check_online_step(&mut cur, 4).unwrap() {
            break;
        }
    }
    let r = v.check_online_end(cur);
    assert!(!r.ok());
    assert!(
        r.problems.iter().any(|p| p.contains("counts")),
        "{:#?}",
        r.problems
    );
}

#[test]
fn online_check_encrypted_roots_and_lock_revocation() {
    let mut v = vol(16_384, 1024);
    let (unlocked, key) = create_enc_root(&mut v, b"open_enc", 1, 11);
    let (_locked, _) = create_enc_root(&mut v, b"closed_enc", 2, 22);
    v.crypt_unlock(unlocked, &key).unwrap();
    v.sync().unwrap();

    let r = run_online(&mut v, 2, &CheckOptions::default());
    assert!(r.ok(), "{:#?}", r.problems);
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("encrypted, contents not checked")),
        "{:#?}",
        r.notes
    );

    // Locking an unlocked root mid-check must revoke the pin.
    let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    v.crypt_lock(unlocked).unwrap();
    assert!(!v.store.has_check_pin());
    assert_eq!(v.check_online_step(&mut cur, 16), Err(NxfsError::Invalid));
    let _ = v.check_online_end(cur);
}

#[test]
fn online_check_pools_with_live_writes_and_chunk_growth() {
    for profile in [PROFILE_MIRROR2, PROFILE_RAIDZ1] {
        let mut v = new_pool(3, profile);
        let root = v.root().unwrap();
        let f = v.create(root, b"seed", 0o644).unwrap();
        v.write_at(f, 0, &vec![0x12; 8 * BLOCK]).unwrap();
        v.sync().unwrap();

        let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
        for i in 0..8 {
            let name = format!("p_{i}");
            let g = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(g, 0, &vec![i as u8; 16 * BLOCK]).unwrap();
            v.sync().unwrap();
            if v.check_online_step(&mut cur, 4).unwrap() {
                break;
            }
        }
        while !v.check_online_step(&mut cur, 4).unwrap() {}
        let r = v.check_online_end(cur);
        assert!(r.ok(), "profile {profile}: {:#?}", r.problems);
    }
}

#[test]
fn second_concurrent_online_check_is_rejected_until_end() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    let cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    assert!(v.store.has_check_pin());
    assert_eq!(
        v.check_online_begin(&CheckOptions::default()).err(),
        Some(NxfsError::Invalid)
    );
    let _ = v.check_online_end(cur);
    assert!(!v.store.has_check_pin());
    let cur2 = v.check_online_begin(&CheckOptions::default()).unwrap();
    let _ = v.check_online_end(cur2);
}

#[test]
fn online_check_reports_no_memory_instead_of_corruption() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    test_fail_allocations(1, 2);
    let done = v.check_online_step(&mut cur, 64).unwrap();
    test_fail_allocations(0, 0);
    assert!(done);
    let r = v.check_online_end(cur);
    assert!(r.no_memory, "{:#?}", r);
    assert!(!r.ok());
}

/// One random change of the volume. On a full volume it may fail, but only so.
fn change_something(v: &mut Volume<MemoryDisk>, r: &mut Rng, snaps: &mut Vec<u64>, n: u64) {
    let root = v.root().unwrap();
    let name = format!("f{}", r.below(24));
    let name = name.as_bytes();
    let full = |e: NxfsError| assert_eq!(e, NxfsError::NoSpace);
    let file = v.lookup(root, name);
    match r.below(16) {
        0..=6 => {
            let f = match file.or_else(|_| v.create(root, name, 0o644)) {
                Ok(f) => f,
                Err(e) => return full(e),
            };
            let blocks = 1 + r.below(24) as usize;
            let len = blocks * BLOCK - r.below(BLOCK as u64) as usize;
            let _ = v
                .write_at(f, r.below(40 * BLOCK as u64), &vec![n as u8; len])
                .map_err(full);
        }
        7..=9 => {
            if file.is_ok() {
                let _ = v.unlink(root, name).map_err(full);
            }
        }
        10 => {
            if let Ok(f) = file {
                let _ = v.truncate(f, r.below(30 * BLOCK as u64)).map_err(full);
            }
        }
        11 => {
            if let Ok(f) = file {
                let value = vec![n as u8; 1 + r.below(900) as usize];
                let _ = v.set_xattr(f, b"user.x", &value, 0).map_err(full);
            }
        }
        12 => {
            if snaps.len() < 3 {
                match v.snapshot(format!("s{n}").as_bytes(), r.below(2) == 0) {
                    Ok(id) => snaps.push(id),
                    Err(e) => full(e),
                }
            }
        }
        13 => {
            if !snaps.is_empty() {
                let at = r.below(snaps.len() as u64) as usize;
                v.delete_subvol(snaps.swap_remove(at)).unwrap();
            }
        }
        14 => {
            v.discard_pending(1 + r.below(64) as usize);
        }
        _ => v.sync().unwrap(),
    }
}

/// While the volume changes, a check sees exactly what an ordinary check of a copy
/// of the disk sees that was made when it began. Discarded blocks read as zeros here,
/// so a block that is given back too early is found.
#[test]
fn a_check_during_random_changes_sees_the_commit_it_began_with() {
    let seeds = std::env::var("NXFS_SEEDS").map_or(12, |s| s.parse().unwrap());
    let (mut whole, mut stopped) = (0, 0);
    for seed in 1..=seeds {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed));
        let opts = MountOptions {
            inline_data: r.below(2) == 0,
            discards: match r.below(3) {
                0 => Discards::InCommit,
                1 => Discards::OnRequest,
                _ => Discards::Never,
            },
            ..MountOptions::default()
        };
        // The small ones become full.
        let blocks = [1536, 3072, 8192][r.below(3) as usize];
        let dev = vol(blocks, 1024).unmount().unwrap();
        let mut v = Volume::mount_with(dev, false, (2000, 0), &opts).unwrap();
        if r.below(2) == 0 {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 64,
            })
            .unwrap();
        }
        let mut snaps = Vec::new();
        let mut n = 0;
        for _ in 0..5 {
            for _ in 0..60 {
                n += 1;
                change_something(&mut v, &mut r, &mut snaps, n);
            }
            let copy = v.store.dev.clone();
            // Groups, or a few leaves of the extent tree.
            let few = r.below(2) == 0;
            super::fsck_windows::TEST_LEAVES.set(few.then(|| 1 + r.below(3)));
            let opts = CheckOptions {
                window_blocks: if few { 0 } else { 1024 },
            };
            let mut cur = v.check_online_begin(&opts).unwrap();
            let begun_with = cur.generation();
            let budget = 1 + r.below(6) as usize;
            let end = loop {
                for _ in 0..r.below(4) {
                    n += 1;
                    change_something(&mut v, &mut r, &mut snaps, n);
                }
                match v.check_online_step(&mut cur, budget) {
                    Ok(false) => {}
                    Ok(true) => break true,
                    Err(NxfsError::NoSpace) => break false,
                    Err(e) => panic!("seed {seed}: {e:?}"),
                }
            };
            let found = v.check_online_end(cur);
            assert!(!v.store.has_check_pin());
            if !end {
                stopped += 1;
                continue;
            }
            whole += 1;
            assert!(found.ok(), "seed {seed}: {:#?}", found.problems);
            let mut then = Volume::mount(copy, true, (3000, 0)).unwrap();
            assert_eq!(then.store.generation(), begun_with);
            let want = super::fsck::check_with(&mut then.store, &opts);
            assert!(want.ok(), "seed {seed}: {:#?}", want.problems);
            assert_eq!(
                (found.trees, found.nodes, found.extents, found.free_runs),
                (want.trees, want.nodes, want.extents, want.free_runs),
                "seed {seed}"
            );
        }
        v.sync().unwrap();
        clean(&mut v);
        let dev = v.unmount().unwrap();
        clean(&mut Volume::mount(dev, false, (4000, 0)).unwrap());
    }
    std::eprintln!("{whole} checks to the end, {stopped} stopped for lack of space");
    assert!(whole > stopped);
}

/// A chunk that the open transaction has made is not in the generation that is checked.
#[test]
fn a_chunk_that_is_not_committed_yet_is_no_error() {
    for profile in [PROFILE_MIRROR2, PROFILE_RAIDZ1] {
        let mut v = new_pool(3, profile);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 50_000,
        })
        .unwrap();
        v.sync().unwrap();
        let g0 = v.store.generation();
        let before = v.store.dev.chunks.len();
        v.store.begin().unwrap();
        assert!(v.store.grow(MODE_DATA).unwrap());
        assert!(v.store.dev.chunks.len() > before);
        assert_eq!(v.store.generation(), g0);

        let r = run_online(&mut v, 4, &CheckOptions::default());
        assert!(r.ok(), "profile {profile}: {:#?}", r.problems);
        v.sync().unwrap();
        let r = run_online(&mut v, 4, &CheckOptions::default());
        assert!(r.ok(), "profile {profile}: {:#?}", r.problems);
    }
}

/// A chunk that moves to another member takes only what is in use along, so the nodes
/// that the check still needs can be gone. It ends, and reports no damage.
#[test]
fn a_member_that_is_removed_ends_the_check() {
    let mut v = new_pool(3, PROFILE_SINGLE);
    let root = v.root().unwrap();
    for i in 0..60 {
        let f = v
            .create(root, format!("file_{i}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &vec![i as u8; 3 * BLOCK]).unwrap();
    }
    v.sync().unwrap();
    let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
    // New places for all nodes.
    for i in 0..60 {
        v.unlink(root, format!("file_{i}").as_bytes()).unwrap();
    }
    v.sync().unwrap();
    let seat = v.store.dev.chunks.values().next().unwrap().stripes[0].0;
    remove(&mut v, seat).unwrap();
    let end = loop {
        match v.check_online_step(&mut cur, 4) {
            Ok(false) => {}
            r => break r,
        }
    };
    let r = v.check_online_end(cur);
    assert_eq!(end, Err(NxfsError::Invalid), "{:#?}", r.problems);
    assert!(r.problems.is_empty(), "{:#?}", r.problems);
    let r = run_online(&mut v, 4, &CheckOptions::default());
    assert!(r.ok(), "{:#?}", r.problems);
}

/// A damaged node is reported for each tree, with the name of the tree.
#[test]
fn a_damaged_node_is_reported_for_each_tree() {
    for tree in [EXTENT_TREE, GROUP_TREE, CSUM_TREE, FIRST_SUBVOL] {
        let mut v = vol(8192, 1024);
        populate(&mut v);
        let (mut top, mut level) = (0, None);
        let see = &mut |b: u64, n: &super::node::Node| {
            if Some(n.level) > level {
                (top, level) = (b, Some(n.level));
            }
            Ok(())
        };
        v.store.walk(tree, see).unwrap();

        let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
        let mut b = [0u8; BLOCK];
        v.store.dev.read_block(top, &mut b).unwrap();
        b[BLOCK / 2] ^= 1;
        v.store.dev.write_block(top, &b).unwrap();
        // (A node in memory is not read again.)
        v.store.test_node_cache().clear();
        while !v.check_online_step(&mut cur, 4).unwrap() {}
        let r = v.check_online_end(cur);
        let names_it = |p: &alloc::string::String| {
            p.contains(&format!("tree {tree}: ")) && p.contains(&format!(" node {top} "))
        };
        assert!(r.problems.iter().any(names_it), "{:#?}", r.problems);
        assert!(
            r.damaged_nodes
                .iter()
                .any(|n| (n.tree, n.block) == (tree, top))
        );
    }
}

/// A rebuilt member has only what is in use now, not what the check still reads. The
/// check ends when the rebuild does.
#[test]
fn a_rebuild_that_is_done_ends_the_check() {
    for profile in [PROFILE_MIRROR2, PROFILE_RAIDZ1] {
        let mut v = new_pool(3, profile);
        let root = v.root().unwrap();
        for i in 0..20 {
            let f = v
                .create(root, format!("file_{i}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &vec![i as u8; 3 * BLOCK]).unwrap();
        }
        v.sync().unwrap();
        v.replace_member(1, MemoryDisk::new(SIZE), [7; 16]).unwrap();
        let mut cur = v.check_online_begin(&CheckOptions::default()).unwrap();
        for i in 0..20 {
            v.unlink(root, format!("file_{i}").as_bytes()).unwrap();
        }
        v.sync().unwrap();
        assert!(v.store.has_check_pin(), "profile {profile}");
        assert!(rebuild(&mut v).done);
        assert!(!v.store.has_check_pin(), "profile {profile}");
        assert_eq!(v.check_online_step(&mut cur, 4), Err(NxfsError::Invalid));
        let r = v.check_online_end(cur);
        assert!(r.problems.is_empty(), "{:#?}", r.problems);
        let r = run_online(&mut v, 4, &CheckOptions::default());
        assert!(r.ok(), "profile {profile}: {:#?}", r.problems);
    }
}
