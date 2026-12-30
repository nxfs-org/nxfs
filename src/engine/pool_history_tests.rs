// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Pools: random histories of devices that come and go, fail, and lose power, on the
//! real engine. A list of what was reported says whether an opened pool is right.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::format::*;
use super::fs::*;
use super::pool::{Pool, PoolError, PoolOptions, PoolShape};
use super::review4_tests::{Disk, Power, Rng};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;

pub(super) type Vol = Volume<Pool<Disk>>;
/// What is wrong, in words.
type Outcome<T> = core::result::Result<T, String>;
type R<T> = core::result::Result<T, NxfsError>;
pub(super) const NOW: (u64, u32) = (1000, 0);
const GROUP: u32 = 2048;

pub(super) fn new_pool(profile: u8, sizes: &[u64]) -> (Rc<Power>, Vec<Disk>, Vol) {
    let power = Rc::new(Power::default());
    let disks: Vec<Disk> = sizes.iter().map(|s| Disk::new(*s, &power)).collect();
    let shape = PoolShape::of(profile, GROUP).unwrap();
    let v = Volume::format_pool(disks.clone(), &shape, UUID, HKEY, NOW, 0);
    let v = v.unwrap_or_else(|e| panic!("format {profile} {sizes:?}: {e:?}"));
    (power, disks, v)
}

pub(super) fn save(v: &mut Vol, name: &str, data: &[u8]) -> R<()> {
    let root = v.root()?;
    let f = match v.lookup(root, name.as_bytes()) {
        Err(NxfsError::NotFound) => v.create(root, name.as_bytes(), 0o644)?,
        f => f?,
    };
    let mut at = 0;
    while at < data.len() {
        at += v.write_at(f, at as u64, &data[at..])?;
    }
    Ok(())
}

pub(super) fn load(v: &mut Vol, name: &str) -> R<Vec<u8>> {
    let root = v.root()?;
    let f = v.lookup(root, name.as_bytes())?;
    let mut data = vec![0; v.getattr(f)?.size as usize];
    let n = v.read_at(f, 0, &mut data)?;
    assert_eq!(n, data.len());
    Ok(data)
}

/// A pattern that names its writer.
pub(super) fn bytes(n: u64, len: usize) -> Vec<u8> {
    let mut r = Rng(n);
    (0..len.div_ceil(8))
        .flat_map(|_| r.next().to_le_bytes())
        .take(len)
        .collect()
}

pub(super) fn clean(v: &mut Vol, what: &str) {
    let r = v.check();
    assert!(r.ok(), "{what}: {:#?}", r.problems);
}

pub(super) const SHAPES: [(u8, &[u64], usize); 7] = [
    (PROFILE_SINGLE, &[8192], 0),
    (PROFILE_MIRROR2, &[8192; 2], 1),
    (PROFILE_MIRROR2, &[8192; 3], 1),
    (PROFILE_MIRROR3, &[8192; 3], 2),
    (PROFILE_RAIDZ1, &[8192; 3], 1),
    (PROFILE_RAIDZ1, &[8000, 12_000, 10_000, 8192], 1),
    (PROFILE_RAIDZ2, &[8192; 5], 2),
];

/// Make, write, check, mount again: with all members, and without as many as may be lost.
#[test]
fn every_shape_can_be_made_and_mounted() {
    for (profile, sizes, lose) in SHAPES {
        let what = format!("profile {profile}, {} members", sizes.len());
        let (_, disks, mut v) = new_pool(profile, sizes);
        clean(&mut v, &what);
        for i in 0..20u64 {
            save(&mut v, &format!("f{i}"), &bytes(i, 30_000)).unwrap();
        }
        clean(&mut v, &what);
        v.unmount().unwrap();
        let there = |v: &mut Vol, what: &str| {
            for i in 0..20u64 {
                let got = load(v, &format!("f{i}")).unwrap();
                assert!(got == bytes(i, 30_000), "{what}: file {i}");
            }
        };
        let mut v = Volume::mount_pool(disks.clone(), false, NOW).unwrap();
        assert!(!v.is_read_only(), "{what}: {:?}", v.why_read_only());
        there(&mut v, &what);
        clean(&mut v, &what);
        v.unmount().unwrap();
        for away in 0..sizes.len() {
            let mut some: Vec<Disk> = disks.iter().map(|d| d.fork(true)).collect();
            for _ in 0..lose {
                some.remove(away % some.len());
            }
            if lose == 0 {
                continue;
            }
            let what = format!("{what}, without {away}");
            let mut v = Volume::mount_pool(some.clone(), true, NOW).unwrap();
            there(&mut v, &what);
            drop(v);
            let opts = PoolOptions {
                degraded: true,
                ..PoolOptions::default()
            };
            let mount = |d: &Vec<Disk>| {
                Vol::mount_pool_with(d.clone(), NOW, &MountOptions::default(), &opts).unwrap()
            };
            let mut v = mount(&some);
            assert!(!v.is_read_only(), "{what}: {:?}", v.why_read_only());
            save(&mut v, "new", &bytes(99, 50_000)).unwrap();
            clean(&mut v, &what);
            v.unmount().unwrap();
            let mut v = mount(&some);
            there(&mut v, &what);
            assert!(load(&mut v, "new").unwrap() == bytes(99, 50_000));
            clean(&mut v, &what);
            v.unmount().unwrap();
        }
    }
}

// ------------------------------------------------------------ scrub and bad blocks

pub(super) const MORE: PoolOptions = PoolOptions {
    read_only: false,
    degraded: true,
    part: None,
};

pub(super) fn mount_some(disks: &[Disk]) -> Vol {
    let v = Vol::mount_pool_with(disks.to_vec(), NOW, &MountOptions::default(), &MORE).unwrap();
    assert!(!v.is_read_only(), "{:?}", v.why_read_only());
    v
}

