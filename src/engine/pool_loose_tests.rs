// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Random orders of commits, power cuts, members that are away for a while and are
//! rebuilt, and places in the rings that come loose (cannot be read, take nothing) and are
//! there again later with what they had before.
//!
//! `NXFS_SEEDS=from..to` runs others.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use super::format::*;
use super::fs::*;
use super::pool::Pool;
use super::pool_test_help::{DEGRADED, MOUNTED, SIZE, bad_copies, pool_on};
use super::tests::{Rng, UUID};
use crate::format::slot::SlotRef;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

type R<T> = core::result::Result<T, i32>;

struct Inner {
    cache: MemoryDisk,
    durable: MemoryDisk,
    dirty: BTreeSet<u64>,
    last: Option<u64>,
    unread: BTreeSet<u64>,
    /// Cannot be read, and a write is lost with an error at the next flush (or at once).
    loose: BTreeSet<u64>,
    at_once: bool,
}

#[derive(Clone)]
struct Disk {
    i: Rc<RefCell<Inner>>,
    left: Rc<Cell<Option<u64>>>,
}

fn get(d: &MemoryDisk, b: u64) -> [u8; BLOCK_SIZE] {
    let mut buf = [0; BLOCK_SIZE];
    d.read_block(b, &mut buf).unwrap();
    buf
}

