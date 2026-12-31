// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! One test for each fault that a long search in the engine found.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::cell::{Cell, RefCell};

use super::crypt::{
    KEY_LEN, KdfParams, MasterKey, NONCE_LEN, NewSlot, SlotKey, derive_keyfile_slot_key,
    derive_recovery_slot_key,
};
use super::format::*;
use super::fs::*;
use super::pool::{MemberState, Pool, PoolOptions};
use super::pool_test_help::{DEGRADED, newest, pool_on, remove, states, without};
use super::send::{ReceiveOptions, SendOptions};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

type Blk = Rc<[u8; BLOCK_SIZE]>;
type R<T> = core::result::Result<T, NxfsError>;
type Vol = Volume<Pool<Disk>>;

// ---------------------------------------------------------------- devices

/// The power of all disks: writes left until it fails (if set), and whether it is off.
#[derive(Default)]
pub(super) struct Power {
    pub left: Cell<Option<u64>>,
    pub off: Cell<bool>,
    pub writes: Cell<u64>,
    /// What is being written when it fails cannot be read afterwards.
    pub spoils: Cell<bool>,
}

#[derive(Default, Clone)]
pub(super) struct Img {
    pub size: u64,
    pub dur: BTreeMap<u64, Blk>,
    /// Written, not flushed: every version since the last flush.
    pub dirty: BTreeMap<u64, Vec<Blk>>,
    /// Lost by a failed flush: still in the cache.
    pub ghost: BTreeMap<u64, Blk>,
    pub bad: BTreeSet<u64>,
    /// Bad ones that were written, but not flushed: a power cut can make them bad again.
    pub was_bad: BTreeSet<u64>,
    /// They take no write.
    pub stuck: BTreeSet<u64>,
    pub read_err: bool,
    pub write_err: bool,
    pub flush_err: bool,
    pub dead: bool,
    /// (kind r/w/f/d, countdown): the fault starts then.
    pub fuse: Option<(char, u64)>,
    /// Faults of kind r/w/f end after so many errors (0: never).
    pub errors_left: u64,
}

#[derive(Clone)]
pub(super) struct Disk {
    pub img: Rc<RefCell<Img>>,
    pub power: Rc<Power>,
}

impl Disk {
    pub(super) fn new(size: u64, power: &Rc<Power>) -> Self {
        Self {
            img: Rc::new(RefCell::new(Img {
                size,
                ..Img::default()
            })),
            power: Rc::clone(power),
        }
    }
    /// What is there after a power cut now that keeps nothing unflushed.
    pub(super) fn fork(&self, durable: bool) -> Self {
        let i = self.img.borrow();
        let mut n = Img {
            size: i.size,
            dur: i.dur.clone(),
            bad: i.bad.clone(),
            ..Img::default()
        };
        if durable {
            n.bad.extend(&i.was_bad);
        } else {
            for (b, v) in &i.ghost {
                n.dur.insert(*b, v.clone());
            }
            for (b, v) in &i.dirty {
                n.dur.insert(*b, v.last().unwrap().clone());
            }
        }
        Self {
            img: Rc::new(RefCell::new(n)),
            power: Rc::new(Power::default()),
        }
    }
    /// The power is gone: of the unflushed writes a random part is there.
    pub(super) fn cut(&self, rng: &mut Rng, mode: u64) {
        let mut g = self.img.borrow_mut();
        let i = &mut *g;
        let dirty = core::mem::take(&mut i.dirty);
        for (b, vs) in dirty {
            let keep = match mode {
                0 => false,
                1 => true,
                _ => rng.below(2) == 0,
            };
            if keep {
                let k = if mode == 1 {
                    vs.len() - 1
                } else {
                    rng.below(vs.len() as u64) as usize
                };
                i.dur.insert(b, vs[k].clone());
            } else if i.was_bad.contains(&b) {
                i.bad.insert(b);
            }
        }
        i.was_bad.clear();
        let gh = core::mem::take(&mut i.ghost);
        for (b, v) in gh {
            if mode == 1 || mode == 2 && rng.below(2) == 0 {
                // may have got there all the same
                i.dur.entry(b).or_insert(v);
            }
        }
    }
    pub(super) fn heal(&self) {
        let mut i = self.img.borrow_mut();
        i.read_err = false;
        i.write_err = false;
        i.flush_err = false;
        i.dead = false;
        i.fuse = None;
        i.errors_left = 0;
    }
    /// Whether an armed fault has struck.
    pub(super) fn struck(&self) -> bool {
        let i = self.img.borrow();
        i.read_err || i.write_err || i.flush_err || i.dead
    }
    fn step(&self, kind: char) -> core::result::Result<(), i32> {
        if self.power.off.get() {
            return Err(-5);
        }
        let mut i = self.img.borrow_mut();
        if let Some((k, n)) = i.fuse {
            let counts = k == 'd' || k == kind;
            if counts {
                if n == 0 {
                    i.fuse = None;
                    match k {
                        'r' => i.read_err = true,
                        'w' => i.write_err = true,
                        'f' => i.flush_err = true,
                        _ => i.dead = true,
                    }
                } else {
                    i.fuse = Some((k, n - 1));
                }
            }
        }
        let err = i.dead
            || match kind {
                'r' => i.read_err,
                'w' => i.write_err,
                _ => i.flush_err,
            };
        if err {
            if !i.dead && i.errors_left > 0 {
                i.errors_left -= 1;
                if i.errors_left == 0 {
                    i.read_err = false;
                    i.write_err = false;
                    i.flush_err = false;
                }
            }
            if kind == 'f' && !i.dead {
                let d = core::mem::take(&mut i.dirty);
                for (b, v) in d {
                    i.ghost.insert(b, v.last().unwrap().clone());
                }
            }
            return Err(-5);
        }
        Ok(())
    }
    pub(super) fn peek(&self, b: u64) -> Blk {
        let i = self.img.borrow();
        if let Some(v) = i.dirty.get(&b) {
            return v.last().unwrap().clone();
        }
        if let Some(v) = i.ghost.get(&b) {
            return v.clone();
        }
        i.dur
            .get(&b)
            .cloned()
            .unwrap_or_else(|| Rc::new([0; BLOCK_SIZE]))
    }
}