/// No small reader can read a pool, so it has no subvolume that says that one can.
#[test]
fn a_pool_has_no_basic_subvolume() {
    let power = Rc::new(Power::default());
    let disks: Vec<Disk> = (0..2).map(|_| Disk::new(8192, &power)).collect();
    let shape = PoolShape::of(PROFILE_MIRROR2, GROUP).unwrap();
    let r = Volume::format_pool(disks, &shape, UUID, HKEY, NOW, WITH_BASIC);
    assert_eq!(r.map(|_| ()), Err(NxfsError::BasicSubvolume));
    // One made by force is damage.
    let (_, _, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    v.admin_txn(Class::Adding, Cost::ROOTS, |v| {
        v.edit_subvol(FIRST_SUBVOL, |sv| sv.flags |= SUBVOL_BASIC)
    })
    .unwrap();
    let r = v.check();
    assert!(r.problems.iter().any(|p| p.contains("basic")), "{r:?}");
    let log = v.repair(RepairOptions::default()).unwrap();
    let told = |a: &String| a.contains("is no basic one any more");
    assert!(log.actions.iter().any(told), "{log:#?}");
    assert!(log.after.ok(), "{log:#?}");
}

/// A pool that was mounted for reading keeps the rules of a mount for writing when it
/// is to be written: enough members, the fence, a number of its own for the session.
#[test]
fn a_pool_is_written_after_it_was_only_read() {
    let (_, disks, mut v) = new_pool(PROFILE_MIRROR2, &[8192; 2]);
    let first = v.members()[0].uuid;
    fill(&mut v, 0, 6);
    v.unmount().unwrap();
    for degraded in [false, true] {
        let halves = [forks(&disks), forks(&disks)];
        let mut sessions = BTreeSet::new();
        for (i, half) in halves.iter().enumerate() {
            let opts = PoolOptions {
                read_only: true,
                degraded,
                part: None,
            };
            let own = vec![half[i].clone()];
            let mut v = Vol::mount_pool_with(own, NOW, &MountOptions::default(), &opts).unwrap();
            let before = v.store.last_commit();
            let r = v.remount(false, NOW);
            if !degraded {
                assert_eq!(r, Err(NxfsError::ReadOnly));
                assert_eq!(v.why_read_only(), Some(&WhyReadOnly::MembersMissing));
                assert_eq!(v.store.last_commit(), before);
                continue;
            }
            r.unwrap();
            // The fence, at once.
            assert!(v.store.last_commit().generation > before.generation);
            let slot = crate::format::slot::SlotRef::over(&v.store.slot_bytes()[..]).unwrap();
            let session = slot.session_id();
            assert!(session != 0 && session == v.store.session_id());
            assert!(sessions.insert(session));
            fill(&mut v, 6 + 6 * i as u64, 12 + 6 * i as u64);
            v.unmount().unwrap();
        }
        if degraded {
            // Two parts with changes of their own: one is chosen while it is only read,
            // and the other one is still known when it comes back.
            let both = vec![halves[0][0].clone(), halves[1][1].clone()];
            let opts = PoolOptions {
                read_only: true,
                degraded: true,
                part: Some(first),
            };
            let mut v = Vol::mount_pool_with(both, NOW, &MountOptions::default(), &opts).unwrap();
            v.remount(false, NOW).unwrap();
            while !v.rebuild(1000).unwrap().done {}
            all_there(&mut v, 12, "the chosen part");
            clean(&mut v, "the chosen part");
        }
    }
}

/// Files `from..to`: written, preallocated in part, some deleted again.
pub(super) fn fill(v: &mut Vol, from: u64, to: u64) {
    let root = v.root().unwrap();
    for i in from..to {
        let name = format!("f{i}");
        save(v, &name, &bytes(i, 3000 + 7000 * (i % 9) as usize)).unwrap();
        let f = v.lookup(root, name.as_bytes()).unwrap();
        if i % 3 == 0 {
            v.fallocate(f, FALLOC_KEEP_SIZE, 100_000, 60_000).unwrap();
        }
        if i % 5 == 4 {
            v.unlink(root, name.as_bytes()).unwrap();
        }
        if i % 4 == 0 {
            v.sync().unwrap();
        }
    }
    v.sync().unwrap();
}

pub(super) fn all_there(v: &mut Vol, to: u64, what: &str) {
    for i in (0..to).filter(|i| i % 5 != 4) {
        let got = load(v, &format!("f{i}")).unwrap_or_else(|e| panic!("{what}: file {i}: {e:?}"));
        let good = got == bytes(i, 3000 + 7000 * (i % 9) as usize);
        assert!(good, "{what}: file {i}");
    }
}

/// Every choice of `k` of `n`, as lists of who is left.
pub(super) fn without(n: usize, k: usize) -> Vec<Vec<usize>> {
    (0..1u32 << n)
        .filter(|m| m.count_ones() as usize == n - k)
        .map(|m| (0..n).filter(|i| m >> i & 1 != 0).collect())
        .collect()
}

pub(super) fn forks(disks: &[Disk]) -> Vec<Disk> {
    disks.iter().map(|d| d.fork(true)).collect()
}

/// Every volume that is left when `lose` members are gone has everything.
pub(super) fn any_may_go(disks: &[Disk], lose: usize, files: u64, what: &str) {
    for left in without(disks.len(), lose) {
        let some: Vec<Disk> = left.iter().map(|&d| disks[d].fork(true)).collect();
        let mut v = mount_some(&some);
        let what = format!("{what}, only {left:?}");
        all_there(&mut v, files, &what);
        clean(&mut v, &what);
    }
}

/// Damage about every third block of the data region of `d` for which `may` says so.
fn rot(d: &Disk, r: &mut Rng, may: &dyn Fn(u64, &[u8]) -> bool) -> u64 {
    let mut i = d.img.borrow_mut();
    let i = &mut *i;
    let mut n = 0;
    for (&b, data) in i.dur.iter_mut() {
        if b < 64 || b >= i.size - 17 || r.below(3) > 0 || !may(b, &data[..]) {
            continue;
        }
        n += 1;
        if r.below(4) == 0 {
            i.bad.insert(b);
        } else {
            Rc::make_mut(data)[r.below(4096) as usize] ^= 1 << r.below(8);
        }
    }
    n
}

/// As many members as may be lost are full of bad blocks: a scrub makes all good.
#[test]
fn a_scrub_makes_every_copy_right() {
    for (profile, sizes, lose) in SHAPES {
        for seed in 0..3u64 {
            let mut r = Rng(seed * 100 + u64::from(profile) + sizes.len() as u64);
            let what = format!("profile {profile}, {} members, {seed}", sizes.len());
            let (_, disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 30);
            let good = v.scrub().unwrap();
            assert_eq!((good.bad, good.unrecoverable), (0, 0), "{what}: {good:?}");
            assert_eq!(good.unverifiable_mismatch, 0, "{what}: {good:?}");
            v.unmount().unwrap();
            let first = r.below(sizes.len() as u64) as usize;
            for k in 0..lose {
                assert!(rot(&disks[(first + k) % sizes.len()], &mut r, &|_, _| true) > 0);
            }
            let mut v = mount_some(&disks);
            let found = v.scrub().unwrap();
            assert_eq!(found.unrecoverable, 0, "{what}: {found:?}");
            assert_eq!(found.bad, found.healed, "{what}: {found:?}");
            assert_eq!(found.bad > 0, lose > 0, "{what}: {found:?}");
            assert_eq!((found.blocks, found.copies), (good.blocks, good.copies));
            let again = v.scrub().unwrap();
            assert_eq!(
                (again.bad, again.unrecoverable),
                (0, 0),
                "{what}: {again:?}"
            );
            clean(&mut v, &what);
            v.unmount().unwrap();
            any_may_go(&disks, lose, 30, &what);
        }
    }
}

/// Member `a` was away while the others wrote. Then other members have bad blocks, as
/// many as may be lost: in what is older than that also with one more, for `a` has it.
#[test]
fn a_rebuild_finds_every_good_copy() {
    for (profile, sizes, lose) in SHAPES.into_iter().filter(|s| s.2 > 0) {
        for a in 0..sizes.len() {
            let mut r = Rng(a as u64 * 100 + u64::from(profile) + sizes.len() as u64);
            let what = format!("profile {profile}, {} members, {a} was away", sizes.len());
            let (_, disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 20);
            v.unmount().unwrap();
            let old: Vec<_> = disks.iter().map(|d| d.img.borrow().dur.clone()).collect();
            let mut some = disks.clone();
            some.remove(a);
            let mut v = mount_some(&some);
            fill(&mut v, 20, 40);
            let used = v.scrub().unwrap();
            assert_eq!((used.bad, used.unrecoverable), (0, 0), "{what}: {used:?}");
            v.unmount().unwrap();
            for k in 1..=lose {
                // (Row for row the same: nothing there has changed since.)
                let d = (a + k) % sizes.len();
                let same = |b: u64, data: &[u8]| {
                    let zeros = data.iter().all(|b| *b == 0);
                    k < lose || !zeros && old[d].get(&b).is_some_and(|o| o[..] == *data)
                };
                rot(&disks[d], &mut r, &same);
            }
            let mut v = mount_some(&disks);
            let mut steps = 0;
            loop {
                let p = v.rebuild(1 + r.below(900)).unwrap();
                assert_eq!(p.lost, 0, "{what}: {:?}", v.lost_blocks());
                steps += 1;
                if p.done {
                    break;
                }
                save(&mut v, "between", &bytes(steps, 20_000)).unwrap();
            }
            assert!(v.members().iter().all(|m| m.is_online()));
            // (What the rebuild had no reason to look at.)
            let left = v.scrub().unwrap();
            assert_eq!((left.unrecoverable, left.bad), (0, left.healed), "{what}");
            let left = v.scrub().unwrap();
            assert_eq!((left.unrecoverable, left.bad), (0, 0), "{what}: {left:?}");
            clean(&mut v, &what);
            v.unmount().unwrap();
            any_may_go(&disks, lose, 40, &what);
        }
    }
}

// ------------------------------------------------------------ members come and go

/// Pools with one member more than their widest chunk needs, and how many may be lost.
pub(super) const ROOMY: [(u8, &[u64], usize); 5] = [
    (PROFILE_SINGLE, &[8192; 2], 0),
    (PROFILE_MIRROR2, &[8192; 3], 1),
    (PROFILE_MIRROR3, &[8192; 4], 2),
    (PROFILE_RAIDZ1, &[8192; 4], 1),
    (PROFILE_RAIDZ2, &[8192; 5], 2),
];

pub(super) fn uuid_of(n: u64) -> [u8; 16] {
    let mut id = [0xCD; 16];
    id[..8].copy_from_slice(&n.to_le_bytes());
    id
}

/// POOLS 12, cases 18 and 21: a member is removed in very small steps. Files change in
/// between, and the members that get its stripes go away and come back, also in the
/// middle of their rebuild. In the end the others have everything, whoever is lost.
#[test]
fn stripes_move_while_everything_changes() {
    let (mut away, mut stopped, mut between, mut finished) = (0, 0, 0, 0);
    let seeds = from_environment("NXFS_HISTORIES", 5);
    for (profile, sizes, lose) in ROOMY {
        for seed in 0..seeds {
            let mut r = Rng(seed * 1000 + u64::from(profile));
            let what = format!("profile {profile}, seed {seed}");
            let (power, mut disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 25);
            // The full width of RAID-Z finds a place only on a new member.
            let more = Disk::new(8192, &power);
            v.add_member(more.clone(), uuid_of(7)).unwrap();
            disks.push(more);
            let leaving = r.below(sizes.len() as u64) as u16;
            let mut files: BTreeMap<u64, u64> = BTreeMap::new();
            let mut n = 0;
            let mut left = 400;
            loop {
                left -= 1;
                assert!(left > 0, "{what}: no end");
                match r.below(if left < 200 { 3 } else { 10 }) {
                    0..=3 => {
                        let budget = 1 + r.below(if left < 200 { 2000 } else { 25 });
                        let p = v.remove_member(leaving, budget);
                        let p = p.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                        assert!(v.lost_blocks().is_empty(), "{what}: {:?}", v.lost_blocks());
                        if p.done {
                            break;
                        }
                    }
                    4..=7 => {
                        let f = r.below(6);
                        n += 1;
                        between += u64::from(!v.pool().moves.is_empty());
                        save(&mut v, &format!("g{f}"), &bytes(n, 60_000)).unwrap();
                        files.insert(f, n);
                    }
                    8 if lose > 0 => {
                        // Whoever gets a stripe now, or any other one but the leaving.
                        let to = v.pool().moves.first().map(|mv| mv.to);
                        let mut any = || r.below(v.members().len() as u64) as usize;
                        let seat = to.unwrap_or_else(|| v.members()[any()].seat);
                        let others = v.members().iter().filter(|m| m.seat != seat);
                        let lack = others.filter(|m| !m.is_online()).count();
                        if seat == leaving || lack >= lose {
                            continue;
                        }
                        let m = v.members().iter().find(|m| m.seat == seat).unwrap();
                        let gone = Rc::clone(&m.dev.as_ref().unwrap().img);
                        v.unmount().unwrap();
                        let mut some = disks.clone();
                        some.retain(|d| !Rc::ptr_eq(&d.img, &gone));
                        v = mount_some(&some);
                        away += 1;
                        // (Much, so that places are used again that the move has passed.)
                        for f in (0..1 + r.below(8)).flat_map(|_| 0..8) {
                            n += 1;
                            let len = if f < 6 { 60_000 } else { 90_000 };
                            save(&mut v, &format!("g{f}"), &bytes(n, len)).unwrap();
                            files.insert(f, n);
                        }
                        if r.below(2) == 0 {
                            v.unmount().unwrap();
                        }
                        v = mount_some(&disks);
                    }
                    _ => {
                        let p = v.rebuild(1 + r.below(200)).unwrap();
                        assert_eq!(p.lost, 0, "{what}");
                        if r.below(2) == 0 {
                            stopped += u64::from(!p.done);
                            v = mount_some(&disks);
                        }
                    }
                }
            }
            finished += 1;
            while !v.rebuild(5000).unwrap().done {}
            let s = v.scrub().unwrap();
            assert_eq!((s.bad, s.unrecoverable), (0, 0), "{what}: {s:?}");
            clean(&mut v, &what);
            v.unmount().unwrap();
            disks.remove(leaving.into());
            for left in without(disks.len(), lose) {
                let some: Vec<Disk> = left.iter().map(|&d| disks[d].fork(true)).collect();
                let mut v = mount_some(&some);
                let what = format!("{what}, only {left:?}");
                all_there(&mut v, 25, &what);
                for (f, &n) in &files {
                    let len = if *f < 6 { 60_000 } else { 90_000 };
                    let got = load(&mut v, &format!("g{f}")).unwrap();
                    assert!(got == bytes(n, len), "{what}: g{f}");
                }
                clean(&mut v, &what);
            }
        }
    }
    std::println!("away {away}, stopped {stopped}, between {between}, finished {finished}");
    assert!(away > 5 && stopped > 0 && between > 20);
}

/// POOLS 12, case 6: each change of members with the power gone at each write. What was
/// there is there, and the change can be made again.
#[test]
fn members_change_with_a_power_cut_at_each_write() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Add,
        Replace(u16),
        Remove(u16),
    }
    let step = from_environment("NXFS_STEP", 7);
    for (profile, sizes, lose) in ROOMY {
        let (power, disks, mut v) = new_pool(profile, sizes);
        fill(&mut v, 0, 12);
        // One that was a member until it was replaced: it still has labels and slots.
        let new = Disk::new(8192, &power);
        let mut disks = disks;
        if lose > 0 {
            v.replace_member(0, new.clone(), uuid_of(1)).unwrap();
            while !v.rebuild(5000).unwrap().done {}
        } else {
            v.add_member(new.clone(), uuid_of(1)).unwrap();
        }
        let used = if lose > 0 {
            core::mem::replace(&mut disks[0], new)
        } else {
            disks.push(new);
            Disk::new(8192, &power)
        };
        v.unmount().unwrap();
        // In a mirror it can be used alone after that. Then the pool is not opened as long
        // as it is there and was not cleared.
        let alone = matches!(profile, PROFILE_MIRROR2 | PROFILE_MIRROR3);
        if alone {
            let v = Vol::mount_pool_with(vec![used.clone()], NOW, &MountOptions::default(), &MORE);
            let mut v = v.unwrap();
            save(&mut v, "other", &bytes(5, 9000)).unwrap();
            v.unmount().unwrap();
        }
        let label_of = |d: &Disk| {
            let i = d.img.borrow();
            let places = [16, 48, i.size - 17].into_iter();
            let mut labels = places.filter_map(|b| Label::decode(i.dur.get(&b)?, b).ok());
            labels.next().map(|l| l.device_uuid)
        };
        let old = label_of(&used).filter(|_| alone);
        disks.push(used);
        let mut changes = vec![Change::Add];
        if lose > 0 {
            changes.push(Change::Replace(1));
        }
        // (A row of RAID-Z is on all members here, so nobody could take a stripe.)
        if profile <= PROFILE_MIRROR3 {
            changes.push(Change::Remove(1));
        }
        for change in changes {
            let mut at = 0;
            loop {
                let what = format!("profile {profile}, {change:?}, cut at {at}");
                let power = Rc::new(Power::default());
                let mine: Vec<Disk> = disks
                    .iter()
                    .map(|d| {
                        let f = d.fork(true);
                        Disk {
                            img: f.img,
                            power: Rc::clone(&power),
                        }
                    })
                    .collect();
                let (spare, pool) = mine.split_last().unwrap();
                let run = |v: &mut Vol, id: u64| -> R<()> {
                    match change {
                        Change::Add => v.add_member(spare.clone(), uuid_of(id)).map(|_| ()),
                        Change::Replace(m) => {
                            v.replace_member(m, spare.clone(), uuid_of(id))?;
                            while !v.rebuild(300)?.done {}
                            Ok(())
                        }
                        Change::Remove(m) => {
                            while !v.remove_member(m, 300)?.done {}
                            Ok(())
                        }
                    }
                };
                let mut v = mount_some(pool);
                power.left.set(Some(at));
                let r = run(&mut v, 2);
                let cut = power.off.get();
                // (A member that is gone is gone, also if its labels are still there.)
                let gone = matches!(change, Change::Remove(_)) && r.is_ok();
                assert!(r.is_err() == cut || gone, "{what}: {r:?}");
                drop(v);
                power.off.set(false);
                power.left.set(None);
                let mut rng = Rng(at);
                for d in &mine {
                    d.cut(&mut rng, at % 3);
                }
                // All are plugged in, also the one that is no member, or not yet.
                let mount = |d: &[Disk]| {
                    Vol::mount_pool_with(d.to_vec(), NOW, &MountOptions::default(), &MORE)
                };
                let mut r = mount(&mine);
                if old.is_some() && label_of(spare) == old {
                    let e = r.as_ref().err().map(PoolError::reason);
                    assert!(
                        matches!(e, Some(PoolError::UsedInParts(_))),
                        "{what}: {e:?}"
                    );
                    r = mount(pool);
                }
                let mut v = r.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert!(!v.is_read_only(), "{what}: {:?}", v.why_read_only());
                all_there(&mut v, 12, &what);
                clean(&mut v, &what);
                // Again, or what is left of it.
                let has = |v: &Vol, id| v.members().iter().any(|m| m.uuid == uuid_of(id));
                let done = match change {
                    Change::Add | Change::Replace(_) => has(&v, 2),
                    Change::Remove(m) => v.members().iter().all(|o| o.seat != m),
                };
                let r = if done { Ok(()) } else { run(&mut v, 3) };
                assert_eq!(r, Ok(()), "{what}: again");
                while !v.rebuild(5000).unwrap().done {}
                all_there(&mut v, 12, &what);
                let s = v.scrub().unwrap();
                assert_eq!((s.bad, s.unrecoverable), (0, 0), "{what}: {s:?}");
                clean(&mut v, &what);
                let current: Vec<_> = v.members().iter().map(|m| m.uuid).collect();
                v.unmount().unwrap();
                // Without as many as may be lost.
                let of_pool = |d: &&Disk| {
                    let i = d.img.borrow();
                    let l = i.dur.get(&16).and_then(|b| Label::decode(b, 16).ok());
                    l.is_some_and(|l| current.contains(&l.device_uuid))
                };
                let left: Vec<Disk> = mine.iter().filter(of_pool).cloned().collect();
                assert_eq!(left.len(), current.len(), "{what}");
                if at % 5 == 0 {
                    any_may_go(&left, lose, 12, &what);
                }
                if !cut {
                    break;
                }
                at += step;
            }
        }
    }
}