impl Disk {
    fn step(&self) -> R<()> {
        match self.left.get() {
            Some(0) => Err(5),
            Some(n) => {
                self.left.set(Some(n - 1));
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn cut(&self, rng: &mut Rng) {
        let i = &mut *self.i.borrow_mut();
        let dirty = core::mem::take(&mut i.dirty);
        let share = rng.below(5);
        let victim = i.last.take().filter(|b| dirty.contains(b));
        for &b in &dirty {
            if i.loose.contains(&b) || rng.below(4) >= share {
                continue;
            }
            let new = get(&i.cache, b);
            i.durable.write_block(b, &new).unwrap();
        }
        if let Some(b) = victim.filter(|b| !i.loose.contains(b)) {
            match rng.below(3) {
                0 => {
                    i.unread.insert(b);
                }
                1 => {
                    let new = get(&i.cache, b);
                    let mut torn = get(&i.durable, b);
                    for s in 0..8 {
                        if rng.below(2) == 0 {
                            torn[s * 512..][..512].copy_from_slice(&new[s * 512..][..512]);
                        }
                    }
                    i.durable.write_block(b, &torn).unwrap();
                }
                _ => {}
            }
        }
        i.cache = i.durable.clone();
    }

    /// The slot in a copy, if it is one.
    fn slot(&self, b: u64, place: u64) -> Option<u64> {
        let i = self.i.borrow();
        if i.unread.contains(&b) {
            return None;
        }
        let buf = get(&i.durable, b);
        Some(SlotRef::parse(&buf, &UUID, place).ok()?.generation())
    }
}

impl BlockDevice for Disk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> R<()> {
        let i = self.i.borrow();
        if self.left.get() == Some(0) || i.unread.contains(&b) || i.loose.contains(&b) {
            return Err(5);
        }
        i.cache.read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> R<()> {
        self.step()?;
        let mut i = self.i.borrow_mut();
        if i.loose.contains(&b) {
            if i.at_once {
                return Err(5);
            }
        } else {
            i.unread.remove(&b);
            i.last = Some(b);
        }
        i.dirty.insert(b);
        i.cache.write_block(b, buf)
    }

    fn total_blocks(&self) -> u64 {
        SIZE as u64
    }

    fn flush(&mut self) -> R<()> {
        self.step()?;
        let i = &mut *self.i.borrow_mut();
        let mut r = Ok(());
        for b in core::mem::take(&mut i.dirty) {
            if i.loose.contains(&b) {
                r = Err(5);
                let old = get(&i.durable, b);
                i.cache.write_block(b, &old).unwrap();
                continue;
            }
            let new = get(&i.cache, b);
            i.durable.write_block(b, &new).unwrap();
        }
        r
    }
}

type V = Volume<Pool<Disk>>;
type Files = BTreeMap<String, Vec<u8>>;

fn state(v: &mut V) -> Files {
    let root = v.root().unwrap();
    let mut files = Files::new();
    for e in v.readdir(root, 0, 1000).unwrap() {
        if e.name[0] == b'.' {
            continue;
        }
        let f = v.lookup(root, &e.name).unwrap();
        let mut b = vec![0; v.getattr(f).unwrap().size as usize];
        assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
        files.insert(String::from_utf8(e.name).unwrap(), b);
    }
    files
}

fn change(v: &mut V, now: &mut Files, rng: &mut Rng, tried: &mut Vec<Files>) -> Result<()> {
    let root = v.root()?;
    let name = format!("f{}", rng.below(6));
    let data = vec![rng.next() as u8 | 1; 1 + rng.below(30_000) as usize];
    let mut s = now.clone();
    match (s.contains_key(&name), rng.below(3)) {
        (true, 0) => {
            s.remove(&name);
            tried.push(s.clone());
            v.unlink(root, name.as_bytes())?;
        }
        (true, _) => {
            let f = v.lookup(root, name.as_bytes())?;
            let old = s.get_mut(&name).unwrap();
            let at = rng.below(old.len() as u64 + 1);
            let end = at as usize + data.len();
            if old.len() < end {
                old.resize(end, 0);
            }
            old[at as usize..end].copy_from_slice(&data);
            tried.push(s.clone());
            assert_eq!(v.write_at(f, at, &data)?, data.len());
        }
        _ => {
            s.insert(name.clone(), Vec::new());
            tried.push(s.clone());
            let f = v.create(root, name.as_bytes(), 0o644)?;
            *now = s.clone();
            s.insert(name, data.clone());
            tried.push(s.clone());
            assert_eq!(v.write_at(f, 0, &data)?, data.len());
        }
    }
    *now = s;
    Ok(())
}

#[derive(Default, Debug)]
struct Seen {
    cuts: u64,
    away: u64,
    loose: u64,
    ahead: BTreeMap<u64, u64>,
    refused: u64,
    read_only: u64,
    rebuilt: u64,
    sessions: u64,
    checks: u64,
}

fn mount_with(devs: &[Disk], degraded: bool) -> core::result::Result<V, String> {
    let r = if degraded {
        Volume::mount_pool_with(devs.to_vec(), MOUNTED, &MountOptions::default(), &DEGRADED)
    } else {
        Volume::mount_pool(devs.to_vec(), false, MOUNTED)
    };
    r.map_err(|e| format!("{e:?}"))
}

fn history(seed: u64, seen: &mut Seen) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (n, profile) = [
        (2, PROFILE_MIRROR2),
        (2, PROFILE_MIRROR2),
        (3, PROFILE_MIRROR2),
        (3, PROFILE_RAIDZ1),
    ][rng.below(4) as usize];
    let left = Rc::new(Cell::new(None));
    let mut devs: Vec<Disk> = (0..n)
        .map(|_| Disk {
            i: Rc::new(RefCell::new(Inner {
                cache: MemoryDisk::new(SIZE),
                durable: MemoryDisk::new(SIZE),
                dirty: BTreeSet::new(),
                last: None,
                unread: BTreeSet::new(),
                loose: BTreeSet::new(),
                at_once: rng.below(3) == 0,
            })),
            left: left.clone(),
        })
        .collect();
    devs = pool_on(devs, profile).unmount().unwrap().into_devices();
    let ring: Vec<[u64; 2]> = (0..RING_SLOTS)
        .map(|i| slot_blocks(SIZE as u64, i))
        .collect();
    let mut done = Files::new();
    let mut maybe: Vec<Files> = Vec::new();
    // Members that may be behind.
    let mut suspects: BTreeSet<usize> = BTreeSet::new();
    let mut cut = false;
    let cuts_only = std::env::var("NXFS_CUTS_ONLY").is_ok();
    let ctx =
        |s: usize, what: &str| format!("seed {seed} ({n} members, {profile}), session {s}: {what}");
    for session in 0..14 {
        // Loose places come back.
        let loose_now = devs.iter().any(|d| !d.i.borrow().loose.is_empty());
        if loose_now && rng.below(2) == 0 {
            for d in &devs {
                d.i.borrow_mut().loose.clear();
            }
        }
        // Others come loose: after a cut mostly those with a slot that only one copy has.
        if !cuts_only && rng.below(if cut { 2 } else { 5 }) == 0 {
            let both = suspects.is_empty() && rng.below(4) == 0;
            let one = match suspects.iter().next() {
                Some(m) if suspects.len() == 1 => Some(*m),
                Some(_) => None,
                None => Some(rng.below(n) as usize),
            };
            for (m, d) in devs.iter().enumerate() {
                if !(both || one == Some(m)) {
                    continue;
                }
                let slots: Vec<[Option<u64>; 2]> = (0..RING_SLOTS)
                    .map(|i| ring[i as usize].map(|b| d.slot(b, i)))
                    .collect();
                let top = slots.iter().flatten().flatten().max().copied().unwrap_or(0);
                let mut hit = Vec::new();
                for (i, s) in slots.iter().enumerate() {
                    for r in 0..2 {
                        let alone = s[r].is_some_and(|g| g + 3 > top && s[1 - r] != Some(g));
                        if alone && rng.below(3) != 0 || rng.below(24) == 0 {
                            hit.push((i, r));
                        }
                    }
                }
                for (i, r) in hit {
                    d.i.borrow_mut().loose.insert(ring[i][r]);
                    suspects.insert(m);
                    seen.loose += 1;
                    if let Some(g) = slots[i][r] {
                        *seen.ahead.entry(top - g).or_default() += 1;
                    }
                }
            }
        }
        // Somebody is away.
        let away = match suspects.iter().next() {
            Some(m) if suspects.len() == 1 && rng.below(3) == 0 => Some(*m),
            None if rng.below(5) == 0 => Some(rng.below(n) as usize),
            _ => None,
        };
        let here: Vec<Disk> = (0..n as usize)
            .filter(|m| Some(*m) != away)
            .map(|m| devs[m].clone())
            .collect();
        if let Some(m) = away {
            suspects.insert(m);
            seen.away += 1;
        }
        if rng.below(2) == 0 {
            // The mount is cut off too.
            left.set(Some(rng.below(70)));
            drop(mount_with(&here, away.is_some()));
            for d in &devs {
                d.cut(&mut rng);
            }
            left.set(None);
            seen.cuts += 1;
        }
        let loose_now = devs.iter().any(|d| !d.i.borrow().loose.is_empty());
        let mut r = mount_with(&here, away.is_some());
        if r.as_ref().is_ok_and(|v| v.is_read_only()) && away.is_none() {
            r = mount_with(&here, true);
        }
        if r.is_err() && loose_now {
            // It may refuse as long as they are loose.
            seen.refused += 1;
            for d in &devs {
                d.i.borrow_mut().loose.clear();
            }
            r = mount_with(&here, away.is_some());
        }
        let mut v = r.unwrap_or_else(|e| panic!("{}", ctx(session, &format!("no mount: {e}"))));
        seen.sessions += 1;
        let mut now = state(&mut v);
        if now != done && !maybe.contains(&now) {
            let sizes = |s: &Files| -> Vec<(String, usize)> {
                s.iter().map(|(n, d)| (n.clone(), d.len())).collect()
            };
            panic!(
                "{}: found {:?}, done {:?}, maybe {:?}",
                ctx(session, "another state"),
                sizes(&now),
                sizes(&done),
                maybe.iter().map(sizes).collect::<Vec<_>>()
            );
        }
        if v.is_read_only() {
            assert!(loose_now, "{}", ctx(session, "read-only"));
            seen.read_only += 1;
            drop(v);
            for d in &devs {
                d.i.borrow_mut().loose.clear();
            }
            continue;
        }
        done = now.clone();
        if v.members().iter().all(|m| m.is_online()) {
            maybe.clear();
        }
        // (Else a commit that nobody was told of can still be on the member that is not
        // here. If this session writes only slots, it can count later: POOLS 5.1.)
        let mut wrote = false;
        // (What is current now has everything. If two members had only slots of their own,
        // either can have been taken.)
        {
            suspects.clear();
            for (m, d) in devs.iter().enumerate() {
                if !v.members()[m].is_online() || !d.i.borrow().loose.is_empty() {
                    suspects.insert(m);
                }
            }
        }
        if rng.below(3) == 0 {
            seen.checks += 1;
            let r = v.check();
            let bad: Vec<_> = r
                .problems
                .iter()
                .filter(|p| !(loose_now && p.contains("slot")))
                .collect();
            assert!(bad.is_empty(), "{}: {bad:#?}", ctx(session, "check"));
            let bad = bad_copies(&mut v);
            assert!(bad.is_empty(), "{}: {bad:#?}", ctx(session, "copies"));
        }
        let batched = rng.below(2) == 0;
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1000,
            })
            .unwrap();
        }
        left.set((rng.below(4) != 0).then(|| rng.below(500)));
        let mut rebuilding = away.is_none() && !suspects.is_empty() && rng.below(3) != 0;
        for _ in 0..10 {
            if rebuilding {
                match v.rebuild(1 + rng.below(300)) {
                    Ok(p) if p.done => {
                        rebuilding = false;
                        seen.rebuilt += 1;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            match change(&mut v, &mut now, &mut rng, &mut maybe) {
                Ok(()) if !batched => {
                    done = now.clone();
                    maybe.clear();
                }
                Ok(()) => wrote = true,
                Err(_) if v.needs_remount() || left.get() == Some(0) => break,
                Err(_) => {
                    now = state(&mut v);
                    maybe.push(now.clone());
                }
            }
            if rng.below(3) == 0 && v.sync().is_ok() && wrote {
                done = now.clone();
                maybe.clear();
            }
            if v.needs_remount() {
                break;
            }
        }
        if rng.below(3) == 0 {
            if v.sync().is_ok() && wrote {
                done = now.clone();
                maybe.clear();
            }
            let _ = v.unmount();
        } else {
            drop(v);
        }
        cut = left.get() == Some(0) || rng.below(2) == 0;
        if cut {
            seen.cuts += 1;
            for d in &devs {
                d.cut(&mut rng);
            }
        }
        left.set(None);
    }
}

#[test]
fn a_pool_whose_places_come_loose_and_come_back() {
    let seeds = std::env::var("NXFS_SEEDS").map_or(1..60, |s| {
        let (a, b) = s.split_once("..").unwrap();
        a.parse().unwrap()..b.parse().unwrap()
    });
    let mut seen = Seen::default();
    for seed in seeds {
        history(seed, &mut seen);
    }
    std::println!("{seen:?}");
}

fn copy_of(d: &Disk, left: &Rc<Cell<Option<u64>>>) -> Disk {
    let i = d.i.borrow();
    assert!(i.dirty.is_empty());
    Disk {
        i: Rc::new(RefCell::new(Inner {
            cache: i.durable.clone(),
            durable: i.durable.clone(),
            dirty: BTreeSet::new(),
            last: None,
            unread: i.unread.clone(),
            loose: i.loose.clone(),
            at_once: false,
        })),
        left: left.clone(),
    }
}

/// A mirror after a power cut in a commit: its slot is in ring B of member 0 alone. Gives
/// the devices and that place (ring A, ring B).
fn cut_in_a_commit(left: &Rc<Cell<Option<u64>>>) -> (Vec<Disk>, [u64; 2]) {
    let new = || Disk {
        i: Rc::new(RefCell::new(Inner {
            cache: MemoryDisk::new(SIZE),
            durable: MemoryDisk::new(SIZE),
            dirty: BTreeSet::new(),
            last: None,
            unread: BTreeSet::new(),
            loose: BTreeSet::new(),
            at_once: false,
        })),
        left: left.clone(),
    };
    let mut v = pool_on(vec![new(), new()], PROFILE_MIRROR2);
    let root = v.root().unwrap();
    for i in 0..20 {
        v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
    }
    v.sync().unwrap();
    let devs = v.unmount().unwrap().into_devices();
    let next = super::pool_test_help::newest(&devs[0]) + 1;
    let place = slot_blocks(SIZE as u64, next);
    let before = [copy_of(&devs[0], left), copy_of(&devs[1], left)];
    let mut v = Volume::mount_pool(devs.clone(), false, MOUNTED).unwrap();
    v.create(root, b"cut off", 0o644).unwrap();
    assert_eq!(v.store.generation(), next);
    drop(v);
    let m0 = copy_of(&devs[0], left);
    {
        let i = &mut *m0.i.borrow_mut();
        let old = get(&before[0].i.borrow().durable, place[0]);
        i.durable.write_block(place[0], &old).unwrap();
        i.cache = i.durable.clone();
    }
    (vec![m0, before[1].clone()], place)
}

/// Power cuts only. The slot of a commit that was cut off is in one ring of member 0. It is
/// away for one session, comes back, and the power fails again while its rings are cleared.
#[test]
fn a_cut_while_the_rings_are_cleared_does_not_make_an_old_slot_the_newest() {
    let left = Rc::new(Cell::new(None));
    let (devs, _) = cut_in_a_commit(&left);
    let mut v = mount_with(&devs[1..], true).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"late", 0o644).unwrap();
    v.sync().unwrap();
    let _ = v.unmount().unwrap();
    let mut bad = Vec::new();
    let mut all = 0;
    for calls in 0..160 {
        for seed in 1..9 {
            let now = vec![copy_of(&devs[0], &left), copy_of(&devs[1], &left)];
            left.set(Some(calls));
            drop(mount_with(&now, false));
            for (m, d) in (0..).zip(&now) {
                d.cut(&mut Rng((calls * 100 + seed * 10 + m) * 7919 + 1));
            }
            left.set(None);
            all += 1;
            if mount_with(&now, false).is_err() {
                bad.push((calls, seed));
            }
        }
    }
    assert!(bad.is_empty(), "{} of {all} cuts: {bad:?}", bad.len());
}

/// The same place of member 0 is loose, and the power fails while the mount writes a slot
/// with the same trees to the other ring.
#[test]
fn a_member_whose_hidden_slot_comes_back_is_not_taken_for_another_part() {
    let left = Rc::new(Cell::new(None));
    let (devs, place) = cut_in_a_commit(&left);
    devs[0].i.borrow_mut().loose.insert(place[1]);
    let mut bad = Vec::new();
    let (mut all, mut absent) = (0, 0);
    for calls in 0..160 {
        for seed in 1..9 {
            let now = vec![copy_of(&devs[0], &left), copy_of(&devs[1], &left)];
            left.set(Some(calls));
            drop(mount_with(&now, false));
            for (m, d) in (0..).zip(&now) {
                d.cut(&mut Rng((calls * 100 + seed * 10 + m) * 7919 + 1));
            }
            left.set(None);
            all += 1;
            let mut v = mount_with(&now, true).unwrap();
            absent += u64::from(!v.members()[0].is_online());
            let root = v.root().unwrap();
            v.create(root, b"late", 0o644).unwrap();
            v.sync().unwrap();
            drop(v);
            for d in &now {
                let i = &mut *d.i.borrow_mut();
                assert!(i.dirty.is_empty());
                i.loose.clear();
            }
            match mount_with(&now, false) {
                Ok(mut v) => assert!(state(&mut v).contains_key("late")),
                Err(_) => bad.push((calls, seed)),
            }
        }
    }
    std::println!("absent {absent}");
    assert!(bad.is_empty(), "{} of {all} cuts: {bad:?}", bad.len());
}
