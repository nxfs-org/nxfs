// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Single cases of POOLS 12 that random histories hardly ever meet.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::pool::{Note, PoolError, PoolOptions};
use super::pool_change_tests::rebuild;
use super::pool_history_tests::*;
use super::review4_tests::Disk;
use crate::error::NxfsError;
use crate::format::node::seal_node;
use crate::format::slot::{SLOT_MAGIC, seal_slot};

type Opened = core::result::Result<Vol, PoolError>;

fn open(disks: &[Disk], options: PoolOptions) -> Opened {
    Vol::mount_pool_with(disks.to_vec(), NOW, &MountOptions::default(), &options)
}

fn read_only() -> PoolOptions {
    PoolOptions {
        read_only: true,
        ..MORE
    }
}

/// Block `b` of a disk is something else now.
fn spoil(d: &Disk, b: u64) {
    let mut i = d.img.borrow_mut();
    i.dur.insert(b, Rc::new([0xE7; BLOCK]));
}

/// `d` has what `old` has, in the blocks that `which` names.
fn give(d: &Disk, old: &Disk, which: &dyn Fn(u64) -> bool) {
    let (mut i, old) = (d.img.borrow_mut(), old.img.borrow());
    // (Only blocks that nobody needs were discarded since the last flush.)
    i.dirty.clear();
    i.dur.retain(|b, _| !which(*b));
    let from = old.dur.iter().filter(|(b, _)| which(**b));
    i.dur.extend(from.map(|(b, v)| (*b, v.clone())));
}

fn in_ring(size: u64, b: u64) -> bool {
    (0..RING_SLOTS).any(|i| slot_blocks(size, i).contains(&b))
}

fn others(disks: &[Disk], lose: usize) -> Vol {
    mount_some(&disks[lose..])
}

/// Case 7: a member has lost writes that it had confirmed. The pool opens, or says that
/// the member has something of its own. In the end every member has everything.
#[test]
fn a_member_that_lost_what_it_had_confirmed() {
    let (mut damaged, mut asked) = (0, 0);
    for (profile, sizes, lose) in SHAPES.into_iter().filter(|s| s.2 > 0) {
        for way in ["slots", "all but slots", "everything"] {
            for later in [1, 3, 30] {
                let what = format!("profile {profile}, {} members, {way}, {later}", sizes.len());
                let (_, disks, mut v) = new_pool(profile, sizes);
                fill(&mut v, 0, 10);
                v.sync().unwrap();
                let old = disks[0].fork(true);
                fill(&mut v, 10, 10 + later);
                let other = v.members()[1].uuid;
                v.unmount().unwrap();
                give(&disks[0], &old, &|b| match way {
                    "slots" => in_ring(sizes[0], b),
                    "everything" => true,
                    _ => !in_ring(sizes[0], b),
                });
                let mut v = match open(&disks, MORE) {
                    Ok(v) => v,
                    Err(PoolError::UsedInParts(_)) => {
                        assert!(way != "all but slots", "{what}");
                        asked += 1;
                        let part = Some(other);
                        open(&disks, PoolOptions { part, ..MORE }).unwrap()
                    }
                    Err(e) => panic!("{what}: {e:?}"),
                };
                damaged += v.pool().notes.len();
                all_there(&mut v, 10 + later, &what);
                rebuild(&mut v, &what);
                let r = v.scrub().unwrap();
                assert_eq!(r.unrecoverable, 0, "{what}: {r:?}");
                all_there(&mut v, 10 + later, &what);
                clean(&mut v, &what);
                v.unmount().unwrap();
                any_may_go(&disks, lose, 10 + later, &what);
            }
        }
    }
    std::println!("damaged {damaged}, asked {asked}");
}

