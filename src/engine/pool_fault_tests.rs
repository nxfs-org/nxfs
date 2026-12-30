// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Deterministic pool fault and recovery model.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::rc::Rc;
use alloc::vec;
use core::cell::RefCell;

use super::format::{
    PROFILE_MIRROR2, PROFILE_MIRROR3, PROFILE_RAIDZ1, PROFILE_RAIDZ2, PROFILE_SINGLE, RING_SLOTS,
    slot_blocks,
};
use super::fs::{Durability, MountOptions, Volume};
use super::pool::{MemberState, Pool, PoolError};
use super::pool_test_help::{DEGRADED, bad_copies, pool_on};
use super::tests::Shard;
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const T0: (u64, u32) = (1000, 0);
const FILES: usize = 60;
const NORMAL_RUNS: usize = 60;

type FaultStats = BTreeMap<(&'static str, Fault), (usize, usize)>;

std::thread_local! {
    static FAULT_STATS: RefCell<FaultStats> = const { RefCell::new(BTreeMap::new()) };
    static SYNC_OK_AFTER_FAULT: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    static MEMBERS_BEHIND_SEEN: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    static LOST_BATCHES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fault {
    Write,
    Flush,
    Vanish,
    PowerCut,
}

#[derive(Default)]
struct Arm {
    kind: Option<Fault>,
    at: usize,
    seen: usize,
    vanished: bool,
    fired: bool,
    reads: usize,
    writes: usize,
    flushes: usize,
    drop_flushed_block: bool,
    /// A failing write or flush reports "no space".
    full: bool,
    /// The power fails just after this many more commit slots are durable here.
    slots: Option<usize>,
}

struct FaultImage {
    volatile: MemoryDisk,
    durable: MemoryDisk,
    dirty: BTreeSet<u64>,
}

struct FaultDisk {
    image: Rc<RefCell<FaultImage>>,
    arm: Rc<RefCell<Arm>>,
    cut: Rc<core::cell::Cell<bool>>,
    /// Blocks that are cut off at the end.
    cut_off: Rc<core::cell::Cell<u64>>,
    /// Sectors that cannot be read until they are written, or for that many
    /// more reads.
    bad: Rc<RefCell<BTreeMap<u64, u32>>>,
    /// Sectors that can be read that many times more, and then no longer.
    fades: Rc<RefCell<BTreeMap<u64, u32>>>,
}

impl Clone for FaultDisk {
    fn clone(&self) -> Self {
        Self {
            image: Rc::clone(&self.image),
            arm: Rc::clone(&self.arm),
            cut: Rc::clone(&self.cut),
            cut_off: Rc::clone(&self.cut_off),
            bad: Rc::clone(&self.bad),
            fades: Rc::clone(&self.fades),
        }
    }
}

impl FaultDisk {
    fn group(count: usize, blocks: usize) -> Vec<Self> {
        let cut = Rc::new(core::cell::Cell::new(false));
        (0..count)
            .map(|_| Self::new_with_cut(blocks, Rc::clone(&cut)))
            .collect()
    }

    fn new_with_cut(blocks: usize, cut: Rc<core::cell::Cell<bool>>) -> Self {
        let disk = MemoryDisk::new(blocks);
        Self {
            image: Rc::new(RefCell::new(FaultImage {
                durable: disk.clone(),
                volatile: disk,
                dirty: BTreeSet::new(),
            })),
            arm: Rc::new(RefCell::new(Arm::default())),
            cut,
            cut_off: Rc::default(),
            bad: Rc::default(),
            fades: Rc::default(),
        }
    }

    fn recovered(&self) -> Self {
        let mut image = self.image.borrow_mut();
        image.volatile = image.durable.clone();
        image.dirty.clear();
        drop(image);
        *self.arm.borrow_mut() = Arm::default();
        self.cut.set(false);
        self.clone()
    }

    fn fork(&self) -> Self {
        let durable = self.image.borrow().durable.clone();
        Self {
            image: Rc::new(RefCell::new(FaultImage {
                durable: durable.clone(),
                volatile: durable,
                dirty: BTreeSet::new(),
            })),
            arm: Rc::new(RefCell::new(Arm::default())),
            cut: Rc::clone(&self.cut),
            cut_off: Rc::default(),
            bad: Rc::default(),
            fades: Rc::default(),
        }
    }

    fn arm(&self, fault: Fault, at: usize) {
        *self.arm.borrow_mut() = Arm {
            kind: Some(fault),
            at,
            ..Arm::default()
        };
    }

    fn reset_counts(&self) {
        let mut arm = self.arm.borrow_mut();
        arm.reads = 0;
        arm.writes = 0;
        arm.flushes = 0;
    }

    fn io_count(&self, fault: Fault) -> usize {
        let arm = self.arm.borrow();
        match fault {
            Fault::Write => arm.writes,
            Fault::Flush => arm.flushes,
            Fault::Vanish | Fault::PowerCut => arm.reads + arm.writes + arm.flushes,
        }
    }

    fn fired(&self) -> bool {
        self.arm.borrow().fired
    }

    fn hit(&self, io: FaultIo) -> core::result::Result<(), i32> {
        if self.cut.get() {
            return Err(libc::EIO);
        }
        let mut arm = self.arm.borrow_mut();
        if arm.vanished {
            return Err(libc::EIO);
        }
        let counts = match arm.kind {
            Some(Fault::Write) => io == FaultIo::Write,
            Some(Fault::Flush) => io == FaultIo::Flush,
            Some(Fault::Vanish | Fault::PowerCut) => true,
            _ => false,
        };
        let hit = arm.kind.filter(|_| counts && arm.seen == arm.at);
        if counts {
            arm.seen += 1;
        }
        match io {
            FaultIo::Read => arm.reads += 1,
            FaultIo::Write => arm.writes += 1,
            FaultIo::Flush => arm.flushes += 1,
        }
        match (hit, io) {
            (Some(Fault::Write), FaultIo::Write) => {
                arm.kind = None;
                arm.fired = true;
                Err(if arm.full { libc::ENOSPC } else { libc::EIO })
            }
            (Some(Fault::Flush), FaultIo::Flush) => {
                arm.kind = None;
                arm.fired = true;
                Err(if arm.full { libc::ENOSPC } else { libc::EIO })
            }
            (Some(Fault::Vanish), _) => {
                arm.kind = None;
                arm.vanished = true;
                arm.fired = true;
                Err(libc::EIO)
            }
            (Some(Fault::PowerCut), _) => {
                arm.kind = None;
                arm.fired = true;
                self.cut.set(true);
                Err(libc::EIO)
            }
            _ => Ok(()),
        }
    }

    fn power_cut(&self, rng: &mut Rng, keep_written: bool) {
        let mut image = self.image.borrow_mut();
        let dirty: Vec<u64> = image.dirty.iter().copied().collect();
        let mut keep = BTreeSet::new();
        for &block in &dirty {
            if keep_written && rng.below(2) == 0 {
                let mut buf = [0u8; BLOCK_SIZE];
                image.volatile.read_block(block, &mut buf).unwrap();
                image.durable.write_block(block, &buf).unwrap();
                keep.insert(block);
            }
        }
        image.volatile = image.durable.clone();
        image.dirty.clear();
        if !keep.is_empty() {
            assert!(keep.len() <= dirty.len());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FaultIo {
    Read,
    Write,
    Flush,
}

impl BlockDevice for FaultDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.hit(FaultIo::Read)?;
        if let Some(n) = self.bad.borrow_mut().get_mut(&b)
            && *n > 0
        {
            *n -= 1;
            return Err(libc::EIO);
        }
        if let Some(n) = self.fades.borrow_mut().get_mut(&b) {
            *n = n.checked_sub(1).ok_or(libc::EIO)?;
        }
        self.image.borrow().volatile.read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.hit(FaultIo::Write)?;
        self.bad.borrow_mut().remove(&b);
        let mut image = self.image.borrow_mut();
        image.volatile.write_block(b, buf)?;
        image.dirty.insert(b);
        let slots = self.arm.borrow().slots;
        let first = |i| slot_blocks(image.volatile.total_blocks(), i)[0];
        if let Some(n) = slots.filter(|_| (0..RING_SLOTS).any(|i| first(i) == b)) {
            self.arm.borrow_mut().slots = n.checked_sub(1);
            if n == 0 {
                image.durable.write_block(b, buf)?;
                self.arm.borrow_mut().fired = true;
                self.cut.set(true);
            }
        }
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        self.image.borrow().volatile.total_blocks() - self.cut_off.get()
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.hit(FaultIo::Flush)?;
        let mut image = self.image.borrow_mut();
        let mut dirty: Vec<u64> = image.dirty.iter().copied().collect();
        let drop_one = self.arm.borrow().drop_flushed_block;
        if drop_one && !dirty.is_empty() {
            dirty.remove(0);
        }
        for block in &dirty {
            let mut buf = [0u8; BLOCK_SIZE];
            image.volatile.read_block(*block, &mut buf)?;
            image.durable.write_block(*block, &buf)?;
        }
        image.dirty.clear();
        Ok(())
    }

    fn discard(&mut self, start: u64, count: u64) -> core::result::Result<(), i32> {
        self.hit(FaultIo::Write)?;
        let mut image = self.image.borrow_mut();
        image.volatile.discard(start, count)?;
        for block in start..start + count {
            image.dirty.insert(block);
        }
        Ok(())
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> usize {
        (self.next() % n) as usize
    }
}

#[derive(Clone)]
struct Profile {
    name: &'static str,
    profile: u8,
    members: usize,
}

fn profiles() -> [Profile; 5] {
    [
        Profile {
            name: "single",
            profile: PROFILE_SINGLE,
            members: 1,
        },
        Profile {
            name: "mirror2",
            profile: PROFILE_MIRROR2,
            members: 2,
        },
        Profile {
            name: "mirror3",
            profile: PROFILE_MIRROR3,
            members: 3,
        },
        Profile {
            name: "raidz1",
            profile: PROFILE_RAIDZ1,
            members: 3,
        },
        Profile {
            name: "raidz2",
            profile: PROFILE_RAIDZ2,
            members: 4,
        },
    ]
}

const MEMBER_BLOCKS: usize = 8192;

type Namespace = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Clone)]
struct Model {
    confirmed: Namespace,
    tentative: Namespace,
    states: Vec<Namespace>,
    /// A failed batch commit dropped completed calls: no later sync may succeed.
    lost: bool,
}

fn split(path: &[u8]) -> (&[u8], &[u8]) {
    let slash = path.iter().position(|&b| b == b'/').expect("relative path");
    (&path[..slash], &path[slash + 1..])
}

fn model_path(dir: usize, file: usize) -> Vec<u8> {
    alloc::format!("d{}/f{:03}", dir % 3, file % 1_000).into_bytes()
}

fn lookup_path<D: BlockDevice>(v: &mut Volume<D>, path: &[u8]) -> Result<super::fs::InodeRef> {
    let (dir, name) = split(path);
    let root = v.root()?;
    let dir = v.lookup(root, dir)?;
    v.lookup(dir, name)
}

type Result<T> = core::result::Result<T, NxfsError>;

fn setup_volume(profile: &Profile, batched: bool, disks: &[FaultDisk]) -> Volume<Pool<FaultDisk>> {
    let mut v = pool_on(disks.to_vec(), profile.profile);
    if batched {
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 100_000,
        })
        .unwrap();
    }
    v
}