impl BlockDevice for Disk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.step('r')?;
        if b >= self.img.borrow().size || self.img.borrow().bad.contains(&b) {
            return Err(-5);
        }
        *buf = *self.peek(b);
        Ok(())
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.step('w')?;
        if b >= self.img.borrow().size || self.img.borrow().stuck.contains(&b) {
            return Err(-5);
        }
        self.power.writes.set(self.power.writes.get() + 1);
        let mut data = *buf;
        let mut torn = false;
        if let Some(n) = self.power.left.get() {
            if n == 0 {
                torn = true;
                let old = self.peek(b);
                let at = (self.power.writes.get() % 8) as usize * 512;
                data[at..].copy_from_slice(&old[at..]);
            } else {
                self.power.left.set(Some(n - 1));
            }
        }
        let mut i = self.img.borrow_mut();
        if i.bad.remove(&b) {
            i.was_bad.insert(b);
        }
        i.ghost.remove(&b);
        i.dirty.entry(b).or_default().push(Rc::new(data));
        if torn {
            if self.power.spoils.get() {
                i.bad.insert(b);
            }
            self.power.off.set(true);
            self.power.left.set(None);
            return Err(-5);
        }
        Ok(())
    }
    fn total_blocks(&self) -> u64 {
        self.img.borrow().size
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.step('f')?;
        let mut g = self.img.borrow_mut();
        let i = &mut *g;
        for (b, v) in core::mem::take(&mut i.dirty) {
            i.dur.insert(b, v.last().unwrap().clone());
        }
        i.was_bad.clear();
        Ok(())
    }
    fn discard(&mut self, s: u64, n: u64) -> core::result::Result<(), i32> {
        self.step('w')?;
        let junk: Blk = Rc::new([0xDD; BLOCK_SIZE]);
        let mut i = self.img.borrow_mut();
        for b in s..s + n {
            if i.bad.remove(&b) {
                i.was_bad.insert(b);
            }
            i.ghost.remove(&b);
            i.dirty.entry(b).or_default().push(junk.clone());
        }
        Ok(())
    }
}

