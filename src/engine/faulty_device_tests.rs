// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Random orders of commits, growths, failed flushes, bad places, killed sessions and power
//! cuts, on one device. What was reported as done must be there, and nothing else than one
//! of the states that were tried.
//!
//! `NXFS_SEEDS=from..to` runs others.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::format::*;
use super::fs::*;
use super::tests::{HKEY, Rng, UUID};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

type R<T> = core::result::Result<T, i32>;
const ROOM: u64 = 9000;
const T: (u64, u32) = (9, 0);

struct Inner {
    cache: MemoryDisk,
    durable: MemoryDisk,
    /// In the cache only, and still to be written.
    dirty: BTreeSet<u64>,
    /// Lost by a flush that failed: the cache can forget them at any time.
    lost: BTreeSet<u64>,
    last: Option<u64>,
    /// Takes nothing; `at_once`: the write itself fails, else the next flush.
    broken: Option<u64>,
    at_once: bool,
    /// Cannot be read until written.
    unread: BTreeSet<u64>,
    /// Calls until the power goes.
    left: Option<u64>,
    /// A flush fails with 1 in this many (0: never).
    flaky: u64,
    rng: Rng,
    cuts: u64,
    failed: u64,
    /// The cache keeps what was lost.
    keeps: bool,
    /// It forgets this block after so many reads.
    forgets: Option<(u64, u32)>,
}

#[derive(Clone)]
struct Chaos(Rc<RefCell<Inner>>);

