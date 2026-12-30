// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Pools whose members change while there is hardly any room (SPACE 5, tests 4 and 10).

use alloc::vec::Vec;
use alloc::{format, vec};

use super::format::*;
use super::fs::{MountOptions, Volume};
use super::pool::{PoolError, PoolOptions};
use super::pool_history_tests::*;
use super::review4_tests::Disk;
use super::store::{MODE_META, MORE_NODES};
use crate::error::NxfsError;
use crate::format::registry::GONE;

/// Files of 100 blocks until nothing more fits; how many there are.
fn fill_up(v: &mut Vol) -> u64 {
    for i in 0.. {
        match save(v, &format!("full{i}"), &bytes(i, 100 * BLOCK)) {
            Ok(()) => {}
            Err(NxfsError::NoSpace) => return i,
            Err(e) => panic!("file {i}: {e:?}"),
        }
    }
    unreachable!()
}

fn all_full(v: &mut Vol, n: u64, what: &str) {
    for i in 0..n {
        let got = load(v, &format!("full{i}")).unwrap_or_else(|e| panic!("{what}: {i}: {e:?}"));
        assert!(got == bytes(i, 100 * BLOCK), "{what}: file {i}");
    }
}

pub(super) fn rebuild(v: &mut Vol, what: &str) {
    loop {
        let p = v.rebuild(3000).unwrap_or_else(|e| panic!("{what}: {e:?}"));
        assert_eq!(p.lost, 0, "{what}");
        if p.done {
            return;
        }
    }
}

fn system_chunks(v: &Vol) -> usize {
    let chunks = v.pool().chunks.values();
    chunks.filter(|c| c.flags == CHUNK_SYSTEM).count()
}

