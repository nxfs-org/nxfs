// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Sessions without all members that are cut off before their first commit, and
//! other steps that fail before anything is recorded (`POOLS.md` 4 and 6).

use super::identity::{newest, slots, without_slots_after};
use super::*;
use crate::engine::format::{DEVICE_TREE, FIRST_DATA_BLOCK, TAIL_BLOCKS};
use crate::engine::fs::{Class, Cost};
use crate::engine::pool::PoolHooks;
use crate::engine::store::SLOT_CLEAN;

fn named(name: &str) -> Profile {
    let all = redundant().into_iter().map(|x| x.0);
    all.chain(profiles()).find(|p| p.name == name).unwrap()
}

fn save(v: &mut Vol, name: &str) -> Result<()> {
    let root = v.root()?;
    v.create(root, name.as_bytes(), 0o644)?;
    v.sync()
}

/// The power is back, and everything that was written is on the disks.
fn all_kept(disks: &[FaultDisk]) {
    disks[0].cut.set(false);
    for d in disks {
        *d.arm.borrow_mut() = Arm::default();
        d.clone().flush().unwrap();
    }
}

/// Every member in use has every block, and the others can be brought back.
fn trust(disks: &[FaultDisk], want: &Namespace, context: &str) {
    let mut v = try_mount(&some(disks), false).unwrap_or_else(|e| panic!("{context}: {e:?}"));
    let states = states(&v);
    assert!(
        !states.contains(&MemberState::Missing),
        "{context}: {states:?}"
    );
    let s = v.scrub().unwrap();
    assert_eq!((s.bad, s.unrecoverable), (0, 0), "{context}: {states:?}");
    finish_rebuild(&mut v, context);
    let r = v.check();
    assert!(r.ok(), "{context}: {:#?}", r.problems);
    let s = v.scrub().unwrap();
    assert_eq!((s.bad, s.unrecoverable), (0, 0), "{context}: rebuilt");
    same(&mut v, want, context);
}

fn degraded(disks: &[Option<FaultDisk>]) -> Result<Vol> {
    Volume::mount_pool_with(here(disks), T0, &MountOptions::default(), &DEGRADED)
        .map_err(|e| e.plain())
}

/// `ahead` alone has the newest commit. The others are used without it, and the
/// power fails at every point of that session. Then all are together again.
/// Returns how often blocks were written over without a commit.
fn cut_without(disks: &[FaultDisk], ahead: usize, want: &Namespace, name: &str) -> usize {
    let mut overwritten = 0;
    for cut in 0..400 {
        let context = alloc::format!("{name} without {ahead} cut {cut}");
        let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        let mut members = some(&d);
        members[ahead] = None;
        let first = usize::from(ahead == 0);
        let since = newest(&d[first]);
        d[first].arm(Fault::PowerCut, 2 * cut);
        let mut done = false;
        if let Ok(mut v) = degraded(&members) {
            let mut rng = Rng(3 + cut as u64);
            let mut other = Namespace::new();
            // One commit with a lot in it, like the one that is not known.
            // (An error if the power failed after the mount had what it needs.)
            let batched = v.set_durability(Durability::Batched {
                max_dirty_nodes: 100_000,
            });
            done = batched
                .and_then(|()| put(&mut v, &mut other, "other", bytes(&mut rng, 150_000)))
                .and_then(|()| v.sync())
                .is_ok();
            // (The slot before the first write, and the fence, are four more.)
            let written = d[first].io_count(Fault::Write);
            drop(v);
            all_kept(&d);
            overwritten += usize::from(!done && written > 8 && newest(&d[first]) <= since + 1);
        }
        all_kept(&d);
        trust(&d, want, &context);
        if done {
            return overwritten;
        }
    }
    panic!("{name}: never done");
}