impl Inner {
    fn step(&mut self) -> R<()> {
        match &mut self.left {
            Some(0) => Err(5),
            Some(n) => {
                *n -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn get(d: &MemoryDisk, b: u64) -> [u8; BLOCK_SIZE] {
        let mut buf = [0; BLOCK_SIZE];
        d.read_block(b, &mut buf).unwrap();
        buf
    }

    fn forget(&mut self, b: u64) {
        let old = Self::get(&self.durable, b);
        self.cache.write_block(b, &old).unwrap();
        self.lost.remove(&b);
    }

    /// Some of what was not flushed has arrived, in any order; one block can be torn, or
    /// cannot be read.
    fn cut(&mut self) {
        self.cuts += 1;
        let dirty = core::mem::take(&mut self.dirty);
        let share = self.rng.below(5);
        let victim = self.last.filter(|b| dirty.contains(b));
        for b in dirty {
            if self.broken == Some(b) || self.rng.below(4) >= share {
                continue;
            }
            let new = Self::get(&self.cache, b);
            self.durable.write_block(b, &new).unwrap();
        }
        if let Some(b) = victim.filter(|b| self.broken != Some(*b)) {
            match self.rng.below(3) {
                0 => {
                    self.unread.insert(b);
                }
                1 => {
                    let (new, old) = (Self::get(&self.cache, b), Self::get(&self.durable, b));
                    let mut torn = old;
                    for s in 0..8 {
                        if self.rng.below(2) == 0 {
                            torn[s * 512..][..512].copy_from_slice(&new[s * 512..][..512]);
                        }
                    }
                    self.durable.write_block(b, &torn).unwrap();
                }
                _ => {}
            }
        }
        self.cache = self.durable.clone();
        self.lost.clear();
        self.last = None;
        self.left = None;
    }
}

impl BlockDevice for Chaos {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> R<()> {
        let mut i = self.0.borrow_mut();
        if i.left == Some(0) {
            return Err(5);
        }
        if !i.keeps && i.lost.contains(&b) && i.rng.below(4) == 0 {
            i.forget(b);
        }
        if i.unread.contains(&b) {
            return Err(5);
        }
        let r = i.cache.read_block(b, buf);
        if let Some((_, n)) = i.forgets.as_mut().filter(|f| f.0 == b) {
            *n -= 1;
            if *n == 0 {
                i.forgets = None;
                i.forget(b);
            }
        }
        r
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> R<()> {
        let mut i = self.0.borrow_mut();
        i.step()?;
        if i.broken == Some(b) && i.at_once {
            return Err(5);
        }
        i.unread.remove(&b);
        i.lost.remove(&b);
        i.dirty.insert(b);
        i.last = Some(b);
        i.cache.write_block(b, buf)
    }

    fn total_blocks(&self) -> u64 {
        ROOM
    }

    fn flush(&mut self) -> R<()> {
        let mut guard = self.0.borrow_mut();
        let i = &mut *guard;
        i.step()?;
        let flaky = i.flaky > 0 && i.rng.below(i.flaky) == 0;
        let share = i.rng.below(4);
        let mut r = Ok(());
        if flaky {
            i.failed += 1;
            r = Err(5);
        }
        for b in core::mem::take(&mut i.dirty) {
            if i.broken == Some(b) || flaky && i.rng.below(4) >= share {
                r = Err(5);
                i.lost.insert(b);
                if !i.keeps && i.rng.below(2) == 0 {
                    i.forget(b);
                }
                continue;
            }
            let new = Inner::get(&i.cache, b);
            i.durable.write_block(b, &new).unwrap();
        }
        r
    }
}

type Files = BTreeMap<String, Vec<u8>>;
type State = (u64, Files);

fn state(v: &mut Volume<Chaos>) -> State {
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
    (v.total_blocks(), files)
}

/// One change. `tried` gets the state after each call before it is made.
fn change(
    v: &mut Volume<Chaos>,
    now: &mut State,
    rng: &mut Rng,
    tried: &mut Vec<State>,
) -> Result<()> {
    let root = v.root()?;
    let name = format!("f{}", rng.below(6));
    let data = vec![rng.next() as u8 | 1; 1 + rng.below(30_000) as usize];
    let mut s = now.clone();
    match (s.1.contains_key(&name), rng.below(3)) {
        (true, 0) => {
            s.1.remove(&name);
            tried.push(s.clone());
            v.unlink(root, name.as_bytes())?;
        }
        (true, _) => {
            let f = v.lookup(root, name.as_bytes())?;
            let old = s.1.get_mut(&name).unwrap();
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
            s.1.insert(name.clone(), Vec::new());
            tried.push(s.clone());
            let f = v.create(root, name.as_bytes(), 0o644)?;
            *now = s.clone();
            s.1.insert(name, data.clone());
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
    failed: u64,
    grown: u64,
    read_only: u64,
    bad: u64,
    remounts: u64,
}

/// `kind`: 0 power cuts only, 1 also a broken place in a ring, 2 also flushes that fail.
fn history(seed: u64, kind: u64, seen: &mut Seen) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let first = 4096 + rng.below(400);
    let mut disk = MemoryDisk::new(first as usize);
    disk = Volume::format_with(disk, UUID, HKEY, T, 256)
        .unwrap()
        .unmount()
        .unwrap();
    disk.resize(ROOM).unwrap();
    let dev = Chaos(Rc::new(RefCell::new(Inner {
        cache: disk.clone(),
        durable: disk,
        dirty: BTreeSet::new(),
        lost: BTreeSet::new(),
        last: None,
        broken: None,
        at_once: rng.below(3) == 0,
        unread: BTreeSet::new(),
        left: None,
        flaky: 0,
        rng: Rng(rng.next() | 1),
        cuts: 0,
        failed: 0,
        keeps: false,
        forgets: None,
    })));
    let mut done: State = (first, Files::new());
    // States that may be there although nobody was told.
    let mut maybe: Vec<State> = Vec::new();
    let ctx = |what: &str| format!("seed {seed}, kind {kind}: {what}");
    for session in 0..14 {
        {
            let mut i = dev.0.borrow_mut();
            i.flaky = 0;
            if kind >= 1 && session % 4 == 1 {
                let ring = slot_blocks(done.0, rng.below(RING_SLOTS));
                i.broken = Some(ring[rng.below(2) as usize]);
                seen.bad += 1;
            }
            if session % 4 == 0 {
                i.broken = None;
            }
        }
        if rng.below(2) == 0 {
            // The mount is cut off too.
            let mut i = dev.0.borrow_mut();
            i.left = Some(rng.below(45));
            drop(i);
            if let Ok(v) = Volume::mount(dev.clone(), false, T) {
                drop(v);
            }
            dev.0.borrow_mut().cut();
        }
        if kind == 2 && rng.below(3) == 0 {
            dev.0.borrow_mut().flaky = 6;
        }
        let mut v = Volume::mount(dev.clone(), false, T).unwrap_or_else(|e| {
            panic!("{}", ctx(&format!("no mount in session {session}: {e:?}")))
        });
        seen.remounts += 1;
        dev.0.borrow_mut().flaky = 0;
        if v.is_read_only() {
            // A broken place and a cut that spoiled the other one, or a flush that failed.
            assert!(
                kind > 0,
                "{}",
                ctx(&format!("read-only: {:?}", v.why_read_only()))
            );
            seen.read_only += 1;
        }
        let mut now = state(&mut v);
        let known = now == done || maybe.contains(&now);
        if !known {
            let sizes = |s: &State| -> (u64, Vec<(String, usize)>) {
                (s.0, s.1.iter().map(|(n, d)| (n.clone(), d.len())).collect())
            };
            panic!(
                "{}: read-only {:?}, found {:?}, done {:?}, maybe {:?}",
                ctx(&format!("session {session}")),
                v.why_read_only(),
                sizes(&now),
                sizes(&done),
                maybe.iter().map(sizes).collect::<Vec<_>>()
            );
        }
        if v.is_read_only() || v.needs_remount() {
            // The next session tries again. (What was found may still be in a cache only.)
            drop(v);
            if rng.below(2) == 0 {
                dev.0.borrow_mut().cut();
            }
            continue;
        }
        // What a session that writes has found is durable.
        done = now.clone();
        maybe.clear();
        let batched = rng.below(2) == 0;
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1000,
            })
            .unwrap();
        }
        {
            let mut i = dev.0.borrow_mut();
            i.left = (rng.below(4) != 0).then(|| rng.below(400));
            if kind == 2 {
                i.flaky = [0, 12, 40][rng.below(3) as usize];
            }
        }
        for _ in 0..12 {
            if rng.below(6) == 0 && now.0 + 17 < ROOM {
                let to = (now.0 + 17 + rng.below(500)).min(ROOM);
                let before = now.clone();
                // (It commits the batch first.)
                maybe.push(before);
                let r = v.grow(to);
                now.0 = v.total_blocks();
                maybe.push((to, now.1.clone()));
                if r.is_ok() {
                    assert_eq!(now.0, to);
                    done = now.clone();
                    maybe.clear();
                    seen.grown += 1;
                    if let Some(b) = dev.0.borrow_mut().broken.as_mut()
                        && *b > 16
                    {
                        *b = slot_blocks(to, rng.below(RING_SLOTS))[1];
                    }
                }
            } else {
                match change(&mut v, &mut now, &mut rng, &mut maybe) {
                    Ok(()) if !batched => {
                        done = now.clone();
                        maybe.clear();
                    }
                    Ok(()) => {}
                    Err(_) if v.needs_remount() || dev.0.borrow().left == Some(0) => break,
                    // (No space, or a write that was refused.)
                    Err(_) => {
                        now = state(&mut v);
                        maybe.push(now.clone());
                    }
                }
            }
            if rng.below(3) == 0 && v.sync().is_ok() {
                done = now.clone();
                maybe.clear();
            }
            if v.needs_remount() {
                break;
            }
        }
        if rng.below(3) == 0 {
            if v.sync().is_ok() {
                done = now.clone();
                maybe.clear();
            }
            let r = v.check();
            if dev.0.borrow().left != Some(0) && !v.needs_remount() {
                // (A place that takes no write is told, as it should be.)
                let known = ["old end at", "commit slots: copy"];
                let bad = |p: &&String| kind == 0 || !known.iter().any(|k| p.starts_with(k));
                let bad: Vec<_> = r.problems.iter().filter(bad).collect();
                assert!(bad.is_empty(), "{}: {bad:#?}", ctx("check"));
            }
            let _ = v.unmount();
        } else {
            drop(v);
        }
        if dev.0.borrow().left == Some(0) || rng.below(2) == 0 {
            dev.0.borrow_mut().cut();
        }
        dev.0.borrow_mut().left = None;
    }
    let i = dev.0.borrow();
    seen.cuts += i.cuts;
    seen.failed += i.failed;
}

fn seeds(n: u64) -> core::ops::Range<u64> {
    std::env::var("NXFS_SEEDS").map_or(1..n + 1, |s| {
        let (a, b) = s.split_once("..").unwrap();
        a.parse().unwrap()..b.parse().unwrap()
    })
}

fn run(kind: u64) {
    let mut seen = Seen::default();
    for seed in seeds(150) {
        history(seed, kind, &mut seen);
    }
    if kind == 2 {
        // These have shown faults (#120, #119, #121).
        for seed in [1063, 2741, 4677] {
            history(seed, kind, &mut seen);
        }
    }
    std::eprintln!("kind {kind}: {seen:?}");
    assert!(seen.cuts > 0 && seen.grown > 0);
}

#[test]
fn done_is_done_with_power_cuts() {
    run(0);
}

#[test]
fn done_is_done_with_a_broken_place() {
    run(1);
}

#[test]
fn done_is_done_with_flushes_that_fail() {
    run(2);
}

fn new(d: &MemoryDisk) -> Chaos {
    Chaos(Rc::new(RefCell::new(Inner {
        cache: d.clone(),
        durable: d.clone(),
        dirty: BTreeSet::new(),
        lost: BTreeSet::new(),
        last: None,
        broken: None,
        at_once: false,
        unread: BTreeSet::new(),
        left: None,
        flaky: 0,
        rng: Rng(1),
        cuts: 0,
        failed: 0,
        keeps: true,
        forgets: None,
    })))
}

/// #121. FORMAT 3.3: a growth is reported only when two slots with the new size are each in
/// both rings, so that one bad place does not undo it. One place of ring A takes no write,
/// which a flush says, and the cache goes on showing what was written there.
#[test]
fn a_growth_counts_only_slots_that_are_on_the_device() {
    let (old, to) = (4500, 6000);
    let mut few = Vec::new();
    for ahead in 1..=4 {
        for killed in [false, true] {
            let mut disk = Volume::format_with(MemoryDisk::new(old as usize), UUID, HKEY, T, 256)
                .unwrap()
                .unmount()
                .unwrap();
            disk.resize(ROOM).unwrap();
            let dev = new(&disk);
            let mut v = Volume::mount(dev.clone(), false, T).unwrap();
            let place = slot_blocks(to, v.store.generation() + ahead)[0];
            dev.0.borrow_mut().broken = Some(place);
            if killed {
                // Before the old end goes; the next mount goes on.
                for left in (0..60).rev() {
                    let d = new(&dev.0.borrow().durable);
                    d.0.borrow_mut().broken = Some(place);
                    let mut w = Volume::mount(d.clone(), false, T).unwrap();
                    d.0.borrow_mut().left = Some(left);
                    if w.grow(to).is_err() {
                        d.0.borrow_mut().left = None;
                        drop(w);
                        let w = Volume::mount(d.clone(), false, T).unwrap();
                        look(&d, w.total_blocks(), old, (ahead, left), &mut few);
                    }
                }
                continue;
            }
            v.grow(to).unwrap();
            look(&dev, to, old, (ahead, 99), &mut few);
        }
    }
    assert!(
        few.is_empty(),
        "(place, calls), slots with the new size on the device: {few:?}"
    );
}

/// If the old end is empty: how many slots of ring A on the device name the new size.
fn look(d: &Chaos, now: u64, old: u64, at: (u64, u64), few: &mut Vec<((u64, u64), usize)>) {
    let i = d.0.borrow();
    let gone = (old - 17..old).all(|b| Inner::get(&i.durable, b) == [0; BLOCK]);
    let on_device = |p: u64| {
        let two = slot_blocks(now, p).map(|b| {
            let b = Inner::get(&i.durable, b);
            crate::format::slot::SlotRef::parse(&b, &UUID, p)
                .ok()
                .map(|s| (s.total_blocks(), s.commit_id()))
        });
        two[0].is_some_and(|s| s.0 == now) && two[0] == two[1]
    };
    let n = (0..RING_SLOTS).filter(|p| on_device(*p)).count();
    if now > old && gone && n < 2 {
        few.push((at, n));
    }
}

/// #120. A power cut leaves the slot of a commit in ring A alone. At the next mount that
/// place cannot be read, so the commit before it counts, which is right: nobody was told of
/// the other one. The mount cannot make the place whole either (a loose cable, say). It goes
/// on, writes over blocks of the commit that does not count, and is cut off before its first
/// slot. Then the place can be read again.
#[test]
fn a_commit_that_did_not_count_does_not_come_back_over_reused_blocks() {
    let mut disk = Volume::format_with(MemoryDisk::new(4096), UUID, HKEY, T, 256)
        .unwrap()
        .unmount()
        .unwrap();
    disk.resize(ROOM).unwrap();
    let write = |v: &mut Volume<Chaos>, name: &str, byte: u8| -> Result<()> {
        let root = v.root()?;
        let f = match v.lookup(root, name.as_bytes()) {
            Ok(f) => f,
            Err(_) => v.create(root, name.as_bytes(), 0o644)?,
        };
        v.write_at(f, 0, &vec![byte; 60_000]).map(|_| ())
    };
    let batch = |v: &mut Volume<Chaos>| {
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 1000,
        })
        .unwrap();
    };
    let dev = new(&disk);
    let mut v = Volume::mount(dev.clone(), false, T).unwrap();
    batch(&mut v);
    for i in 0..4 {
        write(&mut v, &format!("f{i}"), i + 1).unwrap();
    }
    v.sync().unwrap();
    let (total, g) = (v.total_blocks(), v.store.generation());
    let place = slot_blocks(total, g + 1);
    let in_b = Inner::get(&dev.0.borrow().durable, place[1]);
    // The commit that is cut off: its slot has reached ring A only.
    write(&mut v, "f0", 9).unwrap();
    write(&mut v, "f5", 9).unwrap();
    v.commit_batch().unwrap();
    assert_eq!(v.store.generation(), g + 1);
    drop(v);
    let mut cut = dev.0.borrow().durable.clone();
    cut.write_block(place[1], &in_b).unwrap();

