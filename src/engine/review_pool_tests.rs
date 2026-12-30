// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults of disks that a review found: a flush that fails, a new disk that dies, two
//! power cuts, one bad block.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::rc::Rc;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::cell::{Cell, RefCell};

use super::format::*;
use super::fs::*;
use super::pool::{MemberState, Pool, PoolError};
use super::pool_test_help::{pool_on, rebuild, states};
use crate::storage::{BLOCK_SIZE, BlockDevice};

type Blk = Rc<[u8; BLOCK_SIZE]>;
type Vol = Volume<Pool<Disk>>;
type Res = core::result::Result<(), i32>;

#[derive(Default, Clone)]
struct Img {
    /// What a power cut leaves.
    dur: BTreeMap<u64, Blk>,
    /// What is read: also what is not flushed, or was lost by a failed flush.
    seen: BTreeMap<u64, Blk>,
    dirty: BTreeSet<u64>,
    unreadable: BTreeSet<u64>,
    /// Requests until the disk is dead for good.
    dies_after: Option<u64>,
    /// Flushes until one fails. What it should have written is lost, but still seen.
    flush_fails_after: Option<u64>,
}

/// A disk with a cache that can lose what it has.
#[derive(Clone, Default)]
struct Disk {
    img: Rc<RefCell<Img>>,
    /// Writes to all disks until the power goes. What is being written then cannot be
    /// read afterwards.
    power: Rc<Cell<Option<u64>>>,
    off: Rc<Cell<bool>>,
}

impl Disk {
    const BLOCKS: u64 = 8192;

    fn beside(&self) -> Self {
        Self {
            img: Rc::default(),
            ..self.clone()
        }
    }

    /// The same disk after a power cut now, with a life of its own.
    fn after_cut(&self) -> Self {
        let mut img = self.img.borrow().clone();
        img.seen = img.dur.clone();
        img.dirty.clear();
        img.dies_after = None;
        img.flush_fails_after = None;
        Self {
            img: Rc::new(RefCell::new(img)),
            ..Self::default()
        }
    }

    fn damage(&self, b: u64) {
        let mut i = self.img.borrow_mut();
        i.dur.insert(b, Rc::new([9; BLOCK_SIZE]));
        i.seen.insert(b, Rc::new([9; BLOCK_SIZE]));
    }

    fn step(&self) -> Res {
        let mut i = self.img.borrow_mut();
        if self.off.get() || i.dies_after == Some(0) {
            return Err(-5);
        }
        i.dies_after = i.dies_after.map(|n| n - 1);
        Ok(())
    }
}

impl BlockDevice for Disk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Res {
        self.step()?;
        let i = self.img.borrow();
        if i.unreadable.contains(&b) {
            return Err(-5);
        }
        *buf = i.seen.get(&b).map_or([0; BLOCK_SIZE], |x| **x);
        Ok(())
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Res {
        self.step()?;
        let mut i = self.img.borrow_mut();
        if self.power.get() == Some(0) {
            self.off.set(true);
            i.unreadable.insert(b);
            return Err(-5);
        }
        self.power.set(self.power.get().map(|n| n - 1));
        i.unreadable.remove(&b);
        i.seen.insert(b, Rc::new(*buf));
        i.dirty.insert(b);
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        Self::BLOCKS
    }

    fn flush(&mut self) -> Res {
        self.step()?;
        let mut i = self.img.borrow_mut();
        let dirty = core::mem::take(&mut i.dirty);
        let left = i.flush_fails_after;
        i.flush_fails_after = left.and_then(|n| n.checked_sub(1));
        if left == Some(0) {
            return Err(-5);
        }
        for b in dirty {
            let x = i.seen[&b].clone();
            i.dur.insert(b, x);
        }
        Ok(())
    }

    fn discard(&mut self, _: u64, _: u64) -> Res {
        self.step()
    }
}

fn pool(profile: u8, n: usize) -> (Vec<Disk>, Vol) {
    let first = Disk::default();
    let disks: Vec<Disk> = (0..n).map(|_| first.beside()).collect();
    (disks.clone(), pool_on(disks, profile))
}

fn mount(devs: Vec<Disk>, degraded: bool) -> core::result::Result<Vol, PoolError> {
    let options = super::pool::PoolOptions {
        degraded,
        ..Default::default()
    };
    Volume::mount_pool_with(devs, (5000, 0), &MountOptions::default(), &options)
}

fn save(v: &mut Vol, name: &str, byte: u8, len: usize) -> Result<()> {
    let root = v.root()?;
    let f = v.create(root, name.as_bytes(), 0o644)?;
    v.write_at(f, 0, &vec![byte; len])?;
    v.sync()
}

fn is_there(v: &mut Vol, name: &str, byte: u8, len: usize) -> bool {
    let mut b = vec![0; len];
    let mut read = |v: &mut Vol| {
        let root = v.root()?;
        let f = v.lookup(root, name.as_bytes())?;
        v.read_at(f, 0, &mut b)
    };
    read(v) == Ok(len) && b.iter().all(|x| *x == byte)
}

const ALL: [(u8, usize); 4] = [
    (PROFILE_MIRROR2, 2),
    (PROFILE_MIRROR3, 3),
    (PROFILE_RAIDZ1, 3),
    (PROFILE_RAIDZ2, 4),
];