// ------------------------------------------------------------ histories

/// What the volume holds after a commit.
#[derive(Clone)]
struct State {
    parent: usize,
    files: BTreeMap<u8, (u64, usize)>,
}

#[derive(Default, Debug)]
struct Count {
    opened: u64,
    refused: u64,
    needless: u64,
    parts: u64,
    cuts: u64,
    failed: u64,
    commits: u64,
    rebuilt: u64,
    scrubbed: u64,
    remounted: u64,
    added: u64,
    replaced: u64,
    removed: u64,
    moving: u64,
    no_room: u64,
    /// Used in parts, and none of them can be read.
    unreadable: u64,
}

struct World {
    rng: Rng,
    power: Rc<Power>,
    disks: Vec<Disk>,
    ids: Vec<[u8; 16]>,
    states: Vec<State>,
    /// The newest state that was reported while a device was in use.
    holds: Vec<usize>,
    /// States that the user gave up.
    given_up: BTreeSet<usize>,
    /// The pool asked a question, and nobody has answered it yet.
    asked: bool,
    /// Members come and go for good.
    changes: bool,
    /// Disks that were to become members in this session, or were removed: what they
    /// were before.
    was: BTreeMap<usize, ([u8; 16], usize)>,
    log: Vec<String>,
}

impl World {
    fn new(seed: u64, profile: u8, sizes: &[u64]) -> Self {
        let (power, disks, v) = new_pool(profile, sizes);
        let ids = v.members().iter().map(|m| m.uuid).collect();
        v.unmount().unwrap();
        World {
            rng: Rng(seed),
            power,
            holds: vec![0; disks.len()],
            disks,
            ids,
            states: vec![State {
                parent: 0,
                files: BTreeMap::new(),
            }],
            given_up: BTreeSet::new(),
            asked: false,
            changes: false,
            was: BTreeMap::new(),
            log: Vec::new(),
        }
    }