/// Case 10: a place of a slot, or a label, that cannot be read, and a device that is
/// smaller than it was. One copy is enough; without any, the others go on, and the
/// device is brought up to date when it can be read again.
#[test]
fn a_member_with_an_unreadable_slot_or_label() {
    for (profile, sizes, lose) in SHAPES.into_iter().filter(|s| s.2 > 0) {
        let size = sizes[0];
        let labels = [16, 48, size - 17];
        let ring = slot_blocks(size, 5);
        let cases: [(&[u64], u64, bool); 6] = [
            (&ring[..1], size, true),
            (&ring[1..], size, true),
            (&ring, size, false),
            (&labels[..2], size, true),
            (&labels, size, false),
            (&[], size - 1, false),
        ];
        for (bad, smaller, used) in cases {
            let what = format!("profile {profile}, {} members, {bad:?}", sizes.len());
            let (_, disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 10);
            let uuid = v.members()[0].uuid;
            v.unmount().unwrap();
            disks[0].img.borrow_mut().bad.extend(bad);
            disks[0].img.borrow_mut().size = smaller;
            let mut v = mount_some(&disks);
            assert_eq!(v.members()[0].is_online(), used, "{what}");
            let note = match (bad.len(), used) {
                (_, true) => None,
                (0, _) => Some(Note::TooSmall(uuid)),
                (2, _) => Some(Note::SlotUnread(uuid)),
                _ => Some(Note::NoLabel(0)),
            };
            assert_eq!(v.pool().notes.first(), note.as_ref(), "{what}");
            fill(&mut v, 10, 30);
            all_there(&mut v, 30, &what);
            v.unmount().unwrap();
            disks[0].img.borrow_mut().bad.clear();
            disks[0].img.borrow_mut().size = size;
            let mut v = open(&disks, PoolOptions::default()).unwrap();
            assert!(!v.is_read_only(), "{what}");
            rebuild(&mut v, &what);
            all_there(&mut v, 30, &what);
            clean(&mut v, &what);
            v.unmount().unwrap();
            any_may_go(&disks, lose, 30, &what);
        }
    }
}

/// Case 17: two members are away while rows with padding are written and partly freed,
/// and come back one after the other. Then each pair is lost.
#[test]
fn two_members_come_back_one_after_the_other() {
    for first in [0, 1] {
        let (_, disks, mut v) = new_pool(PROFILE_RAIDZ2, &[8192; 5]);
        fill(&mut v, 0, 10);
        v.unmount().unwrap();
        let mut v = others(&disks, 2);
        fill(&mut v, 10, 40);
        v.unmount().unwrap();
        let mut some = disks[2..].to_vec();
        for (n, d) in [first, 1 - first].into_iter().enumerate() {
            some.push(disks[d].clone());
            let mut v = mount_some(&some);
            let what = format!("{first} first, now {d}");
            rebuild(&mut v, &what);
            let files = 45 + 5 * n as u64;
            fill(&mut v, files - 5, files);
            all_there(&mut v, files, &what);
            clean(&mut v, &what);
            v.unmount().unwrap();
        }
        any_may_go(&disks, 2, 50, &format!("{first} first"));
    }
}

