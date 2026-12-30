// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What happens between the failure of a member and the slot that records it, and after
//! the commit that changes the members.

use super::*;

/// All copies of the data of `f`, one block after the other.
fn places(v: &mut Vol, name: &str) -> Vec<Vec<(usize, u64)>> {
    let root = v.root().unwrap();
    let ino = v.lookup(root, name.as_bytes()).unwrap().ino;
    let maps = v.extent_maps();
    let mine = |br: &super::super::super::store::BackRef| matches!(br, super::super::super::store::BackRef::Data { ino: x, .. } if *x == ino);
    let mine = maps.data_extents.iter().filter(|(_, (_, br))| mine(br));
    let blocks: Vec<u64> = mine.flat_map(|(&s, &(l, _))| s..s + l).collect();
    let dev = &v.store.dev;
    blocks.into_iter().map(|b| dev.holders(b)).collect()
}

/// A mirror has one good copy of a block, on a member that has just failed in a write, and
/// no slot says so yet: the copy is read.
#[test]
fn a_good_copy_on_a_member_that_has_just_failed_is_read() {
    let p = &profiles()[1];
    for bad in 0..2 {
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        let mut v = setup_volume(p, false, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut Rng(3), 20_000)).unwrap();
        v.sync().unwrap();
        let blocks = places(&mut v, "a");
        assert!(!blocks.is_empty());
        for (_, at) in blocks.iter().flatten().filter(|h| h.0 == bad) {
            disks[bad].bad.borrow_mut().insert(*at, u32::MAX);
        }
        v.unmount().unwrap();
        let mut v = open(&some(&disks), false);
        disks[1 - bad].arm(Fault::Flush, 0);
        v.store.dev.flush().unwrap();
        assert_eq!(state(&v, 1 - bad), MemberState::Missing);
        same(&mut v, &want, "just failed");
    }
}

/// A flush that fails in a scrub leaves the member out: the report says so.
#[test]
fn a_scrub_tells_of_a_member_that_failed() {
    let p = &profiles()[1];
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(p, false, &disks);
    put(&mut v, &mut Namespace::new(), "a", vec![7; 20_000]).unwrap();
    v.sync().unwrap();
    assert_eq!(v.scrub().unwrap().failed, 0);
    disks[1].arm(Fault::Vanish, 5);
    let r = v.scrub().unwrap();
    assert_eq!(state(&v, 1), MemberState::Missing);
    assert_eq!(r.failed, 1, "{r:?}");
}

/// A copy of a slot or a label that can be read once and not again is no reason to leave
/// the member out.
#[test]
fn a_read_that_fails_while_copies_are_mended_drops_nobody() {
    let p = &profiles()[1];
    let mut mended = 0;
    for (good, bad) in [(0, 1), (1, 0)] {
        for label in [false, true] {
            for reads in 0..16 {
                let disks = FaultDisk::group(2, MEMBER_BLOCKS);
                let v = setup_volume(p, false, &disks);
                let size = disks[0].total_blocks();
                let place = v.store.generation() % RING_SLOTS;
                v.unmount().unwrap();
                let place = (place + 1) % RING_SLOTS;
                let [a, b] = match label {
                    true => [label_blocks(size)[good], label_blocks(size)[bad]],
                    false => [
                        slot_blocks(size, place)[good],
                        slot_blocks(size, place)[bad],
                    ],
                };
                let mut d = disks[0].clone();
                d.write_block(b, &[0xaa; BLOCK_SIZE]).unwrap();
                if label {
                    d.write_block(label_blocks(size)[2], &[0xaa; BLOCK_SIZE])
                        .unwrap();
                }
                disks[0].fades.borrow_mut().insert(a, reads);
                // (Without any label it is not found at all.)
                let Ok(v) = try_mount(&some(&disks), false) else {
                    continue;
                };
                let context = alloc::format!("{good} label {label} after {reads}");
                let failed = (0, MemberFault::Failed);
                assert!(!absent(&v).contains(&failed), "{context}");
                let mut buf = [0; BLOCK_SIZE];
                d.read_block(b, &mut buf).unwrap();
                mended += usize::from(buf != [0xaa; BLOCK_SIZE]);
            }
        }
    }
    assert!(mended > 4, "{mended}");
}

