// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Cases 8, 11, 12, 13, 22 and 23 of POOLS 12, each cut off or with a member that fails
//! at every write. `NXFS_CUTS=1` takes every place where only some are taken otherwise.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::pool::{MemberState, PoolError, PoolOptions};
use super::pool_change_tests::rebuild;
use super::pool_history_tests::*;
use super::review4_tests::{Disk, Power, Rng};
use crate::error::NxfsError;

type Opened = core::result::Result<Vol, PoolError>;

fn open(disks: &[Disk], options: PoolOptions) -> Opened {
    Vol::mount_pool_with(disks.to_vec(), NOW, &MountOptions::default(), &options)
}

/// The shapes that can lose a member.
fn shapes() -> impl Iterator<Item = (u8, &'static [u64], usize, String)> {
    let some = SHAPES.into_iter().filter(|s| s.2 > 0);
    some.map(|(p, sizes, lose)| {
        let what = format!("profile {p}, {} members", sizes.len());
        (p, sizes, lose, what)
    })
}

/// Every `n`-th place, or all of them.
fn step(n: usize) -> usize {
    match std::env::var("NXFS_CUTS") {
        Ok(_) => 1,
        Err(_) => n,
    }
}

/// The same disks again, on a power supply of their own.
fn again(disks: &[Disk]) -> (Rc<Power>, Vec<Disk>) {
    let power = Rc::new(Power::default());
    let mut new = forks(disks);
    for d in &mut new {
        d.power = power.clone();
    }
    (power, new)
}

/// How many writes `f` makes.
fn writes(disks: &[Disk], f: &dyn Fn(&[Disk])) -> u64 {
    let (power, disks) = again(disks);
    f(&disks);
    power.writes.get()
}

/// The power fails in the middle of write `n` of `f` (or at its end), and is there again.
fn cut_at(disks: &[Disk], n: u64, f: &dyn Fn(&[Disk])) -> Vec<Disk> {
    let (power, disks) = again(disks);
    power.left.set(Some(n));
    f(&disks);
    power_back(&power, &disks, n);
    disks
}

fn power_back(power: &Power, disks: &[Disk], n: u64) {
    power.left.set(None);
    power.off.set(false);
    for d in disks {
        d.cut(&mut Rng(n + 1), n % 3);
    }
}

/// In the end every member has everything, and as many as may be lost can go.
fn put_in_order(disks: &[Disk], lose: usize, files: u64, what: &str) {
    let mut v = open(disks, MORE).unwrap_or_else(|e| panic!("{what}: {e:?}"));
    all_there(&mut v, files, what);
    rebuild(&mut v, what);
    assert!(v.members().iter().all(|m| m.is_online()), "{what}");
    let r = v.scrub().unwrap();
    assert_eq!((r.unrecoverable, r.bad), (0, 0), "{what}: {r:?}");
    clean(&mut v, what);
    v.unmount().unwrap();
    any_may_go(disks, lose, files, what);
}

/// A file and what must be in it.
struct Known {
    name: String,
    data: Vec<u8>,
}

impl Known {
    fn new(v: &mut Vol, i: u64, blocks: usize) -> Self {
        let name = format!("k{i}");
        let data = bytes(i, blocks * BLOCK);
        save(v, &name, &data).unwrap();
        Known { name, data }
    }

    fn file(&self, v: &mut Vol) -> InodeRef {
        let root = v.root().unwrap();
        v.lookup(root, self.name.as_bytes()).unwrap()
    }

    /// A hole of `n` blocks at block `at`.
    fn punch(&mut self, v: &mut Vol, at: usize, n: usize) {
        let f = self.file(v);
        let how = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
        let (at, n) = (at * BLOCK, n * BLOCK);
        v.fallocate(f, how, at as u64, n as u64).unwrap();
        self.data[at..at + n].fill(0);
    }

    /// `n` blocks that are only allocated, behind the end.
    fn reserve(&mut self, v: &mut Vol, n: usize) {
        let f = self.file(v);
        let at = self.data.len();
        v.fallocate(f, 0, at as u64, (n * BLOCK) as u64).unwrap();
        self.data.resize(at + n * BLOCK, 0);
    }