fn seed_namespace(v: &mut Volume<Pool<FaultDisk>>) -> Model {
    let root = v.root().unwrap();
    let mut dirs = Vec::new();
    for i in 0..3 {
        let name = alloc::format!("d{i}");
        dirs.push(v.mkdir(root, name.as_bytes(), 0o755).unwrap());
    }
    let mut files = BTreeMap::new();
    for i in 0..FILES {
        let dir = dirs[i % 3];
        let path = model_path(i % 3, i);
        let value = alloc::vec![i as u8; 1 + i % 17];
        let f = v.create(dir, &path[3..], 0o644).unwrap();
        v.write_at(f, 0, &value).unwrap();
        files.insert(path, value);
    }
    v.sync().unwrap();
    Model {
        confirmed: files.clone(),
        states: vec![files.clone()],
        tentative: files,
        lost: false,
    }
}

fn apply_random_call(
    v: &mut Volume<Pool<FaultDisk>>,
    model: &mut Model,
    rng: &mut Rng,
    step: usize,
    batched: bool,
) -> Result<()> {
    let keys: Vec<Vec<u8>> = model.tentative.keys().cloned().collect();
    let path = keys[rng.below(keys.len() as u64)].clone();
    let (dir_name, file_name) = split(&path);
    let root = v.root()?;
    let dir = v.lookup(root, dir_name)?;
    let op = rng.below(8);
    let before = model.tentative.clone();
    let result = match op {
        0 => {
            let new = model_path(step % 3, FILES + step);
            let (new_dir_name, new_name) = split(&new);
            let new_dir = v.lookup(root, new_dir_name)?;
            model.tentative.insert(new.clone(), Vec::new());
            v.create(new_dir, new_name, 0o644).map(|_| ())
        }
        1 | 2 => {
            let old = model.tentative.get(&path).cloned().unwrap();
            let f = v.lookup(dir, file_name)?;
            let off = if op == 1 {
                old.len().saturating_sub(3)
            } else {
                0
            };
            let len = (8 * 1024 + step * 509) % (64 * 1024);
            let payload = alloc::vec![(step as u8).wrapping_add(31); len + 1];
            let old = model.tentative.get(&path).unwrap().clone();
            {
                let data = model.tentative.get_mut(&path).unwrap();
                if data.len() < off + payload.len() {
                    data.resize(off + payload.len(), 0);
                }
                data[off..off + payload.len()].copy_from_slice(&payload);
            }
            let result = v.write_at(f, off as u64, &payload);
            if let Ok(n) = result {
                let data = model.tentative.get_mut(&path).unwrap();
                *data = old;
                if data.len() < off + n {
                    data.resize(off + n, 0);
                }
                data[off..off + n].copy_from_slice(&payload[..n]);
                Ok(())
            } else {
                result.map(|_| ())
            }
        }
        3 if keys.len() > 1 => {
            let dst = keys[rng.below(keys.len() as u64)].clone();
            if dst == path {
                return Ok(());
            }
            let (dst_dir_name, dst_name) = split(&dst);
            let dst_dir = v.lookup(root, dst_dir_name)?;
            let data = model.tentative.remove(&path).unwrap();
            model.tentative.insert(dst.clone(), data);
            v.rename(dir, file_name, dst_dir, dst_name, 0)
        }
        4 => {
            model.tentative.remove(&path);
            v.unlink(dir, file_name)
        }
        5 => {
            let size = 2 + step % 83;
            let f = v.lookup(dir, file_name)?;
            model.tentative.get_mut(&path).unwrap().resize(size, 0);
            v.truncate(f, size as u64)
        }
        6 => {
            let name = alloc::format!("s{step}");
            v.snapshot(name.as_bytes(), true).map(|_| ())
        }
        _ => {
            let f = v.lookup(dir, file_name)?;
            if step.is_multiple_of(2) {
                v.fsync(f)
            } else {
                v.sync()
            }
        }
    };
    let candidate = model.tentative.clone();
    if batched && op >= 6 {
        model.note_commit(v, result.is_ok());
    }
    if result.is_err() {
        model.states.push(candidate);
        model.tentative = actual_namespace(v).unwrap_or(before);
    }
    if result.is_ok() && !v.needs_remount() && (!batched || op >= 6) {
        model.confirmed = model.tentative.clone();
        model.states.clear();
        model.states.push(model.tentative.clone());
    } else {
        model.states.push(model.tentative.clone());
    }
    if result.is_ok()
        && !batched
        && let Ok(actual) = actual_namespace(v)
    {
        assert_eq!(
            actual, model.tentative,
            "PerCall model diverged before fault; step={step} op={op}"
        );
    }
    result
}