pub(super) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut h = self.0;
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^ (h >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Sparse disk in memory: blocks of one byte value cost nothing.
pub(crate) struct Sparse {
    b: BTreeMap<u64, Rc<[u8; BLOCK]>>,
    same: BTreeMap<u8, Rc<[u8; BLOCK]>>,
    n: u64,
}
impl Sparse {
    pub(crate) fn new(n: u64) -> Self {
        Self {
            b: BTreeMap::new(),
            same: BTreeMap::new(),
            n,
        }
    }
}
impl BlockDevice for Sparse {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        match self.b.get(&b) {
            Some(x) => buf.copy_from_slice(&x[..]),
            None => buf.fill(0),
        }
        Ok(())
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        let x = if buf.iter().all(|&c| c == buf[0]) {
            self.same
                .entry(buf[0])
                .or_insert_with(|| Rc::new([buf[0]; BLOCK]))
                .clone()
        } else {
            Rc::new(*buf)
        };
        self.b.insert(b, x);
        Ok(())
    }
    fn total_blocks(&self) -> u64 {
        self.n
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        Ok(())
    }
    fn discard(&mut self, s: u64, n: u64) -> core::result::Result<(), i32> {
        for b in s..s + n {
            self.b.remove(&b);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- pools

fn pool_of(profile: u8, sizes: &[u64]) -> (Rc<Power>, Vec<Disk>, Vol) {
    let power = Rc::new(Power::default());
    let disks: Vec<Disk> = sizes.iter().map(|s| Disk::new(*s, &power)).collect();
    let v = pool_on(disks.clone(), profile);
    (power, disks, v)
}

/// Mounted so that it can be written whoever is missing.
fn degraded(disks: Vec<Disk>) -> R<Vol> {
    let o = MountOptions::default();
    Volume::mount_pool_with(disks, (2000, 0), &o, &DEGRADED).map_err(|e| e.plain())
}

fn save(v: &mut Vol, name: &str, data: &[u8]) -> R<()> {
    let root = v.root()?;
    let f = v.create(root, name.as_bytes(), 0o644)?;
    let mut at = 0;
    while at < data.len() {
        at += v.write_at(f, at as u64, &data[at..])?;
    }
    v.sync()
}

fn rebuild(v: &mut Vol) -> R<()> {
    while !v.rebuild(1000)?.done {}
    Ok(())
}

fn read_file(v: &mut Vol, name: &str) -> R<Vec<u8>> {
    let root = v.root()?;
    let f = v.lookup(root, name.as_bytes())?;
    let mut data = vec![0; v.getattr(f)?.size as usize];
    let n = v.read_at(f, 0, &mut data)?;
    assert_eq!(n, data.len());
    Ok(data)
}

///
/// RAID-Z2, a file of two blocks (its row has one padding column). One block of
/// the row is flipped on one member; another member is replaced and rebuilt to the end.
/// The rebuild makes a padding column on the new disk from the damaged block,
/// unverified, so neither parity agrees with the row. Then one more disk is lost: the
/// file is gone, with one damaged and one lost of five blocks, on a profile that stands two.
#[test]
fn a_rebuild_does_not_take_a_damaged_block_for_the_padding() {
    let mut lost = Vec::new();
    let mut fine = 0;
    for hurt in 0..5usize {
        for new in (0..5).filter(|&n| n != hurt) {
            let (power, mut disks, mut v) = pool_of(PROFILE_RAIDZ2, &[8192; 5]);
            save(&mut v, "a", &[7; 5000]).unwrap();
            // The row of the file's data, and its block on member `hurt`.
            let (b, _) = v
                .store
                .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
                .unwrap()
                .into_iter()
                .map(|(k, _)| (k.objectid, k.ty))
                .find(|&(b, ty)| ty == T_EXTENT && v.store.dev.rz_pos(b).is_some())
                .unwrap();
            let z = v.store.dev.rz_pos(b).unwrap();
            let row = v.store.dev.holders(b);
            assert_eq!((row.len(), z.row), (5, 0));
            let at = row.iter().find(|p| p.0 == hurt).unwrap().1;
            {
                let mut i = disks[hurt].img.borrow_mut();
                let mut x = i.dur.get(&at).map_or([0; 4096], |x| **x);
                x[9] ^= 1;
                i.dur.insert(at, Rc::new(x));
            }
            disks[new] = Disk::new(8192, &power);
            v.replace_member(new as u16, disks[new].clone(), [1; 16])
                .unwrap();
            rebuild(&mut v).unwrap();
            assert!(v.lost_blocks().is_empty());
            assert_eq!(states(&v), [MemberState::Online; 5]);
            v.unmount().map(|_| ()).unwrap();
            for gone in 0..5 {
                let mut v = Volume::mount_pool(without(&disks, gone), true, (2000, 0)).unwrap();
                match read_file(&mut v, "a") {
                    Ok(d) if d == [7; 5000] => fine += 1,
                    e => lost.push(format!(
                        "damaged {hurt}, rebuilt {new}, lost {gone}: {:?}",
                        e.map(|_| ())
                    )),
                }
            }
        }
    }
    assert!(
        lost.is_empty(),
        "{fine} fine, {} not: {lost:#?}",
        lost.len()
    );
}

///
/// RAID-Z2 on five disks. Disk 3 was replaced and is not rebuilt yet; disk 2
/// is unplugged for one mount, which can write nothing (it ends read-only, as no
/// metadata chunk has all members). All the same it writes a slot without disk 2, which
/// is outdated from then on. Then disk 0 dies: two of five are lost, and the pool with it.
#[test]
fn a_mount_that_cannot_write_makes_no_member_stale() {
    let run = |unplugged: bool| {
        let (_, mut disks, mut v) = pool_of(PROFILE_RAIDZ2, &[8196, 8706, 8792, 8403, 8487]);
        save(&mut v, "a", &[1; 50_000]).unwrap();
        disks[3] = Disk::new(8403, &disks[0].power);
        v.replace_member(3, disks[3].clone(), [1; 16]).unwrap();
        v.unmount().map(|_| ()).unwrap();
        let mut ro = None;
        if unplugged {
            let v = Volume::mount_pool(without(&disks, 2), false, (2000, 0)).unwrap();
            ro = Some(v.is_read_only());
            v.unmount().map(|_| ()).unwrap();
        }
        let r = Volume::mount_pool(without(&disks, 0), true, (3000, 0))
            .map_err(|e| e.plain())
            .map(|mut v| read_file(&mut v, "a").map(|d| d.len()));
        (ro, r)
    };
    let (without, with) = (run(false), run(true));
    assert_eq!(with.0, Some(true), "it could write");
    assert!(without.1.is_ok(), "{without:?}");
    assert!(
        with.1 == without.1,
        "disk 0 dead, disk 2 never away: {without:?}; disk 2 away for one mount: (read-only, file) {with:?}"
    );
}

///
/// RAID-Z2 on five disks. A power cut kept the last slot from disk 4 (normal: it
/// is one slot behind and current). At the next mount disk 0 dies while the pool is
/// opened, after its slots were read once and before they were read for the second time:
/// disk 4 is then taken for outdated, and is after the first commit. When disk 1 dies
/// too, two of five are lost, and everything with them.
#[test]
fn a_disk_that_dies_during_the_open_makes_no_other_one_stale() {
    let mut bad = Vec::new();
    let mut runs = 0;
    for cut_at in 0..80u64 {
        let (power, disks, mut v) = pool_of(PROFILE_RAIDZ2, &[8192; 5]);
        save(&mut v, "a", &[1; 50_000]).unwrap();
        power.left.set(Some(cut_at));
        if save(&mut v, "b", &[2; 5000]).is_ok() {
            break;
        }
        drop(v);
        power.off.set(false);
        let mut rng = Rng(1);
        for (i, d) in disks.iter().enumerate() {
            d.cut(&mut rng, u64::from(i != 4));
        }
        if newest(&disks[3]) != newest(&disks[4]) + 1 || newest(&disks[0]) != newest(&disks[3]) {
            continue;
        }
        for ios in 0..40u64 {
            let d: Vec<Disk> = disks.iter().map(|d| d.fork(true)).collect();
            d[0].img.borrow_mut().fuse = Some(('d', ios));
            let Ok(mut v) = degraded(d.clone()) else {
                continue;
            };
            runs += 1;
            let st = states(&v);
            if save(&mut v, "c", &[3; 50_000]).is_err() || v.unmount().is_err() {
                continue;
            }
            // Disk 0 is dead, and now disk 1.
            let r = Volume::mount_pool(d[2..].to_vec(), true, (3000, 0))
                .map_err(|e| e.plain())
                .and_then(|mut v| read_file(&mut v, "c"));
            if r != Ok(vec![3; 50_000]) {
                bad.push(format!("cut {cut_at}, disk 0 dies after {ios}: mounted {st:?}, then without 0 and 1: {:?}", r.map(|_| ())));
            }
        }
    }
    assert!(runs > 0);
    assert!(bad.is_empty(), "{} of {runs}: {bad:#?}", bad.len());
}

///
/// A power cut lets the last slot of a stripe move reach member 0 only (normal:
/// the others are one slot behind and current). At the next mount the disk can be read
/// while the pool is opened, and not any more when the store reads the slots: the
/// store then takes the slot before from the other members, with the chunk map of the newer
/// one. From then on the device tree on disk tells another place of the chunk than the
/// one that is written.
#[test]
fn the_store_takes_the_commit_that_the_pool_was_opened_from() {
    let mut bad: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    let mut runs = 0;
    for cut_at in 0..400u64 {
        // Up to here the same every time.
        let (power, mut disks, mut v) = pool_of(PROFILE_MIRROR2, &[8192; 3]);
        disks.push(Disk::new(8192, &power));
        v.add_member(disks[3].clone(), [1; 16]).unwrap();
        for i in 0..4u8 {
            save(&mut v, &format!("a{i}"), &[i; 200_000]).unwrap();
        }
        power.left.set(Some(cut_at));
        if remove(&mut v, 0).is_ok() {
            break;
        }
        drop(v);
        power.off.set(false);
        // Member 0 has all that was written, the others what was flushed.
        let mut rng = Rng(1);
        for (i, d) in disks.iter().enumerate() {
            d.cut(&mut rng, u64::from(i == 0));
        }
        if newest(&disks[0]) == newest(&disks[1]) {
            continue; // the slot is on all or none
        }
        // (Every seventh one, others for each cut.)
        for reads in (10 + cut_at % 7..60).step_by(7) {
            let d: Vec<Disk> = disks.iter().map(|d| d.fork(true)).collect();
            d[0].img.borrow_mut().fuse = Some(('r', reads));
            let Ok(mut v) = degraded(d.clone()) else {
                continue;
            };
            if v.is_read_only() || !d[0].struck() {
                continue;
            }
            // Files written now, synced, and a clean unmount.
            let mut ok = Vec::new();
            for i in 0..6u8 {
                if save(&mut v, &format!("b{i}"), &[100 + i; 100_000]).is_ok() {
                    ok.push(i);
                }
            }
            if v.unmount().is_err() {
                continue;
            }
            runs += 1;
            d[0].heal();
            let good = Volume::mount_pool(d.clone(), true, (3000, 0))
                .is_ok_and(|v| v.members().iter().all(|m| m.is_online()));
            // Any one disk may die.
            let mut alone = 0;
            for gone in 0..d.len() {
                let one = match Volume::mount_pool(without(&d, gone), true, (3000, 0)) {
                    Err(_) => ok.len(),
                    Ok(mut v) => ok
                        .iter()
                        .filter(|i| {
                            read_file(&mut v, &format!("b{i}")) != Ok(vec![100 + **i; 100_000])
                        })
                        .count(),
                };
                alone = alone.max(one);
            }
            if !good {
                alone = 0; // says itself that it is degraded
            }
            let r = match Volume::mount_pool(d.clone(), false, (3000, 0)) {
                Err(e) => format!("mount {e:?}"),
                Ok(mut v) => {
                    let lost = ok
                        .iter()
                        .map(|i| (format!("b{i}"), vec![100 + i; 100_000]))
                        .chain((0..4).map(|i| (format!("a{i}"), vec![i; 200_000])))
                        .filter(|(n, d)| read_file(&mut v, n) != Ok(d.clone()))
                        .count();
                    let s = v.scrub().unwrap();
                    format!(
                        "fallback {}, files lost {lost}, without one disk {alone}, scrub bad {} unrecoverable {}",
                        v.mounted_fallback().is_some(),
                        s.bad,
                        s.unrecoverable
                    )
                }
            };
            if r != "fallback false, files lost 0, without one disk 0, scrub bad 0 unrecoverable 0"
            {
                bad.entry(r).or_default().push((cut_at, reads));
            }
        }
    }
    assert!(runs > 0);
    assert!(
        bad.is_empty(),
        "{:#?}",
        bad.iter()
            .map(|(k, v)| format!("{k}: {} runs, first (cut, reads) {:?}", v.len(), v[0]))
            .collect::<Vec<_>>()
    );
}

///
/// A scrub heals a block, and the flush of that member fails once (the scrub is
/// an error). The next scrub reads the healed block from the cache: clean. After a
/// power cut the block is bad again, and the member still counts as good.
#[test]
fn a_scrub_after_a_failed_flush_does_not_say_clean() {
    let (power, disks, mut v) = pool_of(PROFILE_MIRROR2, &[8192; 2]);
    save(&mut v, "a", &[1; 50_000]).unwrap();
    // One bad block on member 0.
    let b = (64..8000)
        .find(|&b| disks[0].peek(b)[..] == [1; 4096])
        .unwrap();
    disks[0].img.borrow_mut().dur.insert(b, Rc::new([9; 4096]));
    {
        let mut i = disks[0].img.borrow_mut();
        i.fuse = Some(('f', 1));
        i.errors_left = 1;
    }
    let mut n = 0;
    let first = loop {
        let r = v.scrub();
        n += 1;
        if r.is_err() || n > 3 {
            break r;
        }
        disks[0].img.borrow_mut().dur.insert(b, Rc::new([9; 4096]));
    };
    let second = v.scrub().unwrap();
    let st = states(&v);
    if st[0] != MemberState::Online {
        return; // the pool says itself that it has one good member
    }
    v.unmount().map(|_| ()).unwrap();
    let mut rng = Rng(1);
    disks.iter().for_each(|d| d.cut(&mut rng, 0));
    power.off.set(false);
    // The other member fails.
    let mut v = Volume::mount_pool(vec![disks[0].clone()], true, (2000, 0)).unwrap();
    let got = read_file(&mut v, "a").map(|d| d.len());
    assert!(
        got == Ok(50_000),
        "first scrub {first:?}, second {second:?}, states {st:?}; then without member 1: {got:?}"
    );
}

///
/// A removal has begun, a power cut stopped it, new files took the room, and then
/// the member that is being removed dies: `remove` has no room, `add` and `replace` are
/// refused, and a chunk is never given back, also when all files are deleted.
#[test]
fn a_removal_without_room_whose_member_dies() {
    const SMALL: u64 = 6400;
    let (power, mut disks, mut v) = pool_of(PROFILE_MIRROR2, &[SMALL; 3]);
    // Larger disks for members 1 and 2 give the room for the removal.
    for (i, disk) in disks.iter_mut().enumerate().skip(1) {
        *disk = Disk::new(2 * SMALL, &power);
        v.replace_member(i as u16, disk.clone(), [i as u8; 16])
            .unwrap();
        rebuild(&mut v).unwrap();
    }
    for i in 0..3u8 {
        save(&mut v, &format!("f{i}"), &[i; 300_000]).unwrap();
    }
    power.left.set(Some(100));
    assert_eq!(remove(&mut v, 0).map(|_| ()), Err(NxfsError::Io));
    assert!(power.off.get());
    drop(v);
    power.off.set(false);
    let mut rng = Rng(1);
    disks.iter().for_each(|d| d.cut(&mut rng, 1));
    let mut v = Volume::mount_pool(disks.clone(), false, (2000, 0)).unwrap();
    assert_eq!(v.being_removed(), [0]);
    let mut n = 0;
    let full = loop {
        match save(&mut v, &format!("g{n}"), &[7; 1_500_000]) {
            Ok(()) => n += 1,
            Err(e) => break e,
        }
    };
    assert_eq!(full, NxfsError::NoSpace);
    v.unmount().map(|_| ()).unwrap();
    // Member 0 is dead.
    let mut v = degraded(without(&disks, 0)).unwrap();
    // Even with everything deleted again:
    let root = v.root().unwrap();
    for i in 0..n {
        let _ = v.unlink(root, format!("g{i}").as_bytes());
    }
    for i in 0..5 {
        let _ = v.unlink(root, format!("f{i}").as_bytes());
    }
    v.sync().unwrap();
    let new = || Disk::new(2 * SMALL, &power);
    let gone = remove(&mut v, 0).map(|_| ());
    let add = v.add_member(new(), [5; 16]);
    let replace = v.replace_member(0, new(), [5; 16]).map(|_| ());
    let mut other = Vec::new();
    for i in 1..3 {
        other.push(v.replace_member(i, new(), [5; 16]).map(|_| ()));
        other.push(rebuild(&mut v));
        other.push(remove(&mut v, 0).map(|_| ()));
    }
    let last = rebuild(&mut v);
    assert!(
        !v.store.dev.degraded(),
        "no way back to two copies: writes stopped with {full:?}; remove {gone:?}, add {add:?}, replace {replace:?}, another {other:?}, rebuild {last:?}"
    );
}

///
/// A new disk that fails once while it is put in place of a healthy member:
/// the pool, which needs nothing from it, takes no more writes, and the healthy
/// member is out.
#[test]
fn a_new_disk_that_fails_in_the_replace_does_not_stop_the_pool() {
    let (power, disks, mut v) = pool_of(PROFILE_MIRROR3, &[8192; 3]);
    save(&mut v, "a", &[1; 50_000]).unwrap();
    let d = Disk::new(8192, &power);
    d.img.borrow_mut().fuse = Some(('f', 2)); // the flush of the commit slot
    d.img.borrow_mut().errors_left = 1;
    let r = v.replace_member(0, d.clone(), [3; 16]).map(|_| ());
    assert!(d.img.borrow().fuse.is_none(), "it did not fail");
    let st = states(&v);
    let w = save(&mut v, "b", &[2; 50_000]);
    drop(v);
    let u = Volume::mount_pool(disks, true, (2000, 0)).unwrap();
    assert!(
        w.is_ok(),
        "replace {r:?}, states {st:?}, next write {w:?}; mounted again with the old disks: {:?}",
        states(&u)
    );
}

// ---------------------------------------------------------------- space

/// A file with `n` extents of one block, all on one shared extent run.
fn many_extents(v: &mut Volume<MemoryDisk>, dir: InodeRef, nm: &[u8], n: u64) -> InodeRef {
    let bs = BLOCK as u64;
    let s = v.create(dir, b"src", 0o644).unwrap();
    v.write_at(s, 0, &vec![9u8; 2 * BLOCK]).unwrap();
    let f = v.create(dir, nm, 0o644).unwrap();
    // single blocks, not contiguous on disk
    for i in 0..n.min(64) {
        v.clone_range(s, (i % 2) * bs, f, (n - 1 - i) * bs, bs)
            .unwrap();
    }
    let mut have = 64;
    while have < n {
        let k = have.min(n - have);
        v.clone_range(f, (n - have) * bs, f, (n - have - k) * bs, k * bs)
            .unwrap();
        have += k;
    }
    f
}

/// A volume of `t` blocks (1 % above its reserve is free) that holds one file
/// of single blocks, and was in use for a while: every 16th block was given
/// back once, and 5 % of the blocks were written again in random order.
fn used_volume(t: u64) -> (Volume<Sparse>, InodeRef, u64) {
    let bs = BLOCK as u64;
    let mut v = Volume::format_with(Sparse::new(t), UUID, HKEY, (1, 0), 32768).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"db", 0o644).unwrap();
    let mut n = 0;
    while v.statfs().0 - v.statfs().1 > v.reserve_blocks() + t / 100 {
        // (More than the reserve of the slot is held back when it gets full.)
        match v.write_at(f, n * bs, &[n as u8; BLOCK]) {
            Ok(_) => n += 1,
            Err(NxfsError::NoSpace) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    for b in (0..n).step_by(16) {
        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, b * bs, bs)
            .unwrap();
    }
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 8192,
    })
    .unwrap();
    let mut rng = super::tests::Rng(5);
    for i in 0..t / 20 {
        match v.write_at(f, rng.below(n) * bs, &[i as u8; BLOCK]) {
            Ok(_) | Err(NxfsError::NoSpace) => {}
            Err(e) => panic!("{e:?}"),
        }
    }
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    (v, f, n)
}

///
/// 1 GiB: a commit needed more blocks than its estimate said (the engine's
/// own check in `commit_running` ends the test: "settle wrote 5260 blocks,
/// estimate 4738").
#[test]
#[ignore = "a minute, also in an optimized build"]
fn find_1a_commit_needs_more_than_the_estimate() {
    let (mut v, f, n) = used_volume(262_144);
    for len in [2048u64, 128, 32, 1] {
        let mut at = n;
        while v
            .write_at(f, at * BLOCK as u64, &vec![1; len as usize * BLOCK])
            .is_ok()
        {
            at += len;
        }
    }
    v.sync().unwrap();
}

///
/// 4 GiB (sparse, some 400 MiB of memory, minutes): the commit of a batch has
/// no room, accepted calls are gone, and then nothing can be deleted.
#[test]
#[ignore = "minutes"]
fn find_1b_full_volume_keeps_the_batch_and_can_delete() {
    let bs = BLOCK as u64;
    let (mut v, f, n) = used_volume(1 << 20);
    let root = v.root().unwrap();
    v.sync().unwrap();
    let mut at = n;
    loop {
        let r = v.write_at(f, at * bs, &vec![1; 2048 * BLOCK]);
        if r.is_err() || v.changes_lost() {
            break;
        }
        at += 2048;
    }
    let lost = v.changes_lost();
    // On after a new mount, with a commit for each call (and none that frees
    // the large file: at 64 extents each it would take 14,000 commits).
    let o = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.into_dev(), false, (5, 0), &o).unwrap();
    // The full volume can refuse new things. Then a deletion makes room for them.
    let mut punched = 0;
    let mut room_for = |v: &mut Volume<Sparse>, what: &dyn Fn(&mut Volume<Sparse>) -> R<()>| {
        while let Err(e) = what(v) {
            assert_eq!(e, NxfsError::NoSpace);
            assert!(punched < 64, "no room after {punched} deletions");
            let at = (n / 2 + punched * 1024) * bs;
            v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, at, 1024 * bs)
                .unwrap();
            punched += 1;
        }
    };
    let small: Vec<String> = (0..3).map(|i| format!("t{i}")).collect();
    for n in &small {
        room_for(&mut v, &|v| v.create(root, n.as_bytes(), 0o644).map(|_| ()));
    }
    room_for(&mut v, &|v| v.snapshot(b"s", true).map(|_| ()));
    let snapshot = v.list_subvols().unwrap().last().unwrap().id;
    assert_ne!(snapshot, v.selected_subvol());
    std::println!("{punched} deletions made room");
    let mut at = v.getattr(f).unwrap().size / bs;
    for len in [1024u64, 256, 64, 16, 4, 1] {
        while v
            .write_at(f, at * bs, &vec![2; len as usize * BLOCK])
            .is_ok()
        {
            at += len;
        }
    }
    assert!(!lost, "accepted calls lost");
    // Beside the snapshot a deletion can need more than it gives (SPACE 5.1, 4). Then it
    // says so, and the snapshot can go in any case. After it all of them work.
    let punch = |v: &mut Volume<Sparse>, i: u64| {
        let mode = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
        v.fallocate(f, mode, (i * 5000 + 1) * bs, bs)
    };
    let refused = |r: R<()>| match r {
        Ok(()) => false,
        Err(NxfsError::NoSpace) => true,
        Err(e) => panic!("{e:?}"),
    };
    let mut again: Vec<u64> = (0..12).filter(|&i| refused(punch(&mut v, i))).collect();
    let mut names = small;
    names.retain(|n| refused(v.unlink(root, n.as_bytes())));
    std::println!("refused beside the snapshot: {again:?} {names:?}");
    v.delete_subvol(snapshot).unwrap();
    let mut steps = 0;
    while v.reclaim_pending().unwrap() {
        v.reclaim(1).unwrap();
        steps += 1;
        assert!(steps < 100_000);
    }
    assert!(steps > 0);
    again.retain(|&i| refused(punch(&mut v, i)));
    names.retain(|n| refused(v.unlink(root, n.as_bytes())));
    assert!(again.is_empty() && names.is_empty(), "{again:?} {names:?}");
    v.truncate(f, 0).unwrap();
    v.unlink(root, b"db").unwrap();
}