    fn write(&mut self, v: &mut Vol, at: usize, n: usize, seed: u64) {
        let f = self.file(v);
        let new = bytes(seed, n * BLOCK);
        assert_eq!(v.write_at(f, (at * BLOCK) as u64, &new).unwrap(), new.len());
        self.data[at * BLOCK..][..new.len()].copy_from_slice(&new);
    }

    fn check(&self, v: &mut Vol, what: &str) {
        let got = load(v, &self.name).unwrap_or_else(|e| panic!("{what}: {}: {e:?}", self.name));
        assert!(got == self.data, "{what}: {}", self.name);
    }
}

/// Rows that lose some of their blocks, and rows of which only some were written.
fn make_gaps(v: &mut Vol, files: &mut [Known], round: usize) {
    for (i, f) in files.iter_mut().enumerate() {
        let k = i + round;
        match k % 3 {
            // Single blocks of rows, of each column in turn.
            0 => (0..5).for_each(|n| f.punch(v, n * 6 + k % 5, 1)),
            1 => {
                let end = f.data.len() / BLOCK;
                f.reserve(v, 11);
                f.write(v, end + 1 + k % 4, 1, 900 + k as u64);
                f.write(v, end + 7, 2, 950 + k as u64);
            }
            _ => f.punch(v, 3, 17 + k % 3),
        }
    }
    v.sync().unwrap();
}

/// Case 8: rows are partly freed and partly preallocated before the member goes, while it
/// is away, and between the steps of its rebuild. Then all others are read through the
/// parity (and a mirror by its other copy).
#[test]
fn a_rebuild_of_rows_with_gaps() {
    let mut between = 0;
    for (profile, sizes, lose, shape) in shapes() {
        for away in 0..sizes.len() {
            let what = format!("{shape}, {away} was away");
            let (_, disks, mut v) = new_pool(profile, sizes);
            let mut files: Vec<_> = (0..6).map(|i| Known::new(&mut v, i, 40)).collect();
            make_gaps(&mut v, &mut files, 0);
            v.unmount().unwrap();
            let mut some = disks.clone();
            some.remove(away);
            let mut v = mount_some(&some);
            make_gaps(&mut v, &mut files, 1);
            files.push(Known::new(&mut v, 6, 30));
            v.unmount().unwrap();
            let mut v = mount_some(&disks);
            let mut round = 2;
            loop {
                let p = v.rebuild(8).unwrap();
                assert_eq!(p.lost, 0, "{what}: {:?}", v.lost_blocks());
                if p.done {
                    break;
                }
                if round < 4 {
                    make_gaps(&mut v, &mut files, round);
                    round += 1;
                }
            }
            between += round - 2;
            let r = v.scrub().unwrap();
            assert_eq!((r.bad, r.unrecoverable), (0, 0), "{what}: {r:?}");
            clean(&mut v, &what);
            v.unmount().unwrap();
            for left in without(disks.len(), lose) {
                let some: Vec<Disk> = left.iter().map(|&d| disks[d].fork(true)).collect();
                let what = format!("{what}, only {left:?}");
                let mut v = mount_some(&some);
                files.iter().for_each(|f| f.check(&mut v, &what));
                clean(&mut v, &what);
            }
        }
    }
    // (Not every member has enough for several steps.)
    assert!(between > 20, "{between}");
}

/// A pool whose member 0 lacks the files 6 to 11.
fn one_is_behind(profile: u8, sizes: &[u64]) -> Vec<Disk> {
    let (_, disks, mut v) = new_pool(profile, sizes);
    fill(&mut v, 0, 6);
    v.unmount().unwrap();
    let mut v = mount_some(&disks[1..]);
    fill(&mut v, 6, 12);
    v.unmount().unwrap();
    disks
}