    /// Whether state `a` is `b` or one before it.
    fn before(&self, a: usize, mut b: usize) -> bool {
        while b > a {
            b = self.states[b].parent;
        }
        a == b
    }

    /// The state that the volume shows.
    fn shown(&self, v: &mut Vol) -> Outcome<usize> {
        let n = match load(v, "state") {
            Ok(b) if b.len() < 8 => return Err("half a state".into()),
            Ok(b) => u64::from_le_bytes(b[..8].try_into().unwrap()) as usize,
            Err(NxfsError::NotFound) => 0,
            Err(e) => return Err(format!("cannot read the state: {e:?}")),
        };
        for (f, &(what, len)) in &self.states[n].files {
            match load(v, &format!("f{f}")) {
                Ok(b) if b == bytes(what, len) => {}
                Ok(_) => return Err(format!("state {n}: file {f} is wrong")),
                Err(e) => return Err(format!("state {n}: file {f}: {e:?}")),
            }
        }
        Ok(n)
    }

    /// One mount, with whatever goes wrong in it.
    fn session(&mut self, count: &mut Count) -> Outcome<()> {
        let n = self.disks.len();
        // Who is here.
        let all = self.rng.below(3) > 0;
        let mut here: Vec<usize> = (0..n).filter(|_| all || self.rng.below(3) > 0).collect();
        if here.is_empty() {
            here.push(self.rng.below(n as u64) as usize);
        }
        let mut opts = PoolOptions {
            read_only: self.rng.below(8) == 0,
            degraded: self.rng.below(2) == 0,
            part: None,
        };
        self.log.push(format!("open {here:?} {opts:?}"));
        // What goes wrong: the power, or a device.
        if self.rng.below(3) == 0 {
            let at = self.rng.below(60) * self.rng.below(12);
            self.power.left.set(Some(at));
            self.log.push(format!("  power for {at} writes"));
        }
        if self.rng.below(4) == 0 {
            let d = here[self.rng.below(here.len() as u64) as usize];
            let kind = ['w', 'f', 'd'][self.rng.below(3) as usize];
            let at = self.rng.below(60) * self.rng.below(12);
            self.disks[d].img.borrow_mut().fuse = Some((kind, at));
            self.log
                .push(format!("  device {d} fails: {kind} after {at}"));
            count.failed += 1;
        }
        let r = self.mounted(&here, &mut opts, count);
        // The end: whoever is on loses what was not flushed.
        let mode = self.rng.below(3);
        if self.power.off.get() {
            count.cuts += 1;
            self.log.push("  the power went".into());
        }
        self.power.off.set(false);
        self.power.left.set(None);
        for d in &self.disks {
            d.cut(&mut self.rng, mode);
            d.heal();
        }
        self.read_labels();
        r
    }