/// One flush of disk 1 fails and it is left out. Its device still shows what it lost.
/// After a rebuild, a power cut and the loss of the others, all that was synced is there.
#[test]
fn a_rebuild_after_a_failed_flush_does_not_trust_what_it_reads() {
    let mut bad = Vec::new();
    for (profile, n) in ALL {
        for at in 0..4 {
            let (disks, mut v) = pool(profile, n);
            save(&mut v, "a", 1, 50_000).unwrap();
            disks[1].img.borrow_mut().flush_fails_after = Some(at);
            if save(&mut v, "b", 2, 50_000).is_err() || v.unmount().is_err() {
                continue;
            }
            let mut v = mount(disks.clone(), false).unwrap();
            rebuild(&mut v);
            v.unmount().map(|_| ()).unwrap();
            let keep = match profile {
                PROFILE_MIRROR2 | PROFILE_MIRROR3 => 1..2,
                _ => 1..n.min(3),
            };
            let left = disks[keep].iter().map(Disk::after_cut).collect();
            let whole = mount(left, true).is_ok_and(|mut v| {
                is_there(&mut v, "a", 1, 50_000) && is_there(&mut v, "b", 2, 50_000)
            });
            if !whole {
                bad.push(format!("profile {profile}, flush {at}"));
            }
        }
    }
    assert!(bad.is_empty(), "files lost: {bad:#?}");
}

/// The new disk of a replacement dies in the call. The others are enough.
#[test]
fn a_new_disk_that_dies_does_not_stop_a_healthy_pool() {
    // (first, last request after which it stopped)
    let mut bad: BTreeMap<_, (u64, u64)> = BTreeMap::new();
    for (profile, n) in ALL {
        for at in 0..260 {
            let (disks, mut v) = pool(profile, n);
            save(&mut v, "a", 1, 50_000).unwrap();
            let new = disks[0].beside();
            new.img.borrow_mut().dies_after = Some(at);
            let _ = v.replace_member(0, new.clone(), [3; 16]);
            if new.img.borrow().dies_after != Some(0) {
                break;
            }
            let written = save(&mut v, "b", 2, 50_000);
            let root = v.root().unwrap();
            let deleted = v.unlink(root, b"a");
            if written.is_err() || deleted.is_err() {
                bad.entry(format!(
                    "profile {profile}: write {written:?}, delete {deleted:?}"
                ))
                .or_insert((at, at))
                .1 = at;
            }
        }
    }
    assert!(
        bad.is_empty(),
        "the disk died after so many requests: {bad:#?}"
    );
}

/// Two power cuts, and each time the block that is being written becomes unreadable.
#[test]
fn two_cuts_do_not_shut_out_a_good_disk() {
    let mut bad: BTreeMap<_, Vec<(u64, u64)>> = BTreeMap::new();
    for away in [false, true] {
        for first in 0..60 {
            let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
            save(&mut v, "a", 1, 50_000).unwrap();
            disks[0].power.set(Some(first));
            if save(&mut v, "b", 2, 5000).is_ok() {
                break;
            }
            // Which disk has kept what was not flushed.
            for keeps in 0..4 {
                for second in 0..40 {
                    let shared = Disk::default();
                    let mut d: Vec<Disk> = disks
                        .iter()
                        .enumerate()
                        .map(|(i, d)| {
                            if keeps >> i & 1 != 0 {
                                let mut img = d.img.borrow_mut();
                                img.dur = img.seen.clone();
                            }
                            Disk {
                                img: d.after_cut().img,
                                ..shared.clone()
                            }
                        })
                        .collect();
                    if away {
                        d.truncate(1);
                    }
                    shared.power.set(Some(second));
                    drop(mount(d.clone(), away));
                    if !shared.off.get() {
                        break;
                    }
                    let d: Vec<Disk> = d.iter().map(Disk::after_cut).collect();
                    let now = match mount(d, away) {
                        Err(e) => format!("no mount: {e:?}"),
                        Ok(v) if v.is_read_only() => format!("read-only: {:?}", states(&v)),
                        Ok(v) if !away && states(&v).contains(&MemberState::Missing) => {
                            format!("{:?}", states(&v))
                        }
                        Ok(_) => continue,
                    };
                    bad.entry(format!("disk 1 away {away}: {now}"))
                        .or_default()
                        .push((first, second));
                }
            }
        }
    }
    assert!(bad.is_empty(), "(first cut, second cut): {bad:#?}");
}

/// One block is bad on disk 0. Disk 1, which has it, can be replaced all the same.
#[test]
fn a_disk_can_be_replaced_beside_one_bad_block() {
    let (disks, mut v) = pool(PROFILE_MIRROR2, 2);
    save(&mut v, "a", 1, 50_000).unwrap();
    v.unmount().map(|_| ()).unwrap();
    let blocks: Vec<u64> = disks[0].img.borrow().dur.keys().copied().collect();
    let mut bad = Vec::new();
    for b in blocks {
        if !(FIRST_DATA_BLOCK..Disk::BLOCKS - TAIL_BLOCKS).contains(&b) {
            continue;
        }
        let d: Vec<Disk> = disks.iter().map(Disk::after_cut).collect();
        d[0].damage(b);
        let mut v = mount(d.clone(), false).unwrap();
        if let Err(e) = v.replace_member(1, d[0].beside(), [5; 16]) {
            bad.push((b, e));
        }
    }
    assert!(bad.is_empty(), "refused with a bad block at: {bad:?}");
}