/// Case 12: the first steps of a rebuild are cut off at every write, also of one that was
/// stopped before and begins again. The device never shows an older state as its newest.
#[test]
fn the_beginning_of_a_rebuild_is_cut_off() {
    for (profile, sizes, lose, shape) in shapes() {
        let new = one_is_behind(profile, sizes);
        let begun = forks(&new);
        let mut v = mount_some(&begun);
        assert!(!v.rebuild(3).unwrap().done, "{shape}");
        assert_eq!(v.members()[0].state, MemberState::Rebuilding);
        // (The others go on without it, so its cursor counts no more.)
        drop(v);
        let mut v = mount_some(&begun[1..]);
        save(&mut v, "more", &bytes(77, 20_000)).unwrap();
        v.sync().unwrap();
        v.unmount().unwrap();
        for (disks, how) in [(&new, "new"), (&begun, "begun before")] {
            let start = |d: &[Disk]| {
                if let Ok(mut v) = open(d, MORE) {
                    let _ = v.rebuild(1);
                }
            };
            let all = writes(disks, &start);
            assert!(all > 32, "{shape}, {how}: {all} writes");
            for n in (0..=all).step_by(step(5)) {
                let what = format!("{shape}, {how}, cut at {n} of {all}");
                let disks = cut_at(disks, n, &start);
                // Alone it is what it was, or it cannot be opened.
                if let Ok(mut v) = open(&forks(&disks[..1]), MORE) {
                    assert_eq!(how, "new", "{what}");
                    all_there(&mut v, 6, &what);
                    clean(&mut v, &what);
                }
                put_in_order(&disks, lose, 12, &what);
                if how == "begun before" {
                    let mut v = mount_some(&disks[1..]);
                    assert_eq!(load(&mut v, "more").unwrap(), bytes(77, 20_000));
                }
            }
        }
    }
}

/// Blocks for one call of a rebuild, so that it takes a few.
const PART: u64 = 15;

/// Rebuild a little and write in between: `calls` times, or to the end. How many calls
/// there were.
fn rebuild_with_writes(disks: &[Disk], calls: u64) -> (Vol, u64) {
    let mut v = mount_some(disks);
    for n in 1..=calls {
        if v.rebuild(PART).unwrap().done {
            return (v, n);
        }
        save(&mut v, "between", &bytes(n, 20_000)).unwrap();
        v.sync().unwrap();
    }
    (v, calls)
}

/// How many operations of `kind` disk `d` does in `f`.
fn count(d: &Disk, kind: char, f: impl FnOnce()) -> u64 {
    const MANY: u64 = 1 << 40;
    d.img.borrow_mut().fuse = Some((kind, MANY));
    f();
    let left = d.img.borrow_mut().fuse.take();
    MANY - left.unwrap().1
}

/// Case 11: the member that was rebuilt fails in the very commit that makes it current,
/// or in the fence of the next mount, at each write and each flush. The others go on. What
/// was reported is there, whoever leaves afterwards.
#[test]
fn a_member_fails_as_it_becomes_current() {
    for (profile, sizes, lose, shape) in shapes() {
        let behind = one_is_behind(profile, sizes);
        let (v, calls) = rebuild_with_writes(&forks(&behind), u64::MAX);
        assert!(calls > 1, "{shape}: {calls}");
        v.unmount().unwrap();
        for fence in [false, true] {
            // (The state right before it.)
            let ready = |disks: &[Disk]| {
                let last = if fence { calls } else { calls - 1 };
                let (v, _) = rebuild_with_writes(disks, last);
                if fence {
                    v.unmount().unwrap();
                    return None;
                }
                Some(v)
            };
            let go = |disks: &[Disk], v: Option<Vol>| match v {
                Some(mut v) => {
                    let _ = v.rebuild(PART);
                    v
                }
                None => mount_some(disks),
            };
            for kind in ['w', 'f', 'd'] {
                let disks = again(&behind).1;
                let v = ready(&disks);
                let all = count(&disks[0], kind, || drop(go(&disks, v)));
                assert!(all > 1, "{shape}, {kind}: {all}");
                for n in (0..all).step_by(step(if all > 12 { 5 } else { 1 })) {
                    let what = format!("{shape}, fence {fence}, {kind} fails at {n} of {all}");
                    let disks = again(&behind).1;
                    let v = ready(&disks);
                    disks[0].img.borrow_mut().fuse = Some((kind, n));
                    let mut v = go(&disks, v);
                    assert!(!v.is_read_only(), "{what}: {:?}", v.why_read_only());
                    save(&mut v, "after", &bytes(n, 30_000)).unwrap();
                    v.sync().unwrap();
                    assert!(!v.members()[0].is_online(), "{what}");
                    if n % 2 == 0 {
                        v.unmount().unwrap();
                    } else {
                        drop(v);
                    }
                    for d in &disks {
                        d.heal();
                        d.cut(&mut Rng(n), n % 3);
                    }
                    // Everything is on the others.
                    let mut v = mount_some(&forks(&disks[1..]));
                    all_there(&mut v, 12, &what);
                    assert_eq!(load(&mut v, "after").unwrap(), bytes(n, 30_000), "{what}");
                    drop(v);
                    put_in_order(&disks, lose, 12, &what);
                    let mut v = mount_some(&disks[..sizes.len() - lose]);
                    assert_eq!(load(&mut v, "after").unwrap(), bytes(n, 30_000), "{what}");
                    let last = load(&mut v, "between").unwrap();
                    assert_eq!(last, bytes(calls - 1, 20_000), "{what}");
                }
            }
        }
    }
}