    /// Go on with a rebuild. `false`: the volume takes no more changes.
    fn rebuild(&mut self, v: &mut Vol, cur: usize, count: &mut Count) -> Outcome<bool> {
        for _ in 0..1 + self.rng.below(4) {
            let budget = 1 + self.rng.below(200) * self.rng.below(10);
            let r = v.rebuild(budget);
            let states: Vec<_> = v.members().iter().map(|m| m.state).collect();
            self.log
                .push(format!("  rebuild {budget}: {r:?} {states:?}"));
            match r {
                Ok(p) if p.lost > 0 && !self.faulty() => {
                    return Err(format!("{:?} lost", v.lost_blocks()));
                }
                Ok(p) if p.done => {
                    count.rebuilt += u64::from(p.copied > 0);
                    break;
                }
                Ok(_) => {}
                Err(_) if self.faulty() => break,
                Err(e) => return Err(format!("rebuild without a fault: {e:?}")),
            }
        }
        self.told(v, cur);
        Ok(!v.needs_remount())
    }

    /// Whoever is current knows of state `cur`.
    fn told(&mut self, v: &Vol, cur: usize) {
        for (d, id) in self.ids.iter().enumerate() {
            let m = v.members().iter().find(|m| m.uuid == *id);
            if m.is_some_and(|m| m.is_online()) {
                self.holds[d] = cur;
            }
        }
    }