///
/// Truncate, then make the file long again (`truncate -s 0 f; truncate -s 1G
/// f`), in one batch: all of the old extents go in the second call.
#[test]
fn find_2_growth_over_a_truncate_tail_loses_the_batch() {
    let bs = BLOCK as u64;
    let n = 45_000;
    let mut v = Volume::format_with(MemoryDisk::new(8192), UUID, HKEY, (1, 0), 32768).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = many_extents(&mut v, root, b"image", n);
    let o = v.create(root, b"other", 0o644).unwrap();
    v.sync().unwrap();
    let mut at = 0;
    while v.statfs().0 - v.statfs().1 > v.reserve_blocks() + 600 {
        v.write_at(o, at * bs, &[7; 8 * BLOCK]).unwrap();
        at += 8;
    }
    v.sync().unwrap();
    v.create(root, b"accepted", 0o644).unwrap();
    v.truncate(f, 0).unwrap();
    let r = v.truncate(f, n * bs);
    let s = v.sync();
    let mut v = Volume::mount(v.into_dev(), false, (5, 0)).unwrap();
    let there = v.lookup(root, b"accepted").map(|_| ());
    assert_eq!(
        there,
        Ok(()),
        "a file whose creation was accepted; growing it said {r:?}, sync {s:?}"
    );
}