/// Case 26: two members leave, a third is missing, and some groups have only the
/// leaving ones left.
#[test]
fn two_members_leave_and_a_third_is_missing() {
    let (power, mut disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 3]);
    let root = v.root().unwrap();
    // Every pair of the first three gets something.
    for i in 0..3 {
        let f = v.create(root, format!("big{i}").as_bytes(), 0o600).unwrap();
        v.fallocate(f, FALLOC_KEEP_SIZE, 0, 1500 * BLOCK as u64)
            .unwrap();
        fill(&mut v, 9 * i, 9 * i + 9);
    }
    for i in 0..3 {
        disks.push(Disk::new(16_000, &power));
        v.add_member(disks[3 + i].clone(), uuid_of(20 + i as u64))
            .unwrap();
    }
    let pairs: Vec<_> = v
        .pool()
        .chunks
        .values()
        .map(|c| c.stripes.clone())
        .collect();
    assert!(pairs.iter().any(|p| p.iter().all(|s| s.0 < 2)), "{pairs:?}");
    v.unmount().unwrap();
    let mut left = disks.clone();
    left.remove(2);
    let mut v = mount_some(&left);
    let (mut files, mut full, mut steps) = (27, 0, 0);
    let mut gone = [false; 2];
    while gone != [true; 2] {
        for (seat, gone) in (0u16..).zip(&mut gone) {
            if *gone {
                continue;
            }
            match v.remove_member(seat, 200) {
                Ok(p) => *gone = p.done,
                Err(e) => panic!("step {steps}, seat {seat}: {e:?}"),
            }
        }
        steps += 1;
        assert!(steps < 1000);
        match save(&mut v, &format!("s{steps}"), &bytes(steps, 20_000)) {
            Ok(()) => {
                assert!(load(&mut v, &format!("s{steps}")).unwrap() == bytes(steps, 20_000));
                v.unlink(root, format!("s{steps}").as_bytes()).unwrap();
            }
            Err(NxfsError::NoSpace) => full += 1,
            Err(e) => panic!("step {steps}: {e:?}"),
        }
        all_there(&mut v, files, &format!("step {steps}"));
    }
    std::println!("{steps} steps, {full} times full");
    let new = Disk::new(8192, &power);
    v.replace_member(2, new.clone(), uuid_of(7)).unwrap();
    rebuild(&mut v, "the third");
    fill(&mut v, files, files + 5);
    files += 5;
    all_there(&mut v, files, "all are here");
    clean(&mut v, "all are here");
    v.unmount().unwrap();
    let now = [new, disks[3].clone(), disks[4].clone(), disks[5].clone()];
    any_may_go(&now, 1, files, "at the end");
}

/// Case 24: a device that is no member any more is still plugged in, and then a node of
/// the device tree, where that stands, is damaged. The pool opens with an older commit,
/// or says what is wrong, but not that it was used in two parts; if the old device was
/// really used alone, it does.
#[test]
fn a_damaged_device_tree_does_not_part_a_pool() {
    let mut seen: Vec<String> = Vec::new();
    for way in [
        "removed",
        "replaced",
        "replaced again",
        "one commit more",
        "used alone",
    ] {
        for later in [0, 1, 30] {
            let sizes: &[u64] = if way == "removed" {
                &[8192; 3]
            } else {
                &[8192; 2]
            };
            let (power, mut disks, mut v) = new_pool(PROFILE_MIRROR2, sizes);
            fill(&mut v, 0, 12);
            if way == "one commit more" {
                // Only the second one got it, and nobody was told.
                v.sync().unwrap();
                let first = disks[0].fork(true);
                let generation = v.store.generation();
                let root = v.root().unwrap();
                v.create(root, b"more", 0o600).unwrap();
                v.sync().unwrap();
                assert_eq!(v.store.generation(), generation + 1);
                drop(v);
                give(&disks[0], &first, &|_| true);
                v = mount_some(&disks[..1]);
                fill(&mut v, 12, 32);
            }
            let old = if way == "removed" {
                // As if the power had failed before its labels were overwritten.
                let mut old = disks[1].fork(true);
                while !v.remove_member(1, 3000).unwrap().done {
                    old = disks[1].fork(true);
                }
                disks.remove(1);
                old
            } else {
                if way == "replaced again" {
                    disks[1] = Disk::new(8192, &power);
                    v.replace_member(1, disks[1].clone(), uuid_of(6)).unwrap();
                    v.rebuild(1).unwrap();
                }
                let new = Disk::new(8192, &power);
                v.replace_member(1, new.clone(), uuid_of(5)).unwrap();
                rebuild(&mut v, way);
                core::mem::replace(&mut disks[1], new)
            };
            if later > 0 {
                fill(&mut v, 12, 12 + later);
            }
            let mut nodes: Vec<Vec<(usize, u64)>> = Vec::new();
            let mut blocks = Vec::new();
            v.store
                .walk(DEVICE_TREE, &mut |b, _| {
                    blocks.push(b);
                    Ok(())
                })
                .unwrap();
            for b in blocks {
                let places = (0..disks.len()).filter_map(|m| Some((m, v.pool().place_on(m, b)?)));
                nodes.push(places.collect());
            }
            v.unmount().unwrap();
            if way == "used alone" {
                let mut v = mount_some(core::slice::from_ref(&old));
                save(&mut v, "own", &bytes(9, 9000)).unwrap();
                v.unmount().unwrap();
            }
            nodes.push(Vec::new());
            for node in &nodes {
                let what = format!("{way}, {later} later, {node:?}");
                let mut all = forks(&disks);
                for &(m, b) in node {
                    spoil(&all[m], b);
                }
                all.push(old.fork(true));
                let r = open(&all, MORE);
                let said = match &r {
                    Ok(v) => format!("{:?}", v.why_read_only()),
                    Err(e) => format!("{e:?}"),
                };
                let said = said.split(['(', ' ', '{']).next().unwrap_or("");
                seen.push(format!("{way}, damaged {}: {said}", !node.is_empty()));
                if way == "used alone" {
                    let named = match &r {
                        Err(PoolError::UsedInParts(_)) => true,
                        Err(PoolError::TreeDamaged { strangers, .. }) => {
                            !node.is_empty() && strangers.len() == 1
                        }
                        _ => false,
                    };
                    assert!(named, "{what}: {said}");
                    continue;
                }
                match r {
                    Ok(mut v) => {
                        assert_eq!(v.is_read_only(), !node.is_empty(), "{what}");
                        all_there(&mut v, 10, &what);
                    }
                    Err(PoolError::Fs(NxfsError::Corrupted)) if !node.is_empty() => {}
                    Err(PoolError::TreeDamaged {
                        newest, strangers, ..
                    }) if !node.is_empty() => {
                        assert_eq!(newest.devices.len(), disks.len(), "{what}");
                        assert_eq!(strangers.len(), 1, "{what}");
                        // Without that device the pool is as good as it can be.
                        all.pop();
                        match open(&all, MORE) {
                            Ok(mut v) => {
                                assert!(v.is_read_only(), "{what}");
                                all_there(&mut v, 10, &what);
                            }
                            r => assert_eq!(
                                r.map(|_| ()),
                                Err(PoolError::Fs(NxfsError::Corrupted)),
                                "{what}"
                            ),
                        }
                    }
                    Err(e) => panic!("{what}: {e:?}"),
                }
            }
        }
    }
    seen.sort();
    seen.dedup();
    std::println!("{seen:#?}");
}