    /// A disk that no member uses now: a new one, or one that was used before, whatever
    /// it holds.
    fn free_disk(&mut self, v: &Vol) -> usize {
        let used = |id: &[u8; 16]| v.members().iter().any(|m| m.uuid == *id && m.dev.is_some());
        let free: Vec<usize> = (0..self.ids.len())
            .filter(|&d| !used(&self.ids[d]))
            .collect();
        let d = if !free.is_empty() && (self.disks.len() >= 9 || self.rng.below(2) == 0) {
            free[self.rng.below(free.len() as u64) as usize]
        } else {
            let size = 8192 + 512 * self.rng.below(8);
            self.disks.push(Disk::new(size, &self.power));
            self.ids.push([0; 16]);
            self.holds.push(0);
            self.disks.len() - 1
        };
        let mut id = [0xAB; 16];
        id[..8].copy_from_slice(&self.rng.next().to_le_bytes());
        // (What it held is gone from now on, by the user's will.)
        self.was.entry(d).or_insert((self.ids[d], self.holds[d]));
        self.ids[d] = id;
        self.holds[d] = 0;
        d
    }

    /// Disk `d` did not become a member. It can be what it was before.
    fn not_used(&mut self, v: &Vol, d: usize) {
        if v.members().iter().all(|m| m.uuid != self.ids[d]) {
            (self.ids[d], self.holds[d]) = self.was[&d];
        }
    }

    /// What the disks are after the session, by their labels.
    fn read_labels(&mut self) {
        for (d, (id, holds)) in core::mem::take(&mut self.was) {
            let i = self.disks[d].img.borrow();
            let last = i.size - 17;
            let label = [16, 48, last].into_iter().find_map(|b| {
                let data = i.dur.get(&b)?;
                Label::decode(data, b).ok()
            });
            match label {
                None => self.holds[d] = 0,
                Some(l) if l.device_uuid == id => (self.ids[d], self.holds[d]) = (id, holds),
                Some(l) if l.device_uuid == self.ids[d] => {}
                // It has its label, and never became a member.
                Some(l) => (self.ids[d], self.holds[d]) = (l.device_uuid, 0),
            }
        }
    }