///
/// `fallocate`: "later writes there cannot fail for lack of space".
#[test]
fn find_3_preallocated_space_can_be_written_on_a_full_volume() {
    let mut v = Volume::format_with(MemoryDisk::new(16384), UUID, HKEY, (1, 0), 32768).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"reserved", 0o644).unwrap();
    v.fallocate(f, 0, 0, 1 << 20).unwrap();
    let o = v.create(root, b"other", 0o644).unwrap();
    let mut at = 0;
    while let Ok(n) = v.write_at(o, at, &[7; 1 << 16]) {
        at += n as u64;
    }
    let mut k = 0;
    while v.create(root, format!("n{k}").as_bytes(), 0o644).is_ok() {
        k += 1;
    }
    v.write_at(f, 0, &[1; BLOCK])
        .expect("a write into preallocated space");
}

/// A clone of a hole is a hole.
#[test]
fn find_4_clone_of_a_sparse_file_takes_no_space() {
    let mut v = Volume::format_with(MemoryDisk::new(16384), UUID, HKEY, (1, 0), 32768).unwrap();
    let root = v.root().unwrap();
    let s = v.create(root, b"sparse", 0o644).unwrap();
    v.truncate(s, 40 << 20).unwrap();
    let c = v.create(root, b"copy", 0o644).unwrap();
    let before = v.statfs().1;
    v.clone_range(s, 0, c, 0, 40 << 20).unwrap();
    let took = v.statfs().1 - before;
    assert!(took < 100, "{took} blocks for a clone of a hole");
}