/// A step of a rebuild is short: it does not free what was deleted.
#[test]
fn a_step_of_a_rebuild_frees_no_deleted_file() {
    let (power, _disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    let max_dirty_nodes = 2048;
    v.set_durability(Durability::Batched { max_dirty_nodes })
        .unwrap();
    save(&mut v, "large", &bytes(8, 500 * BLOCK)).unwrap();
    v.sync().unwrap();
    v.replace_member(1, Disk::new(8192, &power), uuid_of(5))
        .unwrap();
    let root = v.root().unwrap();
    v.unlink(root, b"large").unwrap();
    v.rebuild(1).unwrap();
    assert!(!v.batch_pending() && v.reclaim_pending().unwrap());
    rebuild(&mut v, "the rest");
    v.sync().unwrap();
    assert!(!v.reclaim_pending().unwrap());
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// The commit that a rebuild began with is old, and its device tree was written over long
/// ago. A message about newer commits does not call it the newest one.
#[test]
fn an_old_commit_without_its_device_tree_is_not_the_newest() {
    let (power, mut disks, mut v) = new_pool(PROFILE_MIRROR3, &[8192; 3]);
    fill(&mut v, 0, 4);
    let new = Disk::new(8192, &power);
    v.replace_member(2, new.clone(), uuid_of(5)).unwrap();
    let old = core::mem::replace(&mut disks[2], new);
    v.rebuild(1).unwrap();
    let mut before = Vec::new();
    v.store
        .walk(DEVICE_TREE, &mut |b, _| {
            before.push(b);
            Ok(())
        })
        .unwrap();
    // A new chunk moves the device tree.
    save(&mut v, "large", &bytes(8, 5000 * BLOCK)).unwrap();
    v.unmount().unwrap();
    for d in &disks {
        for b in &before {
            spoil(d, *b);
        }
    }
    for (m, n) in [(0, 9), (1, 9000)] {
        let mut v = mount_some(&disks[m..=m]);
        save(&mut v, "own", &bytes(m as u64, n)).unwrap();
        v.unmount().unwrap();
    }
    disks.push(old);
    match open(&disks, MORE) {
        Err(PoolError::UsedInParts(parts)) => assert_eq!(parts.len(), 2),
        r => panic!("{:?}", r.map(|_| ())),
    }
}

/// Case 25: nobody has the bitmap block of a group any more. What is in the group goes to
/// a member that was away, or to another one, all the same; the group is closed until
/// `repair`.
#[test]
fn a_lost_bitmap_does_not_lose_a_file() {
    let mut closed = 0;
    for (profile, sizes, lose) in SHAPES.into_iter().filter(|s| s.2 > 0) {
        for moved in [false, true] {
            let what = format!("profile {profile}, {} members, moved {moved}", sizes.len());
            let (power, mut disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 20);
            v.unmount().unwrap();
            let mut v = if moved {
                mount_some(&disks)
            } else {
                mount_some(&disks[1..])
            };
            fill(&mut v, 20, 40);
            // (With its only group for metadata closed, a pool can only be repaired.)
            let root = v.root().unwrap();
            let big = v.create(root, b"big", 0o600).unwrap();
            v.fallocate(big, FALLOC_KEEP_SIZE, 0, 1500 * BLOCK as u64)
                .unwrap();
            v.sync().unwrap();
            // The bitmaps of the group that has the first file.
            let f = v.lookup(root, b"f21").unwrap();
            let at = v.extent_at(f.ino, 0).unwrap().unwrap().1.disk_start;
            let groups = v.store.range(GROUP_TREE, Key::MIN, Key::MAX, usize::MAX);
            let mut lost = Vec::new();
            for (k, item) in groups.unwrap() {
                let g = v.store.decode_group(&k, &item).unwrap();
                if (g.start..g.start + g.len).contains(&at) {
                    let (from, n) = g.bitmaps(u64::from(v.store.label.block_group_blocks));
                    lost.extend(from..from + n);
                }
            }
            assert!(!lost.is_empty(), "{what}");
            let mut spots = Vec::new();
            for (m, mem) in v.members().iter().enumerate() {
                for &b in &lost {
                    spots.extend(v.pool().place_on(m, b).map(|p| (usize::from(mem.seat), p)));
                }
            }
            v.unmount().unwrap();
            for (seat, b) in spots {
                spoil(&disks[seat], b);
            }
            let mut v = mount_some(&disks);
            let is_closed = |v: &mut Vol| v.check().problems.iter().any(|p| p.contains("bitmap"));
            assert!(is_closed(&mut v), "{what}");
            closed += 1;
            if moved {
                let new = Disk::new(12_000, &power);
                v.add_member(new.clone(), uuid_of(4)).unwrap();
                loop {
                    match v.remove_member(0, 3000) {
                        Ok(p) if p.done => break,
                        Ok(_) => {}
                        Err(e) => panic!("{what}: {e:?}"),
                    }
                }
                disks[0] = new;
            } else {
                while !v.rebuild(3000).unwrap().done {}
            }
            // Only the bitmaps themselves are.
            for (at, n) in v.lost_blocks() {
                assert!((at..at + n).all(|b| lost.contains(&b)), "{what}: {at} {n}");
            }
            // Nothing is written over what is there.
            for i in 0..10 {
                match save(&mut v, &format!("more{i}"), &bytes(500 + i, 40_000)) {
                    Ok(()) | Err(NxfsError::NoSpace) => {}
                    Err(e) => panic!("{what}: {e:?}"),
                }
            }
            all_there(&mut v, 40, &what);
            assert!(is_closed(&mut v), "{what}");
            v.unmount().unwrap();
            for left in without(disks.len(), lose) {
                let some: Vec<Disk> = left.iter().map(|&d| disks[d].fork(true)).collect();
                let mut v = mount_some(&some);
                all_there(&mut v, 40, &format!("{what}, only {left:?}"));
            }
            let mut v = mount_some(&disks);
            let log = v.repair(RepairOptions::default()).unwrap();
            assert!(log.after.ok(), "{what}: {log:#?}");
            all_there(&mut v, 40, &what);
        }
    }
    assert!(closed > 8);
}

/// Case 15: a later version has written a feature that this one does not know. Whoever
/// has that commit is never behind, or separate.
#[test]
fn what_a_later_version_wrote_is_never_passed_over() {
    for bit in [50u8, 200] {
        for who in ["all", "one, the other away", "one, the other used alone"] {
            let what = format!("feature {bit}, {who}");
            let (_, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
            fill(&mut v, 0, 5);
            v.unmount().unwrap();
            let mut v = if who == "all" {
                mount_some(&disks)
            } else {
                mount_some(&disks[..1])
            };
            v.store.committed.incompat.insert(bit);
            save(&mut v, "new", &bytes(3, 5000)).unwrap();
            v.unmount().unwrap();
            if who.ends_with("alone") {
                let mut v = mount_some(&disks[1..]);
                save(&mut v, "other", &bytes(4, 5000)).unwrap();
                v.unmount().unwrap();
            }
            let r = open(&disks, MORE).map(|_| ());
            assert!(
                matches!(r, Err(PoolError::LaterVersion(_))),
                "{what}: {r:?}"
            );
            // A local one keeps nobody from reading.
            match open(&disks, read_only()) {
                Ok(mut v) => {
                    assert!(bit >= 128 && !who.ends_with("alone"), "{what}");
                    assert_eq!(load(&mut v, "new").unwrap(), bytes(3, 5000));
                    assert_eq!(v.remount(false, NOW), Err(NxfsError::ReadOnly));
                }
                Err(PoolError::LaterVersion(_)) => assert!(bit < 128, "{what}"),
                Err(PoolError::UsedInParts(_)) => {
                    assert!(bit >= 128 && who.ends_with("alone"), "{what}");
                }
                Err(e) => panic!("{what}: {e:?}"),
            }
        }
    }
}

/// Case 14: exact copies of the devices, used separately from them, then mixed.
#[test]
fn copies_of_a_pool_are_not_mixed_up() {
    let (_, one, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    fill(&mut v, 0, 5);
    v.unmount().unwrap();
    let two = forks(&one);
    // Not used yet: they are the same.
    open(&[one[0].fork(true), two[1].fork(true)], MORE).unwrap();
    for (n, pool) in [&one, &two].into_iter().enumerate() {
        let mut v = mount_some(pool);
        save(&mut v, "own", &bytes(n as u64, 5000)).unwrap();
        v.unmount().unwrap();
    }
    for (a, b) in [(0, 1), (1, 0)] {
        let r = open(&[one[a].clone(), two[b].clone()], MORE).map(|_| ());
        assert!(matches!(r, Err(PoolError::UsedInParts(_))), "{r:?}");
    }
    let r = open(&[one[0].clone(), one[1].clone(), two[1].clone()], MORE).map(|_| ());
    assert!(matches!(r, Err(PoolError::Twice(_))), "{r:?}");
}

/// Case 16: three devices had the seat 1, one after the other, and all of them are here.
#[test]
fn all_that_ever_had_a_seat_come_back() {
    let (power, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    let mut all = disks.clone();
    for i in 0..3 {
        fill(&mut v, 4 * i, 4 * i + 4);
        let new = Disk::new(8192, &power);
        v.replace_member(1, new.clone(), uuid_of(10 + i)).unwrap();
        // (The second one never got everything.)
        if i != 1 {
            rebuild(&mut v, "a new one");
        }
        all.push(new);
    }
    fill(&mut v, 12, 16);
    v.unmount().unwrap();
    for order in 0..all.len() {
        let mut some = forks(&all);
        some.rotate_left(order);
        let mut v = open(&some, PoolOptions::default()).unwrap();
        assert!(!v.is_read_only());
        assert_eq!(v.pool().notes.len(), 3, "{:?}", v.pool().notes);
        all_there(&mut v, 16, "all are here");
        clean(&mut v, "all are here");
    }
}

/// Case 19: a place of the ring takes no write, on one member or on two that fail in
/// turn, also while another one becomes current. What was reported stays, and the pool goes on.
#[test]
fn a_place_in_the_ring_that_takes_no_write() {
    for (profile, sizes, lose) in SHAPES.into_iter().filter(|s| s.2 > 0) {
        for (ring, away) in [(0, false), (1, false), (0, true), (1, true)] {
            for place in [0, 3, 9, 15] {
                let what = format!("profile {profile}, ring {ring}, place {place}, {away}");
                let (_, disks, v) = new_pool(profile, sizes);
                let stuck = |m: usize| {
                    let b = slot_blocks(sizes[m], place)[ring];
                    disks[m].img.borrow_mut().stuck.insert(b);
                };
                v.unmount().unwrap();
                if away {
                    let mut left = disks.clone();
                    left.remove(1);
                    let mut v = mount_some(&left);
                    fill(&mut v, 0, 20);
                    v.unmount().unwrap();
                }
                stuck(0);
                let mut v = mount_some(&disks);
                if away {
                    // The second one becomes current meanwhile.
                    rebuild(&mut v, &what);
                } else {
                    fill(&mut v, 0, 20);
                }
                if lose > 1 {
                    stuck(1);
                    fill(&mut v, 20, 25);
                }
                v.unmount().unwrap();
                let mut v = mount_some(&disks);
                rebuild(&mut v, &what);
                fill(&mut v, 25, 30);
                let files = if lose > 1 { 30 } else { 20 };
                all_there(&mut v, files, &what);
                clean(&mut v, &what);
                let on: Vec<usize> = (0..disks.len())
                    .filter(|&m| v.members()[m].is_online())
                    .collect();
                assert!(on.len() + 1 >= disks.len(), "{what}: {on:?}");
                v.unmount().unwrap();
                if on.len() == disks.len() {
                    any_may_go(&disks, lose, files, &what);
                }
            }
        }
    }
}

/// A device tree that only a later version can read is not damaged: the pool is refused,
/// and no older commit is shown.
#[test]
fn a_device_tree_of_a_later_version_is_not_replaced_by_an_older_one() {
    let (_, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    fill(&mut v, 0, 12);
    let generation = v.store.generation();
    let mut root = None;
    v.store
        .walk(DEVICE_TREE, &mut |b, _| {
            root.get_or_insert(b);
            Ok(())
        })
        .unwrap();
    let place = |m| v.pool().place_on(m, root.unwrap()).unwrap();
    let places = [place(0), place(1)];
    v.unmount().unwrap();
    // Closing it can have written one commit more, with the same trees.
    for (d, at) in disks.iter().zip(places) {
        let mut b = *d.img.borrow().dur[&at];
        b[50] = 2;
        let crc = seal_node(&mut b);
        d.img.borrow_mut().dur.insert(at, Rc::new(b));
        for i in 0..RING_SLOTS {
            for place in slot_blocks(8192, i) {
                let mut img = d.img.borrow_mut();
                let Some(mut s) = img.dur.get(&place).map(|b| **b) else {
                    continue;
                };
                if s[..8] != SLOT_MAGIC || get_u64(&s, 32) < generation {
                    continue;
                }
                put_u32(&mut s, 216 + 16, crc);
                seal_slot(&mut s);
                img.dur.insert(place, Rc::new(s));
            }
        }
    }
    for options in [MORE, read_only()] {
        let r = open(&disks, options);
        let why = r.err().map(|e| e.reason().clone());
        assert_eq!(why, Some(PoolError::Fs(NxfsError::NotSupported)));
    }
}