/// The old place of a stripe fails while it is copied. What was read there is not taken
/// for its content: neither the cursor nor the chunk moves on.
#[test]
fn a_move_does_not_go_on_when_its_old_place_failed() {
    let p = Profile {
        name: "move",
        profile: PROFILE_MIRROR2,
        members: 2,
    };
    let (mut stayed, mut switched) = (0, 0);
    for budget in [16, 100_000] {
        let (disks, mut v) = grown(&p, 1);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut Rng(9), 200_000)).unwrap();
        v.sync().unwrap();
        while v.store.dev.moves.is_empty() {
            v.remove_member(0, 1).unwrap();
        }
        let mv = v.store.dev.moves[0];
        disks[0].arm(Fault::Flush, 0);
        v.remove_member(0, budget).unwrap();
        assert_eq!(state(&v, 0), MemberState::Missing);
        let now = v.store.dev.moves.iter().find(|m| m.chunk == mv.chunk);
        match now {
            Some(m) => stayed += usize::from(m.cursor == mv.cursor),
            None => switched += 1,
        }
        same(&mut v, &want, "failed");
        remove(&mut v, 0).unwrap();
        same(&mut v, &want, "removed");
        assert!(v.check().ok());
    }
    assert_eq!((stayed, switched), (2, 0));
}

/// Who replaces a member that is being removed wants to keep the seat: the removal is over,
/// with its moves, for the next mount as well.
#[test]
fn a_replacement_ends_the_removal() {
    let p = Profile {
        name: "replace",
        profile: PROFILE_MIRROR2,
        members: 2,
    };
    for away in [false, true] {
        let (disks, mut v) = grown(&p, 1);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut Rng(9), 200_000)).unwrap();
        v.sync().unwrap();
        while v.store.dev.moves.is_empty() {
            v.remove_member(0, 1).unwrap();
        }
        assert_eq!(v.being_removed(), [0]);
        if away {
            drop(v);
            v = open(
                &[None, some(&disks)[1].clone(), some(&disks)[2].clone()],
                true,
            );
            assert_eq!(v.being_removed(), [0]);
        }
        let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
        v.replace_member(0, new.clone(), [0x21; 16]).unwrap();
        let ended = |v: &Vol| {
            assert!(v.being_removed().is_empty());
            assert!(v.store.dev.moves.iter().all(|m| m.from != 0));
        };
        ended(&v);
        drop(v);
        let after = [Some(new), some(&disks)[1].clone(), some(&disks)[2].clone()];
        let mut v = open(&after, true);
        ended(&v);
        finish_rebuild(&mut v, "replaced");
        assert_eq!(states(&v), [MemberState::Online; 3]);
        same(&mut v, &want, "replaced");
        let r = v.check();
        assert!(r.ok(), "{:#?}", r.problems);
    }
}

/// `replace` fails only if the pool still has the old member.
#[test]
fn a_replacement_that_is_committed_is_no_error() {
    let p = &profiles()[1];
    let (mut refused, mut late) = (0, 0);
    for fault in [Fault::Write, Fault::Flush] {
        for at in 0..40 {
            let context = alloc::format!("{fault:?} {at}");
            let disks = FaultDisk::group(2, MEMBER_BLOCKS);
            let mut v = setup_volume(p, false, &disks);
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            new.arm(fault, at);
            let r = v.replace_member(1, new.clone(), [0x21; 16]).map(|_| ());
            let there = v.members()[1].uuid == [0x21; 16];
            assert_eq!(r.is_ok(), there, "{context}: {r:?}");
            refused += usize::from(r.is_err());
            // (A slot that it did not take is written again.)
            late += usize::from(r.is_ok() && new.fired());
            if r.is_ok() && state(&v, 1) == MemberState::Missing {
                assert!(v.rebuild(1000).is_err(), "{context}");
            }
        }
    }
    assert!(refused > 0 && late > 0, "{refused} {late}");
    // The only other member is gone, before the commit or after it.
    let mut stood = 0;
    for at in 0..200 {
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        let mut v = setup_volume(p, false, &disks);
        let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
        let was = v.store.generation();
        disks[0].arm(Fault::Vanish, at);
        let r = v.replace_member(1, new, [0x21; 16]).map(|_| ());
        let committed = v.store.generation() > was;
        assert_eq!(r.is_ok(), committed, "{at}: {r:?}");
        if committed && disks[0].fired() {
            stood += 1;
            assert!(v.rebuild(1000).is_err(), "{at}");
        }
    }
    assert!(stood > 0);
}

/// No member goes if the rest is too few for a new chunk, also if there is none yet.
#[test]
fn a_removal_leaves_enough_members_for_new_chunks() {
    for p in profiles() {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let r = remove(&mut v, 0);
        assert_eq!(r, Err(NxfsError::NoSpace), "{}", p.name);
        assert!(v.being_removed().is_empty(), "{}", p.name);
        let (_, mut v) = grown(&p, 1);
        remove(&mut v, 0).unwrap_or_else(|e| panic!("{}: {e:?}", p.name));
        put(&mut v, &mut Namespace::new(), "a", vec![7; 100_000]).unwrap();
        v.sync().unwrap();
    }
}