// ------------------------------------------------------ send and receive

fn fresh(blocks: usize, id: u8) -> Volume<MemoryDisk> {
    Volume::format_with(
        MemoryDisk::new(blocks),
        [id; 16],
        [id ^ 9; 16],
        (1000, 0),
        1024,
    )
    .unwrap()
}

fn send(v: &mut Volume<MemoryDisk>, s: u64, parent: Option<u64>) -> Vec<u8> {
    let mut b = Vec::new();
    v.send(s, parent, &SendOptions::new(), &mut b).unwrap();
    b
}

fn recv(v: &mut Volume<MemoryDisk>, mut s: &[u8], name: &[u8]) -> R<u64> {
    v.receive(&mut s, &ReceiveOptions::new().with_name(name.to_vec()))
}

fn clean(v: &mut Volume<MemoryDisk>, when: &str) {
    let r = v.check();
    assert!(r.ok(), "{when}: fsck {:#?}", r.problems);
}

///
/// The parent snapshot still holds an unlinked, open file (an orphan not
/// reclaimed yet) that the target snapshot, taken from an older state, has
/// under its name. Its extended attributes are not sent.
#[test]
fn xattrs_of_an_inode_that_is_an_orphan_in_the_parent() {
    let mut v = fresh(4096, 1);
    // As every mounted volume in use: reclamation runs between other calls.
    let o = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    v = Volume::mount_with(v.into_dev(), false, (1000, 0), &o).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, b"text").unwrap();
    v.set_xattr(f, b"security.capability", b"caps", 0).unwrap();
    let before = v.snapshot(b"before", true).unwrap();
    // A program has the file open when it is deleted, and a snapshot is taken.
    v.open(f).unwrap();
    v.unlink(root, b"f").unwrap();
    let after = v.snapshot(b"after", true).unwrap();
    // The user goes back to `before` and works on.
    v.release(f).unwrap();
    v.select_subvol(before).unwrap();
    let work = v.snapshot(b"work", false).unwrap();
    v.select_subvol(work).unwrap();
    let next = v.snapshot(b"next", true).unwrap();
    let mut dst = fresh(4096, 2);
    let full = send(&mut v, after, None);
    recv(&mut dst, &full, b"after").unwrap();
    let inc = send(&mut v, next, Some(after));
    let id = recv(&mut dst, &inc, b"next").unwrap();
    clean(&mut dst, "destination");
    dst.select_subvol(id).unwrap();
    let root = dst.root().unwrap();
    let f = dst.lookup(root, b"f").unwrap();
    assert_eq!(
        dst.get_xattr(f, b"security.capability"),
        Ok(b"caps".to_vec())
    );
}