/// A disk that dies can always be replaced, also on a full pool, and as often as it
/// takes. The pool remembers 64 of the old ones.
#[test]
fn a_full_pool_gets_two_hundred_new_members() {
    let (power, mut disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    let files = fill_up(&mut v);
    assert!(files > 30, "{files}");
    for i in 0..200u64 {
        let what = format!("replacement {i}");
        let seat = (i % 3 % 2) as usize;
        let new = Disk::new(8192, &power);
        // (Every other one is away already.)
        if i % 2 == 0 {
            v.unmount().unwrap();
            v = mount_some(&[disks[1 - seat].clone()]);
        }
        let r = v.replace_member(seat as u16, new.clone(), uuid_of(1000 + i));
        r.unwrap_or_else(|e| panic!("{what}: {e:?}: {}", v.store.test_space()));
        disks[seat] = new;
        rebuild(&mut v, &what);
        if i % 40 == 39 {
            clean(&mut v, &what);
        }
    }
    let items = v.store.range(DEVICE_TREE, Key::MIN, Key::MAX, usize::MAX);
    let gone = items.unwrap().iter().filter(|(k, _)| k.ty == GONE).count();
    assert_eq!(gone, 64);
    all_full(&mut v, files, "at the end");
    let root = v.root().unwrap();
    v.unlink(root, b"full0").unwrap();
    v.unmount().unwrap();
    for d in &disks {
        let mut v = mount_some(core::slice::from_ref(d));
        assert_eq!(load(&mut v, "full1").unwrap(), bytes(1, 100 * BLOCK));
        clean(&mut v, "one of them");
    }
}

/// The device tree gets chunks before it needs them, several at once if one is not
/// enough, and never more than 8. All of them can be moved to another member.
#[test]
fn the_device_tree_gets_its_room_in_time() {
    for (nodes, chunks) in [(0, 1), (700, 2), (1400, 3), (2700, 5), (100_000, 8)] {
        let what = format!("{nodes} nodes more");
        let (power, disks, mut v) = new_pool(PROFILE_MIRROR2, &[24_576; 2]);
        assert_eq!(system_chunks(&v), 1);
        MORE_NODES.with(|n| n.set(nodes));
        save(&mut v, "a", &bytes(1, 50_000)).unwrap();
        v.sync().unwrap();
        assert_eq!(system_chunks(&v), chunks, "{what}");
        clean(&mut v, &what);
        v.unmount().unwrap();
        let mut v = mount_some(&disks);
        assert_eq!(system_chunks(&v), chunks, "{what}");
        // A third member, and the first one goes.
        let new = Disk::new(24_576, &power);
        v.add_member(new.clone(), uuid_of(3)).unwrap();
        loop {
            let p = v.remove_member(0, 5000);
            let p = p.unwrap_or_else(|e| panic!("{what}: {e:?}: {}", v.store.test_space()));
            if p.done {
                break;
            }
        }
        assert!(system_chunks(&v) >= chunks, "{what}");
        assert_eq!(load(&mut v, "a").unwrap(), bytes(1, 50_000));
        clean(&mut v, &what);
        v.unmount().unwrap();
        for d in [&disks[1], &new] {
            let mut v = mount_some(core::slice::from_ref(d));
            assert_eq!(load(&mut v, "a").unwrap(), bytes(1, 50_000), "{what}");
            clean(&mut v, &what);
        }
        MORE_NODES.with(|n| n.set(0));
    }
}

/// A mirror of two in which every place belongs to a chunk, and all of them are full,
/// gets a third disk, and the first one is removed.
#[test]
fn a_full_mirror_moves_to_another_disk() {
    for size in [8192, 24_576] {
        let (power, mut disks, mut v) = new_pool(PROFILE_MIRROR2, &[size; 2]);
        let files = fill_up(&mut v);
        assert!(matches!(v.remove_member(0, 1), Err(NxfsError::NoSpace)));
        let new = Disk::new(size, &power);
        assert_eq!(v.add_member(new.clone(), uuid_of(3)), Ok(2));
        let mut steps: Vec<u64> = Vec::new();
        loop {
            let p = v.remove_member(0, 1000);
            let p = p.unwrap_or_else(|e| panic!("{size}: {e:?}: {}", v.store.test_space()));
            steps.push(p.copied);
            assert!(steps.len() < 500, "{steps:?}");
            if p.done {
                break;
            }
        }
        disks[0] = new;
        all_full(&mut v, files, "moved");
        clean(&mut v, "moved");
        v.unmount().unwrap();
        for d in &disks {
            let mut v = mount_some(core::slice::from_ref(d));
            all_full(&mut v, files, "one of them");
            clean(&mut v, "one of them");
        }
    }
}

/// A member is lost that had a part of the only chunk for the device tree. New chunks can
/// be made all the same, without `degraded`, and so what is reported as free can be
/// written.
#[test]
fn a_pool_without_a_member_still_makes_chunks() {
    for (n, profile) in [(3, PROFILE_MIRROR2), (4, PROFILE_RAIDZ1)] {
        let (power, mut disks, mut v) = new_pool(profile, &vec![12_288; n]);
        save(&mut v, "a", &bytes(1, 50_000)).unwrap();
        // (Without one that has metadata, the pool is read-only: POOLS 5.2.)
        let on = |v: &Vol, flag: u8, m: usize| {
            let mut chunks = v.pool().chunks.values().filter(|c| c.flags & flag != 0);
            chunks.any(|c| c.stripes.iter().any(|s| usize::from(s.0) == m))
        };
        let gone = (0..n).find(|&m| on(&v, CHUNK_SYSTEM, m) && !on(&v, CHUNK_METADATA, m));
        let gone = gone.unwrap();
        let what = format!("profile {profile} of {n} without {gone}");
        v.unmount().unwrap();
        disks.remove(gone);
        let mut v = Volume::mount_pool(disks.clone(), false, (2000, 0)).unwrap();
        assert!(!v.is_read_only(), "{what}");
        let free = v.store.data_available();
        let files = fill_up(&mut v);
        assert!(
            files * 1000 > free * 7,
            "{what}: {files} files, {free} free"
        );
        clean(&mut v, &what);
        let new = Disk::new(12_288, &power);
        v.replace_member(gone as u16, new.clone(), uuid_of(9))
            .unwrap();
        disks.insert(gone, new);
        rebuild(&mut v, &what);
        clean(&mut v, &what);
        v.unmount().unwrap();
        // The new one stands in for another.
        disks.remove((gone + 1) % n);
        let mut v = mount_some(&disks);
        assert_eq!(load(&mut v, "a").unwrap(), bytes(1, 50_000), "{what}");
        all_full(&mut v, files, &what);
    }
}

/// A member was away and is rebuilt. A removal that is the next thing knows that the
/// chunks with that member have room again, and makes no others.
#[test]
fn a_removal_right_after_a_rebuild_uses_the_room_that_is_there() {
    let (_, disks, mut v) = new_pool(PROFILE_MIRROR2, &[12_288; 4]);
    // Chunks that stay when member 0 goes, some of them on member 3.
    let stays = |c: &ChunkItem| c.flags == CHUNK_SYSTEM && c.stripes.iter().all(|s| s.0 != 0);
    while !v.pool().chunks.values().any(stays) {
        assert!(v.store.grow_system(NOW).unwrap());
    }
    v.txn_now(super::fs::Class::Giving, |v| v.store.grow(MODE_META))
        .unwrap();
    v.unmount().unwrap();
    let away: Vec<_> = disks[..3].to_vec();
    let mut v = Vol::mount_pool_with(away, NOW, &MountOptions::default(), &MORE).unwrap();
    save(&mut v, "without", &bytes(1, 9000)).unwrap();
    v.unmount().unwrap();
    let mut v = Vol::mount_pool(disks, false, NOW).unwrap();
    rebuild(&mut v, "back");
    let before = v.pool().chunks.len();
    while !v.remove_member(0, 1000).unwrap().done {}
    assert_eq!(v.pool().chunks.len(), before);
    clean(&mut v, "removed");
}

/// The others have just the places that the stripes of the removed one need: no new
/// chunk may take them.
#[test]
fn a_removal_does_not_take_the_places_that_it_needs() {
    for groups in 2..6 {
        for seat in 0..3 {
            let what = format!("{groups} groups, without {seat}");
            let (_, _, mut v) = new_pool(PROFILE_MIRROR2, &[groups * 2048 + 512; 3]);
            save(&mut v, "a", &bytes(1, 90_000)).unwrap();
            v.sync().unwrap();
            loop {
                let r = v.remove_member(seat, 1000);
                if r.unwrap_or_else(|e| panic!("{what}: {e:?}")).done {
                    break;
                }
            }
            assert!(load(&mut v, "a").unwrap() == bytes(1, 90_000), "{what}");
            save(&mut v, "b", &bytes(2, 90_000)).unwrap();
            clean(&mut v, &what);
        }
    }
}

/// POOLS 12, case 20: C is being rebuilt from A and B, and that is stopped. One of them
/// goes on writing with C, without the other: this one was away, or was replaced. Then it
/// is used with C, and goes on with the rebuild. What C got meanwhile is nothing that it
/// may count on. (One that was removed has no chunk any more to go on with.)
#[test]
fn two_halves_rebuild_the_same_member() {
    let (mut asked, mut opened, mut finished) = (0u64, 0u64, 0u64);
    for way in ["away", "replaced"] {
        for (first, second) in [(0, 0), (20, 0), (20, 15), (80, 10), (80, 700)] {
            for clean_end in [false, true] {
                let what = format!("{way}, {first}, {second}, {clean_end}");
                let (power, disks, mut v) = new_pool(PROFILE_MIRROR3, &[8192; 3]);
                let [a, b, c] = [0, 1, 2].map(|i| disks[i].clone());
                let part = v.members()[1].uuid;
                fill(&mut v, 0, 25);
                v.unmount().unwrap();
                let mut v = mount_some(&[a.clone(), b.clone()]);
                fill(&mut v, 25, 40);
                v.unmount().unwrap();
                let mut v = mount_some(&disks);
                if first > 0 {
                    assert!(!v.rebuild(first).unwrap().done, "{what}");
                }
                let mut v = match way {
                    "away" => {
                        v.unmount().unwrap();
                        mount_some(&[a.clone(), c.clone()])
                    }
                    _ => {
                        v.replace_member(1, Disk::new(8192, &power), uuid_of(9))
                            .unwrap();
                        v
                    }
                };
                // The places of what goes are used again, also in what C has already.
                let root = v.root().unwrap();
                for i in (0..30u64).filter(|i| i % 5 != 4) {
                    v.unlink(root, format!("f{i}").as_bytes()).unwrap();
                    if i % 6 == 0 {
                        v.sync().unwrap();
                    }
                }
                fill(&mut v, 40, 90);
                if second > 0 {
                    v.rebuild(second).unwrap();
                }
                // (If it was finished, C has the newer state, and B nothing of its own.)
                let newer = v.members().iter().any(|m| m.seat == 2 && m.is_online());
                finished += u64::from(newer);
                if clean_end {
                    v.unmount().unwrap();
                }
                // Now B with C.
                let two = [b.fork(true), c.fork(true)];
                let mount = |part| {
                    let opts = PoolOptions { part, ..MORE };
                    Vol::mount_pool_with(two.to_vec(), NOW, &MountOptions::default(), &opts)
                };
                let mut v = match mount(None) {
                    Ok(v) => {
                        opened += 1;
                        v
                    }
                    Err(e) => {
                        // (What A has more is only known if it stands in a slot of C, and
                        // C alone may not have every node of the newest device tree.)
                        let newer_elsewhere = match &e {
                            PoolError::TreeDamaged { otherwise, .. } => otherwise,
                            e => e,
                        };
                        assert!(
                            matches!(newer_elsewhere, PoolError::NewerElsewhere(_)),
                            "{what}: {e}"
                        );
                        asked += 1;
                        mount(Some(part)).unwrap_or_else(|e| panic!("{what}: {e:?}"))
                    }
                };
                let good = |v: &mut Vol, what: &str| {
                    let from = if newer { 40 } else { 0 };
                    for i in (from..if newer { 90 } else { 40 }).filter(|i| i % 5 != 4) {
                        let got = load(v, &format!("f{i}"));
                        let got = got.unwrap_or_else(|e| panic!("{what}: file {i}: {e:?}"));
                        assert!(
                            got == bytes(i, 3000 + 7000 * (i % 9) as usize),
                            "{what}: {i}"
                        );
                    }
                };
                good(&mut v, &what);
                rebuild(&mut v, &what);
                let s = v.scrub().unwrap();
                assert_eq!((s.bad, s.unrecoverable), (0, 0), "{what}: {s:?}");
                clean(&mut v, &what);
                v.unmount().unwrap();
                let mut v = mount_some(&two[1..]);
                good(&mut v, &what);
                clean(&mut v, &what);
            }
        }
    }
    std::println!("opened {opened}, asked {asked}, finished {finished}");
    assert!(opened - finished > 4 && asked > 4);
}