    let mut back = Vec::new();
    for calls in 0..200 {
        let dev = new(&cut);
        dev.0.borrow_mut().unread.insert(place[0]);
        dev.0.borrow_mut().broken = Some(place[0]);
        let mut v = Volume::mount(dev.clone(), false, T).unwrap();
        if v.is_read_only() {
            return; // (Right, too.)
        }
        let mut now = state(&mut v);
        assert!(!now.1.contains_key("f5"), "generation {g} counts");
        batch(&mut v);
        dev.0.borrow_mut().left = Some(calls);
        let (mut done, mut all) = (false, true);
        for i in 1..4 {
            all &= write(&mut v, &format!("f{i}"), 20 + i).is_ok();
        }
        if all && v.sync().is_ok() {
            dev.0.borrow_mut().left = None;
            now = state(&mut v);
            done = true;
        }
        drop(v);
        // (All that was written has arrived, but for the broken place.)
        let after = {
            let mut i = dev.0.borrow_mut();
            i.broken = None;
            let dirty = core::mem::take(&mut i.dirty);
            for b in dirty.into_iter().filter(|b| *b != place[0]) {
                let new = Inner::get(&i.cache, b);
                i.durable.write_block(b, &new).unwrap();
            }
            i.durable.clone()
        };
        let mut v = Volume::mount(new(&after), false, T).unwrap();
        let root = v.root().unwrap();
        let has_f5 = v.lookup(root, b"f5").is_ok();
        let ro = v.is_read_only();
        let r = v.check();
        if has_f5 || ro || !r.ok() {
            let first = r.problems.first().cloned();
            back.push((calls, has_f5, ro, r.problems.len(), first));
        } else if done {
            assert_eq!(state(&mut v), now);
        }
        if done {
            break;
        }
    }
    assert!(back.is_empty(), "{} cuts: {:#?}", back.len(), back);
}