    /// Add, replace or remove a member. `false`: the volume takes no more changes.
    fn change(&mut self, v: &mut Vol, cur: usize, count: &mut Count) -> Outcome<bool> {
        let n = v.members().len();
        let removing = v.being_removed();
        let what = match self.rng.below(8) {
            0 | 1 if n < 7 => 0,
            2 | 3 => 1,
            _ => 2,
        };
        let any = v.members()[self.rng.below(n as u64) as usize].seat;
        let r = match what {
            0 => {
                let d = self.free_disk(v);
                let r = v.add_member(self.disks[d].clone(), self.ids[d]);
                self.log.push(format!("  add disk {d}: {r:?}"));
                count.added += u64::from(r.is_ok());
                if r.is_err() {
                    self.not_used(v, d);
                }
                r.map(|_| ())
            }
            1 => {
                let d = self.free_disk(v);
                let online = v.members().iter().filter(|m| m.is_online()).count();
                let r = v.replace_member(any, self.disks[d].clone(), self.ids[d]);
                let r = r.map(|_| ());
                self.log
                    .push(format!("  replace {any} with disk {d}: {r:?}"));
                count.replaced += u64::from(r.is_ok());
                if r.is_err() {
                    self.not_used(v, d);
                }
                match r {
                    // (It is needed, or the new one is too small.)
                    Err(NxfsError::Io) if online < n && !v.needs_remount() => Ok(()),
                    Err(NxfsError::NoSpace) => Ok(()),
                    r => r,
                }
            }
            _ => {
                let seat = *removing.first().unwrap_or(&any);
                let uuid = v.members().iter().find(|m| m.seat == seat).unwrap().uuid;
                let mut r = Ok(());
                for _ in 0..1 + self.rng.below(12) {
                    let budget = 1 + self.rng.below(200) * self.rng.below(10);
                    let step = v.remove_member(seat, budget);
                    let text = step.as_ref().map(|p| (p.copied, p.left, p.done));
                    self.log.push(format!("  remove {seat} {budget}: {text:?}"));
                    match step {
                        Ok(p) => {
                            count.moving += u64::from(p.copied > 0);
                            if p.done {
                                count.removed += 1;
                                // (Its labels are cleared: then it says nothing any more. It can
                                // have been away, and another member by now.)
                                if let Some(d) = self.ids.iter().position(|id| *id == uuid) {
                                    self.was.entry(d).or_insert((uuid, self.holds[d]));
                                }
                                break;
                            }
                        }
                        Err(NxfsError::NoSpace) => {
                            count.no_room += 1;
                            break;
                        }
                        Err(e) => {
                            r = Err(e);
                            break;
                        }
                    }
                    // (Without power nothing can be read.)
                    if !v.lost_blocks().is_empty() {
                        let what = format!("{:?} lost", v.lost_blocks());
                        self.log
                            .push(format!("  {what}, faults: {}", self.faulty()));
                        if !self.faulty() {
                            return Err(what);
                        }
                    }
                }
                if r.is_ok() && self.rng.below(6) == 0 && v.being_removed().contains(&seat) {
                    r = v.keep_member(seat);
                    self.log.push(format!("  keep {seat}: {r:?}"));
                }
                r
            }
        };
        if let Err(e) = r
            && !self.faulty()
        {
            return Err(format!("a change of members without a fault: {e:?}"));
        }
        self.told(v, cur);
        Ok(!v.needs_remount())
    }

    fn faulty(&self) -> bool {
        self.power.off.get() || self.disks.iter().any(Disk::struck)
    }

    /// A mount with `-o part` broke off, and nobody knows whether it has written: what
    /// the chosen device does not have can be gone from the others.
    fn may_be_given_up(&mut self, here: &[usize], opts: &PoolOptions) {
        let chosen = (0..self.ids.len()).find(|&d| Some(self.ids[d]) == opts.part);
        let Some(chosen) = chosen.filter(|_| !opts.read_only) else {
            return;
        };
        for &d in here {
            if !self.before(self.holds[d], self.holds[chosen]) {
                self.given_up.insert(self.holds[d]);
            }
        }
    }