///
/// A snapshot of a plain subvolume cannot be sent while an unlocked
/// encrypted one is selected (mounted), if a file or a long attribute of the
/// snapshot is compressed or has blocks of its own.
#[test]
fn send_while_an_encrypted_subvolume_is_selected() {
    // Files `f0`.. in a plain and an encrypted subvolume, on an LZ4 volume.
    let mut f = super::crypt_repair_tests::fixture(3);
    let v = &mut f.v;
    let root = v.root().unwrap();
    let mut bad = Vec::new();
    for (n, lz4) in [("attr", false), ("lz4", true)] {
        let id = v.snapshot(format!("empty {n}").as_bytes(), false).unwrap();
        v.select_subvol(id).unwrap();
        for e in v.readdir(root, 0, usize::MAX).unwrap() {
            v.unlink(root, &e.name).unwrap();
        }
        let g = v.create(root, b"g", 0o644).unwrap();
        if lz4 {
            v.set_compression(g, true).unwrap();
            v.write_at(g, 0, &[7; 65536]).unwrap();
        } else {
            v.set_xattr(g, b"user.long", &[7; 2000], 0).unwrap();
        }
        let snap = v.snapshot(n.as_bytes(), true).unwrap();
        let mut right = Vec::new();
        v.send(snap, None, &SendOptions::new(), &mut right).unwrap();
        v.select_subvol(f.enc).unwrap();
        // (A change, so that nothing is left in the cache of the last send.)
        let vault = v.root().unwrap();
        v.mkdir(vault, n.as_bytes(), 0o755).unwrap();
        let mut got = Vec::new();
        let r = v.send(snap, None, &SendOptions::new(), &mut got);
        v.select_subvol(FIRST_SUBVOL).unwrap();
        if r.is_err() || got != right {
            bad.push(format!("{n}: {r:?}"));
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

///
/// Reclamation of deleted symlinks stops for a commit after the target of
/// one is gone and before its inode is: a good state that fsck calls damage.
#[test]
fn b2_fsck_reports_a_symlink_that_is_being_reclaimed() {
    let o = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = fresh(4096, 1);
    v = Volume::mount_with(v.into_dev(), false, (1000, 0), &o).unwrap();
    let root = v.root().unwrap();
    for n in 0..100 {
        v.symlink(root, format!("l{n}").as_bytes(), b"target")
            .unwrap();
    }
    for n in 0..100 {
        v.unlink(root, format!("l{n}").as_bytes()).unwrap();
    }
    clean(&mut v, "before");
    while v.reclaim_pending().unwrap() {
        v.reclaim(1).unwrap();
        clean(&mut v, "between two steps of the reclamation");
    }
}

// ---------------------------------------------------------- encryption

fn master(seed: u8) -> MasterKey {
    let mut b = [0u8; KEY_LEN];
    for (i, x) in b.iter_mut().enumerate() {
        *x = seed.wrapping_add((i as u8).wrapping_mul(17));
    }
    MasterKey::from_bytes(&b).unwrap()
}

fn kf(seed: u8) -> SlotKey {
    derive_keyfile_slot_key(&[seed; 64]).unwrap()
}

fn slot(key: SlotKey, n: u8) -> NewSlot {
    NewSlot {
        slot_key: key,
        kdf: KdfParams::None,
        nonce: [n; NONCE_LEN],
    }
}

fn slots(seed: u8) -> [NewSlot; 2] {
    [
        slot(kf(seed), seed),
        slot(
            derive_recovery_slot_key(&[seed ^ 0x55; 32]).unwrap(),
            seed ^ 0x55,
        ),
    ]
}

fn mirror() -> (Rc<Power>, Vec<Disk>, Vol) {
    pool_of(PROFILE_MIRROR2, &[8192; 2])
}

fn replace_second(v: &mut Vol, power: &Rc<Power>) -> R<()> {
    v.replace_member(1, Disk::new(8192, power), [9; 16])?;
    rebuild(v)
}

///
/// Repair corrects the owner of an encrypted node's extent item but not
/// its generation; fsck then says clean, and scrub and rebuild refuse.
#[test]
fn c1_node_extent_generation() {
    let (power, _disks, mut v) = mirror();
    let e = v.crypt_create(b"enc", &master(1), &slots(1)).unwrap();
    v.crypt_unlock(e, &kf(1)).unwrap();
    v.select_subvol(e).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"a", 0o644).unwrap();
    v.sync().unwrap();
    let node = v.store.root_ptr_shared(e).unwrap().block;
    let k = Key::new(node, T_EXTENT, 1);
    v.store.begin().unwrap();
    let mut it = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
    it[8] ^= 1; // the generation
    v.store.insert(EXTENT_TREE, k, &it).unwrap();
    v.store.commit((3000, 0)).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.repair(RepairOptions {
        salvage: true,
        ..Default::default()
    })
    .unwrap();
    let r = v.check();
    let s = v.scrub().unwrap();
    let b = replace_second(&mut v, &power);
    assert!(
        !r.ok() || s.unrecoverable == 0 && b.is_ok(),
        "fsck says clean; scrub: {} lost, rebuild {b:?}",
        s.unrecoverable
    );
}

///
/// `delete_subvol` of an unlocked root with orphans left by a crash: the
/// sync inside it reclaims them, so the old root tag is written beside the
/// new root pointer. A cut before the items are dropped leaves it on disk.
#[test]
fn c2_delete_keeps_old_root_tag() {
    let mut bad = Vec::new();
    for n in 1..400u64 {
        let (power, d, mut v) = mirror();
        let mount = |defer_reclaim| {
            let o = MountOptions {
                defer_reclaim,
                reclaim_on_request: defer_reclaim,
                ..Default::default()
            };
            Volume::mount_pool_with(d.clone(), (4000, 0), &o, &PoolOptions::default()).unwrap()
        };
        let e = v.crypt_create(b"enc", &master(1), &slots(1)).unwrap();
        v.crypt_unlock(e, &kf(1)).unwrap();
        v.select_subvol(e).unwrap();
        let r = v.root().unwrap();
        let f = v.create(r, b"a", 0o644).unwrap();
        v.write_at(f, 0, &[5; 9000]).unwrap();
        v.open(f).unwrap();
        v.unlink(r, b"a").unwrap();
        v.sync().unwrap();
        drop(v); // power cut with an unlinked file open
        let mut v = mount(false);
        v.crypt_unlock(e, &kf(1)).unwrap();
        power.left.set(Some(n));
        let done = v.delete_subvol(e).is_ok() && !power.off.get();
        drop(v); // second power cut, after n writes
        power.left.set(None);
        power.off.set(false);
        let mut rng = Rng(n);
        d.iter().for_each(|d| d.cut(&mut rng, 1));
        if done {
            break;
        }
        let mut v = mount(true);
        let s = v.scrub().unwrap();
        let b = replace_second(&mut v, &power);
        if s.unrecoverable != 0 || b.is_err() {
            bad.push((n, s.unrecoverable, b));
        }
    }
    assert!(bad.is_empty(), "cut, lost in a scrub, rebuild: {bad:?}");
}

///
/// Names of an encrypted subvolume in a check report.
#[test]
fn c3_names_in_report() {
    let d = MemoryDisk::new(5000);
    let mut v = Volume::format(d, UUID, HKEY, (1000, 0)).unwrap();
    let e = v.crypt_create(b"enc", &master(1), &slots(1)).unwrap();
    v.crypt_unlock(e, &kf(1)).unwrap();
    v.select_subvol(e).unwrap();
    let root = v.root().unwrap();
    for i in 0..200 {
        v.create(root, format!("secret-{i:04}").as_bytes(), 0o644)
            .unwrap();
    }
    v.sync().unwrap();
    let mut leaves = Vec::new();
    v.store
        .walk(e, &mut |b, n| {
            if n.is_leaf() {
                leaves.push(b);
            }
            Ok(())
        })
        .unwrap();
    let disk = v.into_dev();
    let mut hit = Vec::new();
    for l in leaves {
        let mut d = disk.clone();
        let mut b = [0; BLOCK];
        d.read_block(l, &mut b).unwrap();
        b[2000] ^= 1;
        d.write_block(l, &b).unwrap();
        let mut v = Volume::mount(d, false, (4000, 0)).unwrap();
        v.crypt_unlock(e, &kf(1)).unwrap();
        let r = v.check();
        hit.extend(r.problems.into_iter().filter(|p| p.contains("secret-")));
    }
    assert!(
        hit.is_empty(),
        "{} lines with names, the first: {:?}",
        hit.len(),
        hit.first()
    );
}

// -------------------------------------------------------------- repair

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn zero(d: &mut MemoryDisk, block: u64) {
    d.write_block(block, &[0; BLOCK]).unwrap();
}

///
/// A salvage copies the whole tree of the damaged subvolume. Without room for it
/// the copy takes the reserve, too, and stays: nothing can be deleted then, and
/// each further repair fails.
#[test]
fn a1_a_salvage_without_room_leaves_the_volume_usable() {
    let mut v = Volume::format_with(MemoryDisk::new(3000), UUID, HKEY, (1000, 0), 256).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 40,
    })
    .unwrap();
    let root = v.root().unwrap();
    for i in 0..3000 {
        v.create(root, format!("f{i}").as_bytes(), 0o600).unwrap();
    }
    let f = v.create(root, b"filler", 0o600).unwrap();
    v.sync().unwrap();
    let mut at = 0;
    while v.statfs().0 - v.statfs().1 > 200 && v.write_at(f, at, &[3; BLOCK]).is_ok() {
        at += BLOCK as u64;
    }
    v.sync().unwrap();
    let mut leaves = Vec::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if n.is_leaf() {
                leaves.push(b);
            }
            Ok(())
        })
        .unwrap();
    let mut disk = v.unmount().unwrap();
    zero(&mut disk, leaves[leaves.len() / 2]);
    let delete = |v: &mut Volume<MemoryDisk>| -> Vec<R<()>> {
        ["f1", "f2", "filler"]
            .iter()
            .map(|n| v.unlink(root, n.as_bytes()))
            .collect()
    };
    let mut v = Volume::mount(disk.clone(), false, (2000, 0)).unwrap();
    assert_eq!(delete(&mut v), vec![Ok(()); 3], "damaged, not repaired");
    let mut v = Volume::mount(disk, false, (2000, 0)).unwrap();
    let r = v.repair(SALVAGE).map(|_| ());
    let mut v = Volume::mount(v.into_dev(), false, (3000, 0)).unwrap();
    assert_eq!(
        delete(&mut v),
        vec![Ok(()); 3],
        "after a repair that said {r:?}"
    );
}