/// The same in a mirror: the slot of the commit that is cut off is in ring A of member 0
/// alone, and that place comes back.
#[test]
fn a_commit_that_did_not_count_does_not_come_back_in_a_pool() {
    use super::pool_test_help::{closed, mount, pool_on};
    let member = || {
        let d = MemoryDisk::new(ROOM as usize);
        new(&d)
    };
    let v = pool_on(vec![member(), member()], PROFILE_MIRROR2);
    let devs = closed(v);
    let mut v = mount(devs.clone(), false);
    let batch = |v: &mut Volume<_>| {
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 1000,
        })
        .unwrap();
    };
    batch(&mut v);
    let root = v.root().unwrap();
    for i in 0..4 {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![i + 1; 60_000]).unwrap();
    }
    v.sync().unwrap();
    let g = v.store.generation();
    let place = slot_blocks(ROOM, g + 1);
    let read = |d: &Chaos, b: u64| Inner::get(&d.0.borrow().durable, b);
    let before = [0, 1].map(|m| place.map(|b| read(&devs[m], b)));
    // The commit that is cut off.
    let f = v.create(root, b"f5", 0o644).unwrap();
    v.write_at(f, 0, &vec![9; 60_000]).unwrap();
    v.commit_batch().unwrap();
    assert_eq!(v.store.generation(), g + 1);
    drop(v);
    let cut = [0, 1].map(|m| {
        let mut d = devs[m].0.borrow().durable.clone();
        for r in 0..2 {
            if (m, r) != (0, 0) {
                d.write_block(place[r], &before[m][r]).unwrap();
            }
        }
        d
    });

    let mut back = Vec::new();
    for calls in 0..400 {
        let devs = vec![new(&cut[0]), new(&cut[1])];
        devs[0].0.borrow_mut().unread.insert(place[0]);
        devs[0].0.borrow_mut().broken = Some(place[0]);
        let mut v = mount(devs.clone(), false);
        assert!(!v.is_read_only());
        let root = v.root().unwrap();
        assert!(v.lookup(root, b"f5").is_err(), "generation {g} counts");
        batch(&mut v);
        // (Both lose the power at the same call of the second one, about.)
        for d in &devs {
            d.0.borrow_mut().left = Some(calls);
        }
        let mut done = true;
        for i in 1..4 {
            let r = v
                .lookup(root, format!("f{i}").as_bytes())
                .and_then(|f| v.write_at(f, 0, &vec![20 + i; 60_000]));
            done &= r.is_ok();
        }
        done = done && v.sync().is_ok();
        drop(v);
        let after = devs.iter().map(|d| {
            let mut i = d.0.borrow_mut();
            i.broken = None;
            for b in core::mem::take(&mut i.dirty) {
                if b != place[0] {
                    let new = Inner::get(&i.cache, b);
                    i.durable.write_block(b, &new).unwrap();
                }
            }
            new(&i.durable)
        });
        let mut v = mount(after.collect(), false);
        let root = v.root().unwrap();
        let has_f5 = v.lookup(root, b"f5").is_ok();
        let r = v.check();
        if has_f5 || v.is_read_only() || !r.ok() {
            let first = r.problems.first().cloned();
            back.push((calls, has_f5, v.is_read_only(), r.problems.len(), first));
        }
        if done {
            assert!(calls > 10);
            break;
        }
    }
    assert!(back.is_empty(), "{} cuts: {:#?}", back.len(), back);
}