#[test]
fn blocks_of_a_commit_that_an_absent_member_has_are_not_trusted() {
    let mut overwritten = 0;
    for (p, _) in redundant() {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        let mut rng = Rng(1);
        put(&mut v, &mut want, "old", bytes(&mut rng, 100_000)).unwrap();
        v.sync().unwrap();
        // One commit with a lot in it.
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 100_000,
        })
        .unwrap();
        let mut new = Namespace::new();
        put(&mut v, &mut new, "new", bytes(&mut rng, 150_000)).unwrap();
        let before = newest(&disks[0]);
        v.sync().unwrap();
        assert_eq!(newest(&disks[0]), before + 1);
        drop(v);
        for ahead in [0, p.members - 1] {
            let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            for (_, other) in d.iter().enumerate().filter(|(i, _)| *i != ahead) {
                without_slots_after(other, before);
            }
            overwritten += cut_without(&d, ahead, &want, p.name);
        }
    }
    assert!(overwritten > 50, "{overwritten}");
}

/// A member fails while data is written, when nothing else has room: from then
/// on the chunks that lack another member are used.
#[test]
fn a_full_pool_opens_its_other_chunks_when_a_member_fails() {
    let p = named("mirror2 on 4");
    let disks = FaultDisk::group(4, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    // (Chunks everywhere, before a member is away.)
    let root = v.root().unwrap();
    let f = v.create(root, b"before", 0o644).unwrap();
    let mut n = 0;
    while v.write_at(f, n, &[7; 64 * BLOCK_SIZE]).is_ok() {
        n += 64 * BLOCK_SIZE as u64;
    }
    v.truncate(f, 0).unwrap();
    v.unmount().unwrap();
    let block = [7u8; BLOCK_SIZE];
    let blocks = |n: usize| (n * BLOCK_SIZE) as u64;
    let mut met = 0;
    'cases: for (batched, fails, before_the_last) in
        (0..16).map(|i| (i & 1 != 0, 2 + ((i / 2) & 1), i / 4))
    {
        let context = alloc::format!("batched {batched}, {fails} fails at {before_the_last}");
        let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        let mut members = some(&d);
        members[0] = None;
        let mut v = open(&members, false);
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 100_000,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let f = v.create(root, b"fill", 0o644).unwrap();
        // Twice: the second time it is known how much there is room for.
        let mut fits = [0; 2];
        for n in &mut fits {
            v.truncate(f, 0).unwrap();
            for i in 0..RING_SLOTS as u32 + 4 {
                v.setattr(f, Some(0o600 + i), None, None, None, None)
                    .unwrap();
                v.sync().unwrap();
            }
            while v.write_at(f, blocks(*n), &block).is_ok() {
                *n += 1;
            }
            assert_eq!(v.write_at(f, blocks(*n), &block), Err(NxfsError::NoSpace));
            v.sync().unwrap();
        }
        // (It is not always the same to a block: the trees are not.)
        let n = fits[1] - 4;
        v.truncate(f, 0).unwrap();
        for i in 0..RING_SLOTS as u32 + 4 {
            v.setattr(f, Some(0o600 + i), None, None, None, None)
                .unwrap();
            v.sync().unwrap();
        }
        assert!(!v.store.dev.writes_degraded(), "{context}");
        for i in 0..n + 64 {
            if i + 1 + before_the_last == n {
                d[fails].arm(Fault::Vanish, 0);
            }
            let r = v.write_at(f, blocks(i), &block);
            // (If nothing went to it since then, nobody knows.)
            if r == Err(NxfsError::NoSpace) && !d[fails].fired() {
                continue 'cases;
            }
            r.unwrap_or_else(|e| panic!("{context}: {i} of {n}: {e:?}"));
        }
        v.sync().unwrap();
        assert_eq!(state(&v, fails), MemberState::Missing, "{context}");
        met += 1;
    }
    assert!(met == 16, "{met}");
}

/// What a scrub repaired is not durable: the member is left out, because a cache can show
/// the next scrub good blocks that never got to the disk.
#[test]
fn a_scrub_whose_flush_fails_leaves_the_member_out() {
    let mut met = 0;
    for (p, _) in redundant() {
        for m in 0..p.members {
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut rng = Rng(9);
            let mut want = Namespace::new();
            put(&mut v, &mut want, "data", bytes(&mut rng, 200_000)).unwrap();
            v.unmount().unwrap();
            let mut bad = disks[m].clone();
            for b in FIRST_DATA_BLOCK..bad.total_blocks() - TAIL_BLOCKS {
                let mut buf = [0u8; BLOCK_SIZE];
                bad.read_block(b, &mut buf).unwrap();
                if b % 3 == 0 && buf != [0u8; BLOCK_SIZE] {
                    bad.write_block(b, &[0x55; BLOCK_SIZE]).unwrap();
                }
            }
            bad.flush().unwrap();
            let mut v = open(&some(&disks), false);
            disks[m].arm(Fault::Flush, 0);
            let r = v.scrub();
            if !disks[m].fired() {
                continue; // no data there
            }
            met += 1;
            assert_eq!(r.map(|r| r.unrecoverable), Ok(0), "{} {m}", p.name);
            assert_eq!(state(&v, m), MemberState::Missing);
            let r = v.scrub().unwrap();
            assert_eq!(r.unrecoverable, 0);
            same(&mut v, &want, p.name);
            drop(v);
            // The next mount knows it, too.
            let v = open(&some(&disks), false);
            assert!(is_behind(state(&v, m)), "{} {m}", p.name);
        }
    }
    assert!(met > 12, "{met}");
}

/// The commit that makes a member current reaches one first that was current
/// before: a member that was just rebuilt, or is new, never has it alone. Also if the
/// power cut damages the slots that are being written.
#[test]
fn a_member_that_becomes_current_gets_the_slot_last() {
    let damaged = |d: &FaultDisk| {
        let total = d.total_blocks();
        let mut image = d.image.borrow_mut();
        for b in (0..RING_SLOTS).flat_map(|i| slot_blocks(total, i)) {
            if image.dirty.contains(&b) {
                image.durable.write_block(b, &[0; BLOCK_SIZE]).unwrap();
            }
        }
    };
    let mut met = 0;
    let mut all: Vec<_> = redundant().into_iter().map(|x| x.0).collect();
    all.push(named("mirror2"));
    for (n, p) in all.iter().enumerate() {
        let add = n + 1 == all.len();
        for m in 0..p.members {
            let m = if add { p.members } else { m };
            let disks = FaultDisk::group(p.members + 1, MEMBER_BLOCKS);
            let mut v = setup_volume(p, false, &disks[..p.members]);
            save(&mut v, "a").unwrap();
            drop(v);
            let mut without = some(&disks[..p.members]);
            if !add {
                without[m] = None;
                let mut v = open(&without, true);
                save(&mut v, "b").unwrap();
                drop(v);
            }
            let becomes = |d: &[FaultDisk]| {
                if add {
                    let old = some(&d[..p.members]);
                    if let Ok(mut v) = try_mount(&old, false) {
                        let _ = v.add_member(d[m].clone(), [9; 16]);
                    }
                    return;
                }
                if let Ok(mut v) = try_mount(&some(&d[..p.members]), false) {
                    while v.rebuild(1000).is_ok_and(|r| !r.done) {}
                }
            };
            for by in (0..p.members).chain(add.then_some(m)) {
                let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
                d[by].reset_counts();
                becomes(&d);
                let total = d[by].io_count(Fault::PowerCut);
                for back in 0..total.min(40) {
                    let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
                    d[by].arm(Fault::PowerCut, total - 1 - back);
                    becomes(&d);
                    // It keeps what it got, the others only what was flushed.
                    d[m].cut.set(false);
                    *d[m].arm.borrow_mut() = Arm::default();
                    d[m].clone().flush().unwrap();
                    let others = (0..p.members).filter(|&i| i != m);
                    others.clone().for_each(|i| damaged(&d[i]));
                    let last = others.map(|i| newest(&d[i].recovered())).max().unwrap();
                    let own = slots(&d[m]).iter().map(|s| s.1).max();
                    met += usize::from(own == Some(last));
                    assert!(
                        own.unwrap_or(0) <= last,
                        "{} {m}: cut {back} before the end of {by}: {own:?} {last}",
                        p.name
                    );
                }
            }
        }
    }
    assert!(met > 20, "{met}");
}

/// A received stream uses the chunks that a member's failure has opened, too,
/// also in a batch that has freed something.
#[test]
fn a_receive_uses_the_chunks_that_a_failure_opens() {
    let p = named("mirror2 on 4");
    let disks = FaultDisk::group(4, MEMBER_BLOCKS);
    let v = setup_volume(&p, false, &disks);
    v.unmount().unwrap();
    let block = [7u8; BLOCK_SIZE];
    let mut members = some(&disks);
    members[0] = None;
    let mut v = open(&members, false);
    let root = v.root().unwrap();
    let f = v.create(root, b"fill", 0o644).unwrap();
    v.sync().unwrap();
    fn write(v: &mut Vol, ino: u64, at: u64, block: &[u8]) -> Result<()> {
        v.receive_step(Class::Adding, Cost::write(1, 1, 1), |v| {
            let mut i = v.inode(ino)?;
            v.write_inner(ino, &mut i, at * BLOCK_SIZE as u64, block)?;
            v.put_inode(ino, &mut i)
        })
    }
    v.receive_step(Class::Giving, Cost::NONE, |_| Ok(()))
        .unwrap();
    let mut n = 0;
    while v.store.committed.total_used_blocks > 0 && n < 100_000 {
        if write(&mut v, f.ino, n, &block).is_err() {
            break;
        }
        n += 1;
    }
    assert!(n > 100 && n < 100_000, "{n}");
    drop(v);
    for early in 1..20 {
        let disks = FaultDisk::group(4, MEMBER_BLOCKS);
        let v = setup_volume(&p, false, &disks);
        v.unmount().unwrap();
        let mut members = some(&disks);
        members[0] = None;
        let mut v = open(&members, false);
        let root = v.root().unwrap();
        let f = v.create(root, b"fill", 0o644).unwrap();
        v.sync().unwrap();
        v.receive_step(Class::Giving, Cost::NONE, |_| Ok(()))
            .unwrap();
        for i in 0..n + 64 {
            if i + early == n {
                disks[2].arm(Fault::Vanish, 0);
            }
            write(&mut v, f.ino, i, &block)
                .unwrap_or_else(|e| panic!("{early}: {i} of {n}: {e:?}"));
        }
        v.sync().unwrap();
        assert_eq!(state(&v, 2), MemberState::Missing);
    }
}

/// A member fails while the labels are healed at the mount, and another one is
/// absent whose rebuild has not begun: the chunks of both take writes.
#[test]
fn a_rebuild_that_has_not_begun_blocks_nothing_after_a_failure_at_the_mount() {
    let p = named("mirror2 on 4");
    let mut met = 0;
    for (new, fails) in [(1, 3), (1, 2), (0, 3), (3, 1), (2, 0)] {
        let context = alloc::format!("{new} {fails}");
        let disks = FaultDisk::group(4, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        save(&mut v, "a").unwrap();
        let blank = FaultDisk::new_with_cut(MEMBER_BLOCKS, disks[0].cut.clone());
        v.replace_member(new as u16, blank, [7; 16]).unwrap();
        drop(v);
        let mut d = disks[fails].clone();
        let label = label_blocks(d.total_blocks())[2];
        d.write_block(label, &[0; BLOCK_SIZE]).unwrap();
        d.flush().unwrap();
        d.arm(Fault::Flush, 0);
        let mut members = some(&disks);
        members[new] = None;
        let mut v = open(&members, true);
        v.store.begin().unwrap();
        v.store.abort();
        assert_eq!(state(&v, fails), MemberState::Missing, "{context}");
        assert!(!v.is_read_only(), "{context}");
        let blocked = PoolHooks::blocked(&v.store.dev);
        for c in v.store.dev.chunks.values() {
            let shut = blocked.iter().any(|b| b.0 == c.logical);
            let end = c.logical + c.len;
            let overlap = v.store.pool_blocked.first_overlap(c.logical, end);
            assert_eq!(overlap.is_some(), shut, "{context}: {}", c.logical);
            met += usize::from(!shut);
        }
    }
    assert!(met > 0);
}

/// The room that is reported is what new chunks get, also without a member.
#[test]
fn the_room_for_new_chunks_is_what_they_get() {
    let mut fewer = 0;
    for (p, _) in redundant() {
        for more in 1..=p.members {
            let (disks, mut v) = grown(&p, more);
            let root = v.root().unwrap();
            let f = v.create(root, b"fill", 0o644).unwrap();
            let mut n = 0u64;
            while (0..disks.len()).any(|m| !v.store.dev.has_stripes(m as u16)) {
                let at = n * BLOCK_SIZE as u64;
                if v.write_at(f, at, &[7; BLOCK_SIZE]).is_err() {
                    break;
                }
                n += 1;
            }
            v.sync().unwrap();
            drop(v);
            for away in 0..=disks.len() {
                let mut members = some(&disks.iter().map(FaultDisk::fork).collect::<Vec<_>>());
                if away < disks.len() {
                    members[away] = None;
                }
                let context = alloc::format!("{} and {more} without {away}", p.name);
                let mut v = open(&members, true);
                let pool = &mut v.store.dev;
                let room = pool.growable();
                let mut got = 0;
                while let Some((_, len, _)) = pool.grow_chunk(1) {
                    got += len;
                }
                // (What is reported does not know of pieces that are too short for a chunk.)
                assert!(
                    got <= room && room - got < 2048,
                    "{context}: {got} of {room}"
                );
                fewer += usize::from(got > 0 && away < disks.len());
            }
        }
    }
    assert!(fewer > 0);
}

/// Sessions that never get to a commit do not make the absent member unknown, nor stop
/// the pool from being written.
#[test]
fn many_sessions_without_a_commit_do_no_harm() {
    for n in [1, 2, 3, 7, RING_SLOTS as usize, 2 * RING_SLOTS as usize + 1] {
        let p = named("mirror2");
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        save(&mut v, "a").unwrap();
        drop(v);
        let since = newest(&disks[0]);
        for _ in 0..n {
            let mut v = open(&[Some(disks[0].clone()), None], true);
            v.store.begin().unwrap();
            v.store.abort();
        }
        // One fence, not one for each session.
        assert_eq!(newest(&disks[0]), since + 1, "{n}");
        let mut v = open(&[Some(disks[0].clone()), None], true);
        save(&mut v, "b").unwrap();
        drop(v);
        let v = open(&some(&disks), false);
        assert!(is_behind(state(&v, 1)), "{n}");
        drop(v);
        trust(&disks, &Namespace::new(), &alloc::format!("{n} sessions"));
    }
}

/// The same when another member goes after some of them.
#[test]
fn sessions_without_another_member_leave_what_is_needed() {
    let p = named("mirror2 on 4");
    for n in [1, 2, 5, RING_SLOTS as usize + 1] {
        for (first, second) in [(2, 1), (3, 0), (0, 3), (1, 2)] {
            let context = alloc::format!("{n} without {first}, then without {second}");
            let disks = FaultDisk::group(4, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            save(&mut v, "a").unwrap();
            drop(v);
            let mut members = some(&disks);
            members[first] = None;
            for i in 0..=n {
                if i == n {
                    members[second] = None;
                }
                let Ok(mut v) = degraded(&members) else {
                    assert_eq!(i, n, "{context}");
                    break; // both have the only copies of something
                };
                v.store.begin().unwrap();
                v.store.abort();
            }
            trust(&disks, &Namespace::new(), &context);
        }
    }
}

/// An image on a full disk is not a member that failed.
#[test]
fn no_space_at_the_mount_drops_nobody() {
    let p = named("mirror2");
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    save(&mut v, "a").unwrap();
    v.unmount().unwrap();
    let last = newest(&disks[1]);
    let mut seen = [0; 2];
    for slot in [false, true] {
        for at in 0..4 {
            let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            if slot {
                without_slots_after(&d[1], last - 1);
            } else {
                let mut bad = d[1].clone();
                let b = label_blocks(bad.total_blocks())[1];
                bad.write_block(b, &[0; BLOCK_SIZE]).unwrap();
                bad.flush().unwrap();
            }
            d[1].arm(Fault::Write, at);
            d[1].arm.borrow_mut().full = true;
            let mut v = open(&some(&d), false);
            save(&mut v, "b").or_else(|_| save(&mut v, "c")).unwrap();
            assert_eq!(state(&v, 1), MemberState::Online, "{slot} {at}");
            seen[usize::from(slot)] += usize::from(d[1].fired());
        }
    }
    assert!(seen[0] > 0 && seen[1] > 0, "{seen:?}");
}

/// A write of a rebuild finds no space on the other member: the rebuild goes on, or can
/// be done again.
#[test]
fn a_rebuild_goes_on_when_there_is_space_again() {
    let p = named("mirror2");
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    drop(setup_volume(&p, false, &disks));
    let mut v = open(&[Some(disks[0].clone()), None], true);
    save(&mut v, "a").unwrap();
    drop(v);
    let mut met = 0;
    for full in 0..80 {
        let context = alloc::format!("full {full}");
        let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        d[0].arm(Fault::Write, full);
        d[0].arm.borrow_mut().full = true;
        let mut v = open(&some(&d), false);
        let mut r = v.rebuild(1000);
        if r.is_err() {
            assert_eq!(r, Err(NxfsError::NoSpace), "{context}");
            r = v.rebuild(1000);
        }
        assert!(r.unwrap().done, "{context}");
        met += usize::from(d[0].fired());
        assert!(v.members().iter().all(|m| m.is_online()), "{context}");
        drop(v);
        trust(&d, &Namespace::new(), &context);
    }
    assert!(met > 5, "{met}");
}

/// The last commit of a removal finds no space: the member stays known.
#[test]
fn a_removal_that_fails_at_its_end_keeps_the_member_known() {
    let p = named("mirror2");
    let mut met = 0;
    for sessions in 0..3 {
        for at in 0..12 {
            let context = alloc::format!("{sessions} at {at}");
            let (disks, mut v) = grown(&p, 1);
            save(&mut v, "a").unwrap();
            while !v.members()[2].removing {
                assert!(!v.remove_member(2, 1).unwrap().done);
            }
            drop(v);
            let mut members = some(&disks);
            members[2] = None;
            for _ in 0..sessions {
                let mut v = open(&members, true);
                v.store.begin().unwrap();
                v.store.abort();
            }
            let mut v = open(&members, false);
            disks[0].arm(Fault::Write, at);
            disks[0].arm.borrow_mut().full = true;
            let r = remove(&mut v, 2);
            drop(v);
            let v = try_mount(&some(&disks), false).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            if r.is_ok() {
                assert_eq!(v.members().len(), 2, "{context}");
                continue;
            }
            met += usize::from(v.members().len() == 3);
            drop(v);
            trust(&disks, &Namespace::new(), &context);
        }
    }
    assert!(met > 3, "{met}");
}

/// The destination of a stripe move is behind and fails, and the only other
/// member of that chunk is missing: the source still has everything.
#[test]
fn a_move_whose_destination_fails_stops_nobody() {
    let p = named("mirror2");
    let (disks, mut v) = grown(&p, 1);
    let mut want = Namespace::new();
    put(&mut v, &mut want, "a", bytes(&mut Rng(2), 100_000)).unwrap();
    v.sync().unwrap();
    // (Not by a removal: that makes chunks that member 0 has no part of.)
    let chunk = v.pool().chunks.values().find(|c| c.flags & CHUNK_DATA != 0);
    let chunk = chunk.unwrap().logical;
    let mv = v.store.dev.begin_move(chunk, 0).unwrap();
    assert_eq!((mv.from, mv.to), (0, 2));
    v.store
        .change_device_tree(T0, &|s| s.insert(DEVICE_TREE, mv.key(), &mv.encode()))
        .unwrap();
    drop(v);
    let mut v = open(
        &[Some(disks[0].clone()), Some(disks[1].clone()), None],
        true,
    );
    save(&mut v, "b").unwrap();
    drop(v);
    let (mut met, mut done) = (0, 0);
    for fault in [Fault::Write, Fault::Flush, Fault::Vanish] {
        for at in 0..60 {
            let context = alloc::format!("{fault:?} {at}");
            let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            let members = [Some(d[0].clone()), None, Some(d[2].clone())];
            let mut v = open(&members, true);
            d[2].arm(fault, at);
            let mut r = Ok(false);
            while r == Ok(false) {
                r = v.rebuild(64).map(|p| p.done);
            }
            let mut want = want.clone();
            put(&mut v, &mut want, "c", bytes(&mut Rng(3), 50_000))
                .and_then(|()| v.sync())
                .unwrap_or_else(|e| panic!("{context}: {e:?}"));
            met += usize::from(d[2].fired());
            done += usize::from(state(&v, 2) == MemberState::Online);
            same(&mut v, &want, &context);
            drop(v);
            all_kept(&d);
            let mut v = open(&[Some(d[0].clone()), None, None], true);
            same(&mut v, &want, &context);
            drop(v);
            trust(&d, &want, &context);
        }
    }
    assert!(met > 30 && done > 5, "{met} {done}");
}

/// A new device on which nothing has been rebuilt yet has nothing to protect: if
/// it fails, the pool goes on without it.
#[test]
fn a_rebuild_that_has_not_begun_binds_nobody() {
    let mut met = 0;
    for p in [named("mirror2"), named("raidz1")] {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut Rng(2), 100_000)).unwrap();
        drop(v);
        for again in [false, true] {
            for fault in [Fault::Write, Fault::Flush, Fault::Vanish] {
                let context = alloc::format!("{} again {again} {fault:?}", p.name);
                let mut d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
                let new = FaultDisk::new_with_cut(MEMBER_BLOCKS, d[0].cut.clone());
                let mut v = open(&some(&d), false);
                v.replace_member(1, new.clone(), [7; 16]).unwrap();
                d[1] = new.clone();
                if again {
                    drop(v);
                    v = open(&some(&d), false);
                }
                new.arm(fault, 0);
                let mut want = want.clone();
                put(&mut v, &mut want, "b", bytes(&mut Rng(3), 50_000))
                    .unwrap_or_else(|e| panic!("{context}: {e:?}"));
                v.sync().unwrap_or_else(|e| panic!("{context}: {e:?}"));
                assert!(new.fired(), "{context}");
                // (A discard that fails is no matter.)
                assert_ne!(state(&v, 1), MemberState::Online, "{context}");
                met += usize::from(state(&v, 1) == MemberState::Missing);
                same(&mut v, &want, &context);
                drop(v);
                all_kept(&d);
                trust(&d, &want, &context);
            }
        }
    }
    assert!(met >= 8, "{met}");
}

/// Who is absent is written down in the slot, which needs no room: a full pool can be
/// mounted without a member as often as one likes, and that member is still known.
#[test]
fn a_mount_of_a_full_pool_without_a_member_is_no_error() {
    let p = named("mirror2");
    for (degraded, clean) in [(false, false), (false, true), (true, false), (true, true)] {
        let context = alloc::format!("degraded {degraded}, clean {clean}");
        let (disks, mut v) = grown(&p, 1);
        let root = v.root().unwrap();
        let f = v.create(root, b"fill", 0o644).unwrap();
        let block = [7u8; BLOCK_SIZE];
        let mut n = 0u64;
        while v.write_at(f, n * BLOCK_SIZE as u64, &block).is_ok() {
            n += 1;
        }
        v.sync().unwrap();
        if clean {
            v.unmount().unwrap();
        } else {
            drop(v);
        }
        let mut members = some(&disks);
        members[2] = None;
        for i in 0..RING_SLOTS + 2 {
            let v = open(&members, degraded);
            v.unmount()
                .unwrap_or_else(|e| panic!("{context} {i}: {e:?}"));
        }
        trust(&disks, &Namespace::new(), &context);
    }
}

/// A fence stands for a session that has begun: it is not clean, even if the slot
/// before was.
#[test]
fn a_fence_is_not_a_clean_slot() {
    let p = named("mirror2");
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    save(&mut v, "a").unwrap();
    v.unmount().unwrap();
    let clean = || {
        let v = try_mount(&[Some(disks[0].clone()), None], true).unwrap();
        (
            v.store.generation(),
            v.store.committed.flags & SLOT_CLEAN != 0,
        )
    };
    let last = clean();
    assert!(last.1);
    let mut v = open(&[Some(disks[0].clone()), None], true);
    v.store.begin().unwrap();
    v.store.abort();
    drop(v);
    assert_eq!(clean(), (last.0 + 1, false));
}

/// Two members are rebuilt and one of them fails: that is an error, whichever
/// comes first.
#[test]
fn a_rebuild_is_not_done_if_one_of_two_failed() {
    let p = named("mirror3");
    let mut met = [0; 2];
    for bad in 0..2 {
        for at in (0..150).step_by(5) {
            for fault in [Fault::Write, Fault::Vanish] {
                let context = alloc::format!("{bad} {fault:?} at {at}");
                let disks = FaultDisk::group(3, MEMBER_BLOCKS);
                let mut v = setup_volume(&p, false, &disks);
                save(&mut v, "a").unwrap();
                drop(v);
                let new = FaultDisk::group(2, MEMBER_BLOCKS);
                let mut v = open(&[Some(disks[0].clone()), None, None], true);
                for (i, new) in (0u8..).zip(&new) {
                    v.replace_member(u16::from(i) + 1, new.clone(), [i + 7; 16])
                        .unwrap();
                }
                new[bad].arm(fault, at);
                let r = loop {
                    match v.rebuild(8) {
                        Ok(r) if !r.done => {}
                        r => break r,
                    }
                };
                let online = v.members().iter().all(|m| m.is_online());
                assert_eq!(r.is_ok(), online, "{context}: {:?}", states(&v));
                if r.is_err() {
                    assert_eq!(state(&v, bad + 1), MemberState::Missing, "{context}");
                    // The other one can still be finished.
                    for _ in 0..1000 {
                        let _ = v.rebuild(1000);
                    }
                    assert_eq!(state(&v, 2 - bad), MemberState::Online, "{context}");
                    met[bad] += 1;
                }
            }
        }
    }
    assert!(met[0] > 1 && met[1] > 1, "{met:?}");
}

/// A new member fails before it has a slot: the others go on without it, with the
/// same labels as before.
#[test]
fn a_new_member_that_fails_changes_no_other() {
    let p = named("mirror2");
    let (mut met, mut added) = (0, 0);
    for fault in [Fault::Write, Fault::Flush, Fault::Vanish, Fault::PowerCut] {
        for at in 0..60 {
            let context = alloc::format!("{fault:?} {at}");
            let disks = FaultDisk::group(3, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks[..2]);
            save(&mut v, "a").unwrap();
            let labels = || {
                let mut b = [0; BLOCK_SIZE];
                disks[0]
                    .read_block(label_blocks(MEMBER_BLOCKS as u64)[0], &mut b)
                    .unwrap();
                b.to_vec()
            };
            let before = labels();
            disks[2].arm(fault, at);
            if v.add_member(disks[2].clone(), [9; 16]).is_ok() {
                added += 1;
                continue;
            }
            met += 1;
            if fault != Fault::PowerCut {
                save(&mut v, "b").unwrap_or_else(|e| panic!("{context}: {e:?}"));
            }
            drop(v);
            all_kept(&disks);
            assert!(labels() == before, "{context}");
            // All of them, also if the last one does not know what it is.
            let mut v = open(&some(&disks), false);
            save(&mut v, "c").unwrap_or_else(|e| panic!("{context}: {e:?}"));
            finish_rebuild(&mut v, &context);
            assert!(v.members().iter().all(|m| m.is_online()), "{context}");
            assert!(v.check().ok());
        }
    }
    assert!(met > 20 && added > 20, "{met} {added}");
}