///
/// The lost range of a sparse file is marked with many mappings: on a small
/// volume that is nearly empty they take all space, the reserve too.
#[test]
fn a2_marks_of_a_sparse_file_do_not_fill_the_volume() {
    let mut v = Volume::format_with(MemoryDisk::new(3000), UUID, HKEY, (1000, 0), 256).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"sparse", 0o600).unwrap();
    for i in 0..200 {
        v.write_at(f, i * 8192, &[7; BLOCK]).unwrap();
    }
    let far = 1 << 42;
    v.write_at(f, far, &[9; BLOCK]).unwrap();
    for i in 0..60 {
        let g = v
            .create(root, format!("other{i}").as_bytes(), 0o600)
            .unwrap();
        v.write_at(g, 0, &[1; 5000]).unwrap();
    }
    v.sync().unwrap();
    let mut leaf = 0;
    v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if let super::node::Body::Leaf(items) = &n.body
                && items
                    .iter()
                    .any(|i| i.0 == Key::new(f.ino, T_EXTENT_DATA, far))
            {
                leaf = b;
            }
            Ok(())
        })
        .unwrap();
    let mut disk = v.unmount().unwrap();
    zero(&mut disk, leaf);
    let mut v = Volume::mount(disk, false, (2000, 0)).unwrap();
    let used = v.statfs().1;
    let r = v.repair(SALVAGE).map(|_| ());
    let now = v.statfs();
    assert_eq!(
        v.unlink(root, b"sparse"),
        Ok(()),
        "{used} blocks in use, after a repair that said {r:?} {now:?}"
    );
}

///
/// A preallocated file on a full 8 GiB volume (reserve 1 %), written at random, each
/// block once. The writes may use the room that deletions need: in the end nothing
/// can be deleted.
#[test]
#[ignore = "8 GiB (sparse), half a minute in an optimized build"]
fn promised_writes_leave_room_for_deletions() {
    let bs = BLOCK as u64;
    let t = 2 << 20;
    let mut v = Volume::format_with(Sparse::new(t), UUID, HKEY, (1, 0), 32768).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"image", 0o644).unwrap();
    let n = t / 2;
    v.fallocate(f, 0, 0, n * bs).unwrap();
    let small = v.create(root, b"small", 0o644).unwrap();
    v.write_at(small, 0, &[5; 100_000]).unwrap();
    let o = v.create(root, b"other", 0o644).unwrap();
    let mut at = 0;
    for len in [4096usize, 256, 16, 1] {
        while let Ok(k) = v.write_at(o, at, &vec![7; len * BLOCK]) {
            at += k as u64;
        }
    }
    v.sync().unwrap();
    let mut done = 0;
    while done < n
        && v.write_at(f, done * 640_007 % n * bs, &[done as u8 | 1; BLOCK])
            .is_ok()
    {
        done += 1;
    }
    v.sync().unwrap();
    let free = v.statfs().0 - v.statfs().1;
    let got = [
        v.unlink(root, b"small").map(|_| ()),
        v.fallocate(o, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 1 << 30),
        v.unlink(root, b"other").map(|_| ()),
    ];
    assert_eq!(
        got,
        [Ok(()); 3],
        "after {done} of {n} promised writes, {free} blocks free"
    );
}

///
/// In each RAID-Z row of a file the first column and the parity are damaged: one block
/// is lost, the others are good. After a scrub they must survive one more lost disk.
#[test]
fn good_columns_beside_a_lost_one_have_redundancy() {
    for (profile, members) in [(PROFILE_RAIDZ1, 4), (PROFILE_RAIDZ2, 6)] {
        let (_power, disks, mut v) = pool_of(profile, &vec![8192; members]);
        let blocks = 48u64;
        let data: Vec<u8> = (0..blocks).flat_map(|i| [i as u8 + 1; BLOCK]).collect();
        save(&mut v, "f", &data).unwrap();
        let root = v.root().unwrap();
        let f = v.lookup(root, b"f").unwrap();
        let mut rows = BTreeSet::new();
        for i in 0..blocks {
            let (start, e) = v.extent_at(f.ino, i).unwrap().unwrap();
            let b = e.disk_start + (i - start);
            let z = v.store.dev.rz_pos(b).unwrap();
            if rows.insert((z.chunk, z.row)) {
                for (k, &(m, ph)) in v.store.dev.holders(b).iter().enumerate().take(z.p + 1) {
                    let bad = Rc::new([0xEE - k as u8; BLOCK]);
                    disks[m].img.borrow_mut().dur.insert(ph, bad);
                }
            }
        }
        let _ = v.into_dev();
        let good = |v: &mut Vol| -> BTreeSet<u64> {
            (0..blocks)
                .filter(|&i| {
                    let mut have = [0; BLOCK];
                    v.read_at(f, i * BLOCK as u64, &mut have) == Ok(BLOCK)
                        && have == [i as u8 + 1; BLOCK]
                })
                .collect()
        };
        let mut v = Volume::mount_pool(disks.clone(), false, (2000, 0)).unwrap();
        v.scrub().unwrap();
        let before = good(&mut v);
        assert_eq!(before.len(), blocks as usize - rows.len());
        assert_eq!(states(&v), vec![MemberState::Online; members]);
        v.unmount().map(|_| ()).unwrap();
        for gone in 0..members {
            let mut v = Volume::mount_pool(without(&disks, gone), true, (3000, 0)).unwrap();
            let more = before.difference(&good(&mut v)).count();
            assert_eq!(more, 0, "{members} disks: lost with disk {gone}");
        }
    }
}