impl Model {
    /// Check the result of a call that commits the batch. Call it before
    /// `tentative` is replaced by the live view: that view has already lost
    /// the dropped calls, so it cannot show that a later `Ok` is false.
    fn note_commit(&mut self, v: &mut Volume<Pool<FaultDisk>>, ok: bool) {
        if ok {
            assert!(!self.lost, "sync returned Ok after a batch was lost");
        } else if actual_namespace(v).is_ok_and(|live| live != self.tentative) {
            self.lost = true;
            LOST_BATCHES.with(|n| n.set(n.get() + 1));
        }
    }
}

fn actual_namespace(v: &mut Volume<Pool<FaultDisk>>) -> Result<Namespace> {
    let mut out = BTreeMap::new();
    let root = v.root()?;
    for d in 0..3 {
        let dir_name = alloc::format!("d{d}");
        let dir = v.lookup(root, dir_name.as_bytes())?;
        for entry in v.readdir(dir, 0, 4096)? {
            let f = v.lookup(dir, &entry.name)?;
            let a = v.getattr(f)?;
            let mut data = vec![0u8; a.size as usize];
            assert_eq!(v.read_at(f, 0, &mut data)?, data.len());
            let path = [dir_name.as_bytes(), b"/", entry.name.as_slice()].concat();
            out.insert(path, data);
        }
    }
    Ok(out)
}