/// The end of a session: closed, or the power fails (0 to 2: what is left of the writes).
fn end(v: Vol, disks: &[Disk], how: u64) {
    match how {
        3 => drop(v.unmount().unwrap()),
        _ => {
            drop(v);
            disks.iter().for_each(|d| d.cut(&mut Rng(how), how));
        }
    }
}

/// Case 13, first part: each member (or two) was left out after the ones before. The last
/// ones have everything, so nothing is asked.
#[test]
fn members_that_left_one_after_the_other_come_back() {
    for (profile, sizes, lose, shape) in shapes() {
        for how in 0..4 {
            let what = format!("{shape}, end {how}");
            let (_, disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 5);
            end(v, &disks, how);
            for gone in 1..=lose {
                let some = &disks[gone..];
                let mut v = mount_some(some);
                fill(&mut v, 5 * gone as u64, 5 * (gone as u64 + 1));
                end(v, some, how);
            }
            put_in_order(&disks, lose, 5 * (lose as u64 + 1), &what);
            // In turn, and each one is rebuilt before the next one leaves.
            let (_, disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 5);
            end(v, &disks, how);
            for round in 1..=sizes.len() + 1 {
                let what = format!("{what}, round {round}");
                let mut v = mount_some(&disks);
                rebuild(&mut v, &what);
                end(v, &disks, how);
                let mut some = disks.clone();
                some.remove(round % sizes.len());
                let mut v = mount_some(&some);
                fill(&mut v, 5 * round as u64, 5 * (round as u64 + 1));
                end(v, &some, how);
            }
            put_in_order(&disks, lose, 5 * (sizes.len() as u64 + 2), &what);
        }
    }
}

/// Case 13, second part: three copies, each of which was used alone. The mount names all
/// three; each of them can be chosen, and the question does not come again.
#[test]
fn three_copies_that_were_used_alone() {
    for how in 0..4 {
        let (_, disks, mut v) = new_pool(PROFILE_MIRROR3, &[8192; 3]);
        fill(&mut v, 0, 5);
        let ids: Vec<_> = v.members().iter().map(|m| m.uuid).collect();
        end(v, &disks, how);
        for (i, d) in disks.iter().enumerate() {
            let mut v = mount_some(core::slice::from_ref(d));
            save(&mut v, "own", &bytes(100 + i as u64, 40_000)).unwrap();
            v.sync().unwrap();
            end(v, core::slice::from_ref(d), how);
        }
        for (i, id) in ids.iter().enumerate() {
            let what = format!("end {how}, part {i}");
            let disks = again(&disks).1;
            match open(&disks, MORE) {
                Err(PoolError::UsedInParts(parts)) => assert_eq!(parts.len(), 3, "{what}"),
                r => panic!("{what}: {:?}", r.map(|_| ())),
            }
            let part = Some(*id);
            let v = open(&disks, PoolOptions { part, ..MORE });
            drop(v.unwrap_or_else(|e| panic!("{what}: {e:?}")));
            put_in_order(&disks, 2, 5, &what);
            for d in &disks {
                let mut v = mount_some(&[d.fork(true)]);
                let own = load(&mut v, "own").unwrap();
                assert!(own == bytes(100 + i as u64, 40_000), "{what}");
            }
        }
    }
}