/// #119. The flush of a slot fails, so its copies are in the cache only, and the volume is
/// mounted again, as the documents say. The cache forgets the block between two reads of the
/// mount (it is a clean page for the system): the place shows the commit 16 before that one.
#[test]
fn a_place_that_changes_while_a_mount_reads_does_not_bring_an_old_commit() {
    changing_place(false);
}

/// The same in the boot reader: it would start an older system.
#[test]
fn a_place_that_changes_while_the_boot_reader_reads_does_not_bring_an_old_commit() {
    changing_place(true);
}

fn changing_place(boot: bool) {
    use super::boot::{BootScratch, BootVolume};
    for reads in 1..=6 {
        let mut disk = Volume::format_with(MemoryDisk::new(4300), UUID, HKEY, T, 256)
            .unwrap()
            .unmount()
            .unwrap();
        disk.resize(ROOM).unwrap();
        let dev = new(&disk);
        let mut v = Volume::mount(dev.clone(), false, T).unwrap();
        let root = v.root().unwrap();
        // (Each call is a commit, and is done when it returns.)
        for i in 0..40 {
            v.create(root, format!("saved{i}").as_bytes(), 0o644)
                .unwrap();
        }
        let next = v.store.generation() + 1;
        let place = slot_blocks(v.total_blocks(), next);
        dev.0.borrow_mut().broken = Some(place[0]);
        let _ = v.create(root, b"not saved", 0o644);
        drop(v);
        // (Nothing of it is on the device; the cache still has it in ring A.)
        {
            let mut i = dev.0.borrow_mut();
            i.broken = None;
            for b in [place[1]].into_iter().chain(slot_blocks(4300, next + 1)) {
                let old = Inner::get(&disk, b);
                i.cache.write_block(b, &old).unwrap();
                i.durable.write_block(b, &old).unwrap();
            }
            i.forgets = Some((place[0], reads));
        }
        if boot {
            let mut sc = BootScratch::new();
            let b = BootVolume::open(&dev, &mut sc).unwrap();
            assert!(
                b.lookup(b"saved39", &mut sc).is_ok(),
                "reads {reads}: the boot reader shows commit {} of {}",
                b.generation(),
                next - 1
            );
            continue;
        }
        let mut v = Volume::mount(dev.clone(), false, T).unwrap();
        let root = v.root().unwrap();
        let there = (0..40)
            .filter(|i| v.lookup(root, format!("saved{i}").as_bytes()).is_ok())
            .count();
        assert_eq!(
            there,
            40,
            "reads {reads}: commit {} of {}, read-only {:?}",
            v.store.generation(),
            next - 1,
            v.why_read_only()
        );
    }
}