fn verify_models(v: &mut Volume<Pool<FaultDisk>>, model: &Model, context: &str) {
    let actual = actual_namespace(v).unwrap_or_else(|e| panic!("{context}: read failed {e:?}"));
    let diff = |want: &Namespace| {
        actual
            .iter()
            .chain(want.iter())
            .filter(|(path, _)| actual.get(*path) != want.get(*path))
            .take(4)
            .map(|(path, _)| {
                (
                    path.clone(),
                    actual
                        .get(path)
                        .map(|v| (v.len(), v[..v.len().min(4)].to_vec())),
                    want.get(path)
                        .map(|v| (v.len(), v[..v.len().min(4)].to_vec())),
                )
            })
            .collect::<Vec<_>>()
    };
    let closest = model
        .states
        .iter()
        .map(|state| {
            let paths: Vec<_> = actual
                .keys()
                .chain(state.keys())
                .filter(|path| actual.get(*path) != state.get(*path))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            (
                paths.len(),
                paths
                    .into_iter()
                    .take(4)
                    .map(|path| {
                        (
                            path.clone(),
                            actual
                                .get(&path)
                                .map(|v| (v.len(), v[..v.len().min(4)].to_vec())),
                            state
                                .get(&path)
                                .map(|v| (v.len(), v[..v.len().min(4)].to_vec())),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .min_by_key(|(count, _)| *count);
    assert!(
        model.states.contains(&actual),
        "{context}: recovered namespace is neither confirmed nor tentative; \
         states={} closest_diffs={closest:?} confirmed_diff={:?} tentative_diff={:?}",
        model.states.len(),
        diff(&model.confirmed),
        diff(&model.tentative)
    );
}

/// The devices of a list with places for those that are away.
fn here(disks: &[Option<FaultDisk>]) -> Vec<FaultDisk> {
    disks.iter().flatten().cloned().collect()
}

fn try_mount(
    disks: &[Option<FaultDisk>],
    read_only: bool,
) -> core::result::Result<Volume<Pool<FaultDisk>>, PoolError> {
    Volume::mount_pool(here(disks), read_only, T0)
}

/// Written also where members are missing.
fn mount_degraded(disks: &[Option<FaultDisk>]) -> Volume<Pool<FaultDisk>> {
    Volume::mount_pool_with(here(disks), T0, &MountOptions::default(), &DEGRADED).unwrap()
}

/// What the pool has for each member now.
fn devices(v: &Volume<Pool<FaultDisk>>) -> Vec<Option<FaultDisk>> {
    v.members().iter().map(|m| m.dev.clone()).collect()
}

fn is_behind(s: MemberState) -> bool {
    matches!(s, MemberState::Behind | MemberState::Rebuilding)
}

fn finish_rebuild(v: &mut Volume<Pool<FaultDisk>>, context: &str) {
    for _ in 0..100_000 {
        if v.rebuild(64)
            .unwrap_or_else(|e| panic!("{context}: rebuild {e:?}"))
            .done
        {
            let bad = bad_copies(v);
            assert!(bad.is_empty(), "{context}: {bad:#?}");
            return;
        }
    }
    panic!("{context}: the rebuild does not end");
}

fn force_fault_call(v: &mut Volume<Pool<FaultDisk>>, model: &mut Model, path: &[u8]) -> Result<()> {
    let path = path.to_vec();
    let before = model.tentative.clone();
    let file = lookup_path(v, &path)?;
    let payload = [0xA6; 32 * 1024];
    let old = model.tentative.get(&path).unwrap().clone();
    let data = model.tentative.get_mut(&path).unwrap();
    // A write never shortens the file.
    data.resize(data.len().max(payload.len()), 0);
    data[..payload.len()].copy_from_slice(&payload);
    let result = v.write_at(file, 0, &payload);
    match result {
        Ok(n) => {
            let data = model.tentative.get_mut(&path).unwrap();
            *data = old;
            data.resize(data.len().max(n), 0);
            data[..n].copy_from_slice(&payload[..n]);
            model.states.push(model.tentative.clone());
            Ok(())
        }
        Err(e) => {
            model.states.push(model.tentative.clone());
            model.tentative = actual_namespace(v).unwrap_or(before);
            Err(e)
        }
    }
}

fn fault_run(
    seed: u64,
    profile: &Profile,
    batched: bool,
    ignored_long: bool,
    base_members: &[FaultDisk],
    base_model: &Model,
) {
    let mut rng = Rng(seed);
    let disks: Vec<FaultDisk> = base_members.iter().map(FaultDisk::fork).collect();
    let mut v = Volume::mount_pool(disks.clone(), false, T0).unwrap();
    if batched {
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 100_000,
        })
        .unwrap();
    }
    let mut model = base_model.clone();
    let steps = if ignored_long { 80 } else { 20 + rng.below(21) };
    for step in 0..steps {
        let _ = apply_random_call(&mut v, &mut model, &mut rng, step, batched);
    }
    let fault = [Fault::Write, Fault::Flush, Fault::Vanish, Fault::PowerCut][rng.below(4)];
    let member = rng.below(profile.members as u64);
    let target_path = model
        .tentative
        .keys()
        .next()
        .expect("seed namespace")
        .clone();
    let dry_disks: Vec<FaultDisk> = base_members.iter().map(FaultDisk::fork).collect();
    let mut dry = Volume::mount_pool(dry_disks.clone(), false, T0).unwrap();
    if batched {
        dry.set_durability(Durability::Batched {
            max_dirty_nodes: 100_000,
        })
        .unwrap();
    }
    let mut dry_rng = Rng(seed);
    if !ignored_long {
        assert_eq!(20 + dry_rng.below(21), steps);
    }
    let mut dry_model = base_model.clone();
    for step in 0..steps {
        let _ = apply_random_call(&mut dry, &mut dry_model, &mut dry_rng, step, batched);
    }
    dry_disks[member].reset_counts();
    let dry_result = force_fault_call(&mut dry, &mut dry_model, &target_path);
    let _ = dry.sync();
    let io_count = dry_disks[member].io_count(fault);
    assert!(
        io_count > 0,
        "seed={seed:#x} profile={} fault={fault:?}: no I/O; dry={dry_result:?}",
        profile.name
    );
    let at = if fault == Fault::Flush {
        0
    } else {
        rng.below(io_count as u64)
    };
    disks[member].arm(fault, at);
    let target_result = force_fault_call(&mut v, &mut model, &target_path);
    if target_result.is_ok() && !batched && !v.needs_remount() {
        model.confirmed = model.tentative.clone();
        model.states.clear();
        model.states.push(model.tentative.clone());
    }
    let commit_result = v.sync();
    if batched {
        model.note_commit(&mut v, commit_result.is_ok());
    }
    if commit_result.is_err()
        && let Ok(actual) = actual_namespace(&mut v)
    {
        model.tentative = actual;
        model.states.push(model.tentative.clone());
    }
    let fired = disks[member].fired();
    let target_op = 1;
    assert!(
        fired,
        "seed={seed:#x} profile={} batched={batched} fault={fault:?} op={target_op} never fired (at={at}, ios={io_count}, dry={dry_result:?}, target={target_result:?}, remount={})",
        profile.name,
        v.needs_remount()
    );

    let post_steps = 5 + rng.below(11);
    for step in 0..post_steps {
        if step % 4 == 0 || step % 4 == 2 || step + 1 == post_steps {
            let path = model_path(step % 3, step % FILES);
            if let Ok(file) = lookup_path(&mut v, &path) {
                let result = v.fsync(file);
                if batched {
                    model.note_commit(&mut v, result.is_ok());
                }
                if result.is_ok() && !v.needs_remount() {
                    SYNC_OK_AFTER_FAULT.with(|n| n.set(n.get() + 1));
                    model.confirmed = model.tentative.clone();
                    model.states.clear();
                    model.states.push(model.tentative.clone());
                } else {
                    model.states.push(model.tentative.clone());
                }
            }
        } else {
            let _ = apply_random_call(&mut v, &mut model, &mut rng, steps + 10 + step, batched);
        }
    }
    for disk in &disks {
        disk.power_cut(&mut rng, true);
    }

    drop(v);
    let mut members: Vec<Option<FaultDisk>> =
        disks.iter().map(|disk| Some(disk.recovered())).collect();
    for disk in &disks {
        disk.cut.set(false);
    }
    let mut omitted = Vec::new();
    if profile.members > 1 && rng.below(2) == 0 {
        members[member] = None;
        omitted.push(member);
        if matches!(profile.profile, PROFILE_MIRROR3 | PROFILE_RAIDZ2) && rng.below(2) == 0 {
            let second = (member + 1) % profile.members;
            members[second] = None;
            omitted.push(second);
        }
    }
    let context = alloc::format!(
        "seed={seed:#x} profile={} batched={batched} fault={fault:?} op={target_op} step={steps}",
        profile.name
    );
    let mut recovered = try_mount(&members, false)
        .unwrap_or_else(|e| panic!("{context}: in-redundancy mount failed {e:?}"));
    MEMBERS_BEHIND_SEEN.with(|n| {
        n.set(
            n.get()
                + recovered
                    .members()
                    .iter()
                    .filter(|m| is_behind(m.state))
                    .count(),
        )
    });
    let mut expect_stale = false;
    let check = recovered.check();
    assert!(check.ok(), "{context}: check {:#?}", check.problems);
    verify_models(&mut recovered, &model, &context);
    FAULT_STATS.with(|stats| {
        let mut stats = stats.borrow_mut();
        let entry = stats.entry((profile.name, fault)).or_insert((0, 0));
        entry.0 += usize::from(fired);
        entry.1 += 1;
    });
    let scrub = recovered
        .scrub()
        .unwrap_or_else(|e| panic!("{context}: scrub {e:?}"));
    assert_eq!(scrub.unrecoverable, 0, "{context}: scrub {scrub:?}");
    verify_models(&mut recovered, &model, &context);
    if !omitted.is_empty() && !recovered.is_read_only() {
        let root = recovered.root().unwrap();
        let name = alloc::format!("d{seed:016x}");
        let result = recovered.create(root, name.as_bytes(), 0o644);
        if result.is_ok() {
            expect_stale = recovered.sync().is_ok();
        }
    }
    if !omitted.is_empty() {
        let mut members = devices(&recovered);
        drop(recovered);
        for missing in omitted {
            members[missing] = Some(disks[missing].recovered());
        }
        recovered = try_mount(&members, false)
            .unwrap_or_else(|e| panic!("{context}: restore original member {e:?}"));
        MEMBERS_BEHIND_SEEN.with(|n| {
            n.set(
                n.get()
                    + recovered
                        .members()
                        .iter()
                        .filter(|m| is_behind(m.state))
                        .count(),
            )
        });
        if expect_stale {
            assert!(
                recovered.members().iter().any(|m| is_behind(m.state)),
                "{context}: restored member was trusted after missing a degraded commit"
            );
        }
    }
    finish_rebuild(&mut recovered, &context);
    assert!(recovered.check().ok(), "{context}: check after the rebuild");
    verify_models(&mut recovered, &model, &context);
}

fn normal_fault_matrix(long: bool) {
    let runs = if long { 2_000 } else { NORMAL_RUNS };
    let mut shard = Shard::new();
    for profile in profiles() {
        let fresh = FaultDisk::group(profile.members, MEMBER_BLOCKS);
        let mut base = setup_volume(&profile, true, &fresh);
        let base_model = seed_namespace(&mut base);
        drop(base);
        let base_members = fresh;
        for run in (0..runs).filter(|_| shard.mine()) {
            let batched = run % 2 == 0;
            let seed = 0xA11C_E555_0000_0000 ^ (profile.profile as u64) << 48 ^ run as u64;
            fault_run(seed, &profile, batched, long, &base_members, &base_model);
        }
    }
    shard.report();
}

#[test]
fn pool_fault_model() {
    normal_fault_matrix(false);
    FAULT_STATS.with(|stats| {
        for ((profile, fault), (fired, total)) in stats.borrow().iter() {
            eprintln!(
                "POOL_FAULT_STATS profile={profile} fault={fault:?} fired={fired} total={total}"
            );
            assert!(
                fired * 100 >= total * 95,
                "profile={profile} fault={fault:?}: only {fired}/{total} fired"
            );
        }
    });
    let sync_ok = SYNC_OK_AFTER_FAULT.with(core::cell::Cell::get);
    eprintln!("POOL_FAULT_SYNC_OK_AFTER_FAULT={sync_ok}");
    let stale = MEMBERS_BEHIND_SEEN.with(core::cell::Cell::get);
    eprintln!("POOL_FAULT_MEMBERS_BEHIND_SEEN={stale}");
    assert!(stale > 0, "fault matrix never observed a stale member");
    let lost = LOST_BATCHES.with(core::cell::Cell::get);
    eprintln!("POOL_FAULT_LOST_BATCHES={lost}");
    assert!(lost > 0, "fault matrix never lost a batch");
}

#[test]
#[ignore = "long pool fault matrix"]
fn pool_fault_model_long() {
    normal_fault_matrix(true);
}

/// After a failed per-call write every `fsync` fails, for a program that looks
/// at nothing else. What was durable before is still there after a power cut.
#[test]
fn per_call_fsync_fails_after_a_failed_call() {
    let profile = profiles()[0].clone();
    let disks = FaultDisk::group(profile.members, MEMBER_BLOCKS);
    let mut v = setup_volume(&profile, false, &disks);
    let root = v.root().unwrap();
    let changed = v.create(root, b"changed", 0o644).unwrap();
    let other = v.create(root, b"other", 0o644).unwrap();
    v.write_at(other, 0, b"confirmed").unwrap();
    disks[0].arm(Fault::Flush, 0);
    assert!(v.write_at(changed, 0, b"new data").is_err());
    assert!(v.needs_remount());
    assert_eq!(v.fsync(changed), Err(NxfsError::Io));
    assert_eq!(v.fsync(other), Err(NxfsError::Io));
    assert!(v.write_at(other, 0, b"refused").is_err());
    disks[0].power_cut(&mut Rng(1), false);
    drop(v);
    let mut v = Volume::mount_pool(vec![disks[0].recovered()], false, T0).unwrap();
    let other = v.lookup(root, b"other").unwrap();
    let mut data = [0u8; 9];
    assert_eq!(v.read_at(other, 0, &mut data).unwrap(), 9);
    assert_eq!(&data, b"confirmed");
}

#[test]
fn beyond_redundancy_never_returns_wrong_data() {
    for profile in profiles() {
        let fresh = FaultDisk::group(profile.members, MEMBER_BLOCKS);
        let mut base = setup_volume(&profile, true, &fresh);
        let model = seed_namespace(&mut base);
        let root = base.root().unwrap();
        let mut rng = Rng(0xBADC_0000 ^ profile.profile as u64);
        for step in 0..12 {
            let path = model_path(step % 3, step % FILES);
            if let Ok(file) = lookup_path(&mut base, &path) {
                let _ = base.write_at(file, 0, &[step as u8; 64 * 1024]);
            }
        }
        fresh[0].arm(Fault::Write, 0);
        let fault_file = lookup_path(&mut base, b"d0/f000").unwrap();
        let _ = base.write_at(fault_file, 0, &[0xAA; 4096]);
        let _ = base.sync();
        for disk in &fresh {
            disk.power_cut(&mut rng, true);
        }
        drop(base);
        let members: Vec<FaultDisk> = fresh.iter().map(|disk| disk.recovered()).collect();
        let _ = root;
        let failures = match profile.profile {
            PROFILE_SINGLE => profile.members,
            PROFILE_MIRROR3 | PROFILE_RAIDZ2 => 3,
            PROFILE_MIRROR2 | PROFILE_RAIDZ1 => 2,
            _ => unreachable!(),
        };
        let reduced = members[failures..].to_vec();
        match Volume::mount_pool(reduced, false, T0) {
            Err(_) => {}
            Ok(mut v) => match actual_namespace(&mut v) {
                Err(_) => {}
                Ok(actual) => assert!(
                    actual == model.confirmed,
                    "profile={} beyond redundancy returned wrong data",
                    profile.name
                ),
            },
        }
    }
}

#[test]
fn power_cut_drops_only_unconfirmed_writes() {
    let profile = profiles()[1].clone();
    let disks = FaultDisk::group(profile.members, MEMBER_BLOCKS);
    let mut v = setup_volume(&profile, true, &disks);
    let mut model = seed_namespace(&mut v);
    let root = v.root().unwrap();
    let f = lookup_path(&mut v, b"d0/f000").unwrap();
    v.write_at(f, 0, b"new").unwrap();
    model.tentative.insert(b"d0/f000".to_vec(), b"new".to_vec());
    v.fsync(f).unwrap();
    model.confirmed = model.tentative.clone();
    model.states.clear();
    model.states.push(model.tentative.clone());
    for disk in &disks {
        disk.power_cut(&mut Rng(0x1234), true);
    }
    drop(v);
    let mut recovered = Volume::mount_pool(disks, false, T0).unwrap();
    let _ = root;
    verify_models(&mut recovered, &model, "confirmed fsync");
    let scrub = recovered.scrub().unwrap();
    assert_eq!(
        scrub.bad, 0,
        "a confirmed flush left a stale member: {scrub:?}"
    );
}

/// Writing with less redundancy.
#[path = "pool_degraded_tests.rs"]
mod degraded;