/// Case 22: the power fails in a commit after an `fsync`, and then again at every write of
/// the next mount: before the head is on all members, between the head and the fence, and
/// in the fence. What `fsync` has reported is there without any member that may be lost.
#[test]
fn two_cuts_around_the_fence_after_an_fsync() {
    for (profile, sizes, lose, shape) in shapes() {
        let (_, base, mut v) = new_pool(profile, sizes);
        fill(&mut v, 0, 6);
        let f = {
            let root = v.root().unwrap();
            v.create(root, b"told", 0o600).unwrap()
        };
        v.write_at(f, 0, &bytes(7, 30_000)).unwrap();
        v.fsync(f).unwrap();
        drop(v);
        // (Nothing unflushed is kept.)
        let next = |d: &[Disk]| {
            if let Ok(mut v) = open(d, MORE) {
                let _ = save(&mut v, "later", &bytes(8, 5000));
                let _ = v.sync();
            }
        };
        let mount = |d: &[Disk]| drop(open(d, MORE));
        let start = writes(&base, &mount);
        let all = writes(&base, &next);
        // The slots of the commit are its last writes.
        let slots = (2 * sizes.len() as u64 + 3).min(all - start);
        for first in (all - slots..=all).step_by(step(2)) {
            let disks = cut_at(&base, first, &next);
            let again = writes(&disks, &mount);
            for second in (0..=again).step_by(step(3)) {
                let what = format!("{shape}, cut at {first} of {all}, then {second} of {again}");
                let disks = cut_at(&disks, second, &mount);
                for left in without(disks.len(), lose) {
                    let some: Vec<Disk> = left.iter().map(|&d| disks[d].fork(true)).collect();
                    let r = open(&some, MORE);
                    let mut v = match r {
                        Ok(v) => v,
                        Err(e) => panic!("{what}, only {left:?}: {e:?}"),
                    };
                    assert!(load(&mut v, "told").unwrap() == bytes(7, 30_000), "{what}");
                }
                put_in_order(&disks, lose, 6, &what);
            }
        }
    }
}

/// The power fails in a commit and again in the next mount, and each time the sector that
/// is being written cannot be read afterwards. With all members, and without those that may
/// be lost: the pool can be opened, and everything is there.
#[test]
fn two_cuts_that_spoil_a_sector() {
    let mut tried = 0;
    for (profile, sizes, lose, shape) in shapes() {
        for gone in [0, lose] {
            let (_, disks, mut v) = new_pool(profile, sizes);
            fill(&mut v, 0, 6);
            v.unmount().unwrap();
            let base = forks(&disks[gone..]);
            if gone > 0 {
                let mut v = mount_some(&base);
                fill(&mut v, 6, 7);
                v.unmount().unwrap();
            }
            let next = |d: &[Disk]| {
                d[0].power.spoils.set(true);
                if let Ok(mut v) = open(d, MORE) {
                    let _ = save(&mut v, "later", &bytes(8, 5000));
                    let _ = v.sync();
                }
            };
            let mount = |d: &[Disk]| {
                d[0].power.spoils.set(true);
                drop(open(d, MORE));
            };
            let start = writes(&base, &mount);
            let all = writes(&base, &next);
            let slots = (2 * base.len() as u64 + 3).min(all - start);
            for first in (all - slots..=all).step_by(step(1)) {
                let disks = cut_at(&base, first, &next);
                let again = writes(&disks, &mount);
                for second in 0..=again {
                    let what = format!(
                        "{shape}, {gone} gone, cut at {first} of {all}, then {second} of {again}"
                    );
                    let disks = cut_at(&disks, second, &mount);
                    tried += 1;
                    let mut v = open(&disks, MORE).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    assert!(!v.is_read_only(), "{what}: {:?}", v.why_read_only());
                    assert!(
                        gone > 0 || v.members().iter().all(|m| m.is_online()),
                        "{what}"
                    );
                    all_there(&mut v, if gone > 0 { 7 } else { 6 }, &what);
                    if gone == 0 {
                        drop(v);
                        put_in_order(&disks, lose, 6, &what);
                    }
                }
            }
        }
    }
    assert!(tried > 300, "{tried}");
}