    fn mounted(
        &mut self,
        here: &[usize],
        opts: &mut PoolOptions,
        count: &mut Count,
    ) -> Outcome<()> {
        // Which devices can be named, by the first refusal.
        let mut can: Vec<[u8; 16]> = Vec::new();
        let mut v = loop {
            let devs: Vec<Disk> = here.iter().map(|&d| self.disks[d].clone()).collect();
            let r = Vol::mount_pool_with(devs, NOW, &MountOptions::default(), opts);
            match r {
                Ok(v) => break v,
                Err(e) => {
                    self.log.push(format!("  refused: {e:?}"));
                    count.refused += 1;
                    if self.faulty() {
                        self.may_be_given_up(here, opts);
                        return Ok(());
                    }
                    let ask = matches!(
                        e.reason(),
                        PoolError::NewerElsewhere(_) | PoolError::UsedInParts(_)
                    );
                    match e.reason() {
                        PoolError::NewerElsewhere(p) => can.clone_from(&p.devices),
                        PoolError::UsedInParts(p) => {
                            can = p.iter().flat_map(|p| p.devices.clone()).collect();
                        }
                        // (One that has not all of its part, the message said so.)
                        PoolError::NoSuchPart if opts.part.is_some_and(|d| !can.contains(&d)) => {
                            let d = can[self.rng.below(can.len() as u64) as usize];
                            opts.part = Some(d);
                            self.log.push(format!("  -o part of {d:?}"));
                            continue;
                        }
                        PoolError::NoSuchPart => {
                            return Err(format!("{:?} could be named: {e:?}", opts.part));
                        }
                        _ => {}
                    }
                    if ask && can.is_empty() {
                        // No part can be read: then each says which device it needs.
                        let PoolError::UsedInParts(p) = e.reason() else {
                            return Err(format!("no device can be named: {e:?}"));
                        };
                        if p.iter()
                            .any(|p| p.missing.is_empty() && p.others.is_empty())
                        {
                            return Err(format!("nothing is missing: {e:?}"));
                        }
                        count.unreadable += 1;
                        return Ok(());
                    }
                    // Everybody is here, and nobody has anything of its own.
                    let line = |w: &Self| {
                        let top = here.iter().map(|&d| w.holds[d]).max().unwrap_or(0);
                        here.iter()
                            .all(|&d| w.before(w.holds[d], top) || w.given_up.contains(&w.holds[d]))
                    };
                    if here.len() == self.disks.len() && line(self) {
                        if !ask {
                            return Err(format!("a good pool is refused: {e:?}"));
                        }
                        count.needless += u64::from(!self.asked);
                        self.asked = true;
                    }
                    if !ask || opts.part.is_some() || self.rng.below(2) == 0 {
                        return Ok(());
                    }
                    let d = here[self.rng.below(here.len() as u64) as usize];
                    opts.part = Some(self.ids[d]);
                    self.log.push(format!("  -o part of {d}"));
                }
            }
        };
        count.opened += 1;
        self.asked = false;
        let roles = |v: &Vol| -> Vec<_> { v.members().iter().map(|m| m.state).collect() };
        self.log.push(format!("  members {:?}", roles(&v)));
        let found = match self.shown(&mut v) {
            Ok(s) => s,
            Err(_) if self.faulty() => {
                self.may_be_given_up(here, opts);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        self.log.push(format!("  shows state {found}"));
        // Nothing that was reported is missing without a word.
        let mut lost = Vec::new();
        for &d in here {
            let s = self.holds[d];
            // (One that died while it was asked is not here.)
            if self.disks[d].img.borrow().dead {
                continue;
            }
            if !self.before(s, found) && !self.given_up.contains(&s) {
                lost.push(s);
            }
        }
        if !lost.is_empty() {
            let quiet = match v.why_read_only() {
                None => true,
                // (Without that it would say why an older commit is shown.)
                why => opts.read_only && why == Some(&WhyReadOnly::MembersMissing),
            };
            if opts.part.is_none() && quiet {
                return Err(format!("state {found} is shown, reported were {lost:?}"));
            }
            if v.why_read_only().is_some() {
                // An older commit, and it says so; or nothing can be written after
                // all, for a member that was to be rebuilt has failed.
                self.may_be_given_up(here, opts);
                return Ok(());
            }
            count.parts += 1;
        }
        if opts.read_only && self.rng.below(3) > 0 {
            let r = v.remount(false, NOW);
            self.log.push(format!("  remount: {r:?}"));
            match r {
                Ok(()) => count.remounted += 1,
                Err(NxfsError::ReadOnly) if v.why_read_only().is_some() => {}
                Err(_) if self.faulty() => {}
                Err(e) => return Err(format!("remount without a fault: {e:?}")),
            }
        }
        if v.is_read_only() {
            self.log
                .push(format!("  read-only: {:?}", v.why_read_only()));
            self.may_be_given_up(here, opts);
            return Ok(());
        }
        // (A mount that writes has given up the others.)
        if opts.part.is_some() && !v.needs_remount() {
            self.given_up.extend(lost);
        }
        let in_use = |v: &Vol, w: &Self| -> Vec<usize> {
            let on = |u: &[u8; 16]| v.members().iter().any(|m| m.uuid == *u && m.is_online());
            (0..w.ids.len()).filter(|&d| on(&w.ids[d])).collect()
        };
        let mut cur = found;
        for _ in 0..self.rng.below(5) {
            if self.rng.below(2) == 0 && !self.rebuild(&mut v, cur, count)? {
                return Ok(());
            }
            if self.changes && self.rng.below(3) == 0 && !self.change(&mut v, cur, count)? {
                return Ok(());
            }
            let id = self.states.len();
            let mut files = self.states[cur].files.clone();
            let mut new = Vec::new();
            for _ in 0..1 + self.rng.below(3) {
                let f = self.rng.below(6) as u8;
                let len = 1 + self.rng.below(40_000) as usize;
                // (A file is not cut, so it keeps what was behind the end.)
                let len = files.get(&f).map_or(len, |o| o.1.max(len));
                let what = self.rng.next();
                new.push((f, bytes(what, len)));
                files.insert(f, (what, len));
            }
            self.states.push(State { parent: cur, files });
            // One transaction.
            let r = v.grouped(Class::Adding, Cost::CREATE.times(8), |v| {
                save(v, "state", &(id as u64).to_le_bytes())?;
                new.iter()
                    .try_for_each(|(f, b)| save(v, &format!("f{f}"), b))
            });
            self.log
                .push(format!("  state {id}: {r:?} {:?}", roles(&v)));
            match r {
                Ok(()) => {
                    count.commits += 1;
                    cur = id;
                    for d in in_use(&v, self) {
                        self.holds[d] = id;
                    }
                }
                Err(e) => {
                    if !self.faulty() && e != NxfsError::NoSpace {
                        return Err(format!("state {id} without a fault: {e:?}"));
                    }
                    return Ok(());
                }
            }
        }
        if self.rng.below(2) == 0 && !self.rebuild(&mut v, cur, count)? {
            return Ok(());
        }
        if self.rng.below(3) == 0 && !self.faulty() {
            match v.scrub() {
                Ok(r) if r.bad == 0 && r.unrecoverable == 0 => count.scrubbed += 1,
                r if !self.faulty() => return Err(format!("scrub: {r:?}")),
                _ => {}
            }
        }
        if !self.faulty() {
            let r = v.check();
            if !r.ok() && !self.faulty() {
                return Err(format!("check: {:#?}", r.problems));
            }
        }
        if self.rng.below(3) == 0 {
            self.log.push("  not unmounted".into());
            return Ok(());
        }
        let r = v.unmount();
        self.log.push(format!("  unmount {:?}", r.map(|_| ())));
        Ok(())
    }
}

fn histories(first: u64, n: u64, sessions: u64, changes: bool) {
    let mut count = Count::default();
    for seed in first..first + n {
        let (profile, sizes, _) = SHAPES[1 + (seed % 6) as usize];
        let mut w = World::new(seed, profile, sizes);
        w.changes = changes;
        for _ in 0..sessions {
            if let Err(e) = w.session(&mut count) {
                let log = w.log.join("\n");
                panic!("history {seed}, profile {profile}: {e}\n{log}");
            }
        }
    }
    std::println!("{count:?}");
    assert!(count.needless <= count.opened / 200 + 1, "{count:?}");
}

fn from_environment(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |s| s.parse().unwrap())
}

#[test]
fn nothing_reported_is_lost_in_any_history() {
    let n = from_environment("NXFS_HISTORIES", 150);
    histories(from_environment("NXFS_FIRST", 1), n, 7, false);
}

#[test]
fn nothing_is_lost_when_members_come_and_go() {
    let n = from_environment("NXFS_HISTORIES", 150);
    histories(from_environment("NXFS_FIRST", 1), n, 9, true);
}
