// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Free space while a member of a pool is being removed (docs/v1/POOLS.md 7, SPACE.md
//! 5 and 9, test 4).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::format::*;
use super::fs::Durability;
use super::pool::PoolHooks;
use super::pool_history_tests::*;
use super::review4_tests::Disk;
use crate::error::NxfsError;

const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 256,
};

/// The member on seat 0 is being removed, and nothing has moved yet.
fn leaving(size: u64, files: u64, names: u64) -> (Vec<Disk>, Vol) {
    let (power, mut disks, mut v) = new_pool(PROFILE_MIRROR2, &[size; 2]);
    for i in 0..files {
        save(&mut v, &format!("full{i}"), &bytes(i, 100 * BLOCK)).unwrap();
    }
    let root = v.root().unwrap();
    v.set_durability(BATCHED).unwrap();
    for i in 0..names {
        v.create(root, long_name(i).as_bytes(), 0o600).unwrap();
    }
    v.set_durability(Durability::PerCall).unwrap();
    let new = Disk::new(size, &power);
    v.add_member(new.clone(), uuid_of(3)).unwrap();
    disks.push(new);
    while v.being_removed().is_empty() {
        assert!(!v.remove_member(0, 1).unwrap().done);
    }
    (disks, v)
}

fn long_name(i: u64) -> String {
    format!("{i:04}{}", "x".repeat(236))
}

/// What is used in groups that nothing may be written to takes no room from the others.
#[test]
fn only_open_groups_count_as_free() {
    let (_disks, mut v) = leaving(24_576, 100, 0);
    // One more chunk, without the member that goes.
    save(&mut v, "more", &bytes(1, 100 * BLOCK)).unwrap();
    v.sync().unwrap();
    let shut = v.store.pool_blocked.clone();
    let (mut free, mut used) = (0, 0);
    for (start, len, n) in v.store.test_counts() {
        let system = v.pool().chunks[&start].flags == CHUNK_SYSTEM;
        match shut.first_overlap(start, start + len) {
            _ if system => {}
            Some(_) => used += n,
            None => free += len - n,
        }
    }
    assert!(used > 5000 && free > 100, "{used} {free}");
    assert_eq!(v.store.test_room(), free, "{used} used in shut groups");
}

/// The others had room enough when the removal began, and are full now. Deletions carry
/// nodes out of the groups that nothing else may use, and still work, in every order.
#[test]
fn a_full_pool_can_be_emptied_while_a_member_leaves() {
    for (batched, back) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("batched {batched}, last ones first {back}");
        let (_disks, mut v) = leaving(24_576, 40, 3000);
        let root = v.root().unwrap();
        // (Many nodes are changed before the first one is empty.)
        let mut names: Vec<_> = (0..3000).map(|i| long_name(i * 7 % 3000)).collect();
        names.extend((0..40).map(|i| format!("full{i}")));
        for blocks in [400, 20, 1, 0] {
            for i in 0.. {
                let name = format!("late{blocks}-{i}");
                match save(&mut v, &name, &bytes(i, blocks * BLOCK)) {
                    Err(NxfsError::NoSpace) => {
                        if v.lookup(root, name.as_bytes()).is_ok() {
                            names.push(name);
                        }
                        break;
                    }
                    r => r.unwrap(),
                }
                names.push(name);
            }
        }
        assert_eq!(v.being_removed(), [0], "{what}");
        if batched {
            v.set_durability(BATCHED).unwrap();
        }
        if back {
            names.reverse();
        }
        for name in &names {
            v.unlink(root, name.as_bytes())
                .unwrap_or_else(|e| panic!("{what}, {name}: {e:?}: {}", v.store.test_space()));
            // What it may use is not for others, nor after a call that failed. (The first
            // one may end the batch, for more room.)
            let free = [0; 2].map(|_| {
                assert!(v.pool().test_is_settled(), "{what}, {name}");
                assert_eq!(v.unlink(root, b"missing"), Err(NxfsError::NotFound));
                assert!(v.pool().test_is_settled(), "{what}, {name}: missing");
                (v.store.data_available(), v.store.test_room())
            });
            assert_eq!(free[0], free[1], "{what}, {name}");
        }
        v.sync().unwrap();
        clean(&mut v, &what);
        while !v.remove_member(0, 3000).unwrap().done {}
        save(&mut v, "new", &bytes(9, 50 * BLOCK)).unwrap();
        v.sync().unwrap();
        clean(&mut v, &what);
    }
}

/// The free space that is told is that of the volume as it is, whatever ran before: a
/// call that failed in a batch, a member that stays after all, or a mount.
#[test]
fn free_space_does_not_depend_on_what_ran_before() {
    let (disks, mut v) = leaving(24_576, 40, 1000);
    let root = v.root().unwrap();
    let told = |v: &mut Vol| (v.store.data_available(), v.store.test_counts());
    let mounted = |disks: &[Disk]| told(&mut mount_some(&forks(disks)));
    v.sync().unwrap();
    assert_eq!(told(&mut v), mounted(&disks), "a member leaves");
    // Until the groups that are open to all have no more room.
    for (i, blocks) in [400, 20, 1].into_iter().enumerate() {
        while save(&mut v, "late", &bytes(i as u64, blocks * BLOCK)).is_ok() {
            let to = long_name(9000 + v.store.generation());
            v.rename(root, b"late", root, to.as_bytes(), Default::default())
                .unwrap();
        }
    }
    v.sync().unwrap();
    let full = told(&mut v);
    assert_eq!(full, mounted(&disks), "full");
    for how in [BATCHED, Durability::PerCall] {
        v.set_durability(how).unwrap();
        assert_eq!(v.unlink(root, b"missing"), Err(NxfsError::NotFound));
        assert_eq!(told(&mut v), full, "after a call that failed");
        assert_eq!(v.unlink(root, b"missing"), Err(NxfsError::NotFound));
        assert_eq!(told(&mut v), full, "after two calls that failed");
    }
    v.keep_member(0).unwrap();
    v.sync().unwrap();
    let kept = told(&mut v);
    assert!(kept.0 > full.0, "{} {}", kept.0, full.0);
    assert_eq!(kept, mounted(&disks), "the member stays");
}