/// Case 23: nothing more fits into the pool, and a member dies. A new one takes its place,
/// also if the power fails at any write of it.
#[test]
fn a_full_pool_gets_a_new_member_after_any_cut() {
    for (profile, sizes, lose, shape) in shapes() {
        let (_, base, mut v) = new_pool(profile, sizes);
        fill(&mut v, 0, 10);
        let root = v.root().unwrap();
        for (len, names) in [(200, "large"), (1, "small")] {
            for i in 0.. {
                match save(&mut v, &format!("{names}{i}"), &bytes(i, len * BLOCK)) {
                    Ok(()) => {}
                    Err(NxfsError::NoSpace) => break,
                    Err(e) => panic!("{shape}: {e:?}"),
                }
            }
        }
        let mut more = (0..).map(|i| v.mkdir(root, format!("dir{i}").as_bytes(), 0o755));
        assert_eq!(more.find_map(|r| r.err()), Some(NxfsError::NoSpace));
        v.unmount().unwrap();
        // The first disk of `d` is the new one.
        let replace = |d: &[Disk]| -> core::result::Result<(), NxfsError> {
            let mut v = open(&d[1..], MORE).map_err(|e| e.plain())?;
            v.replace_member(0, d[0].clone(), uuid_of(5))?;
            v.rebuild(1).map(|_| ())
        };
        let mut disks = forks(&base);
        disks[0] = Disk::new(sizes[0], &Rc::new(Power::default()));
        let all = writes(&disks, &|d| replace(d).unwrap());
        for n in (0..=all).step_by(step(9)) {
            let what = format!("{shape}, cut at {n} of {all}");
            let disks = cut_at(&disks, n, &|d| {
                let _ = replace(d);
            });
            let v = open(&disks, MORE).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let known = v.members()[0].uuid == uuid_of(5);
            drop(v);
            if !known {
                // It does not belong to the pool yet: the same again.
                replace(&disks).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            }
            put_in_order(&disks, lose, 10, &what);
        }
    }
}

/// The same with a member that lacks something: the power fails twice in the beginning of
/// its rebuild. It still gets everything, and nobody has to add it again.
#[test]
fn two_cuts_in_the_beginning_of_a_rebuild() {
    let mut tried = 0;
    for (profile, sizes, lose, shape) in shapes() {
        let base = one_is_behind(profile, sizes);
        let start = |d: &[Disk]| {
            d[0].power.spoils.set(true);
            if let Ok(mut v) = open(d, MORE) {
                let _ = v.rebuild(1);
            }
        };
        let all = writes(&base, &start);
        for first in (0..=all).step_by(step(5)) {
            let disks = cut_at(&base, first, &start);
            let again = writes(&disks, &start);
            // (The next writes: the other copy of the same slot is one of them.)
            for second in first.saturating_sub(1)..=(first + 3).min(again) {
                let what = format!("{shape}, cut at {first} of {all}, then {second} of {again}");
                let disks = cut_at(&disks, second, &start);
                tried += 1;
                if tried % 10 == 0 {
                    put_in_order(&disks, lose, 12, &what);
                    continue;
                }
                let mut v = open(&disks, MORE).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert!(v.members()[0].state != MemberState::Missing, "{what}");
                rebuild(&mut v, &what);
                assert!(v.members()[0].is_online(), "{what}");
            }
        }
    }
    assert!(tried > 100, "{tried}");
}
