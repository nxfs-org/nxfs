// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Crash-injection harness (docs/TESTING.md 2).
//!
//! `CrashDisk` records every write and flush of a workload. For every event
//! index the harness builds crash images (prefix, flushed-only, seeded
//! random subsets of unflushed writes, torn last write), mounts each one
//! (which runs recovery), fsck-checks it, and compares the visible state with
//! the model before/after the in-flight operation. Recovery itself is then
//! crashed at every event it issues and recovered again.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::format::{BLOCK, FIRST_SUBVOL, WITH_INLINE, WITH_LZ4};
use super::fs::*;
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::storage::BlockDevice;

#[cfg(feature = "test-internals")]
mod random;

/// Sparse in-memory image. Copies share their blocks and, until one of them
/// is written, the map: a sweep makes several copies per crash point.
#[derive(Clone)]
pub(crate) struct Image {
    total: u64,
    blocks: Rc<BTreeMap<u64, Rc<[u8; BLOCK]>>>,
}

impl Image {
    fn new(total: u64) -> Self {
        Self {
            total,
            blocks: Rc::default(),
        }
    }
    fn put(&mut self, b: u64, d: &[u8; BLOCK]) {
        self.put_shared(b, &Rc::new(*d));
    }
    fn put_shared(&mut self, b: u64, d: &Rc<[u8; BLOCK]>) {
        Rc::make_mut(&mut self.blocks).insert(b, Rc::clone(d));
    }
}

impl super::relink::Blocks for Image {
    fn get(&mut self, block: u64) -> Option<[u8; BLOCK]> {
        self.blocks.get(&block).map(|b| **b)
    }
    fn set(&mut self, block: u64, b: &[u8; BLOCK]) {
        self.put(block, b);
    }
}

impl Image {
    /// For a look-up; equal images have equal sums.
    fn sum(&self) -> u64 {
        self.blocks.iter().fold(0, |x, (b, d)| {
            (x.rotate_left(9) ^ b).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ u64::from(crate::storage::crc32c(&d[..]))
        })
    }
    /// The same blocks with the same bytes.
    fn same(&self, other: &Image) -> bool {
        self.total == other.total
            && self.blocks.len() == other.blocks.len()
            && self
                .blocks
                .iter()
                .zip(other.blocks.iter())
                .all(|((a, x), (b, y))| a == b && (Rc::ptr_eq(x, y) || x == y))
    }
}

#[derive(Clone)]
enum Ev {
    W(u64, Rc<[u8; BLOCK]>),
    F,
}

/// Device that applies writes to a volatile image and logs every event.
pub(crate) struct CrashDisk {
    img: Image,
    log: Rc<RefCell<Vec<Ev>>>,
}

impl CrashDisk {
    /// A blank logged crash device of `total` blocks.
    pub(crate) fn new(total: u64) -> Self {
        Self {
            img: Image::new(total),
            log: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// A device over a (fuzzed) image, without an event log.
    pub(crate) fn from_image(img: Image) -> Self {
        Self {
            img,
            log: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// A copy of the current image.
    pub(crate) fn image(&self) -> Image {
        self.img.clone()
    }

    /// Clear recorded write/flush events (e.g. after format/setup).
    pub(crate) fn clear_log(&self) {
        self.log.borrow_mut().clear();
    }

    /// Number of logged write/flush events since creation or `clear_log`.
    pub(crate) fn event_count(&self) -> usize {
        self.log.borrow().len()
    }

    /// Build crash images for every logged event index `1..=len` across all
    /// standard crash variants (`Prefix`, `FlushedOnly`, `Subset`, `TornLast`).
    pub(crate) fn crash_images(&self, base: &Image) -> Vec<(usize, Image)> {
        let log = self.log.borrow();
        let mut out = Vec::with_capacity(log.len() * VARIANTS.len());
        for k in 1..=log.len() {
            for var in VARIANTS {
                out.push((k, crash_image(base, &log, k, var)));
            }
        }
        out
    }
}

impl BlockDevice for CrashDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        if b >= self.img.total {
            return Err(5);
        }
        match self.img.blocks.get(&b) {
            Some(d) => buf.copy_from_slice(&d[..]),
            None => buf.fill(0),
        }
        Ok(())
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        if b >= self.img.total {
            return Err(5);
        }
        let d = Rc::new(*buf);
        self.img.put_shared(b, &d);
        self.log.borrow_mut().push(Ev::W(b, d));
        Ok(())
    }
    fn total_blocks(&self) -> u64 {
        self.img.total
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.log.borrow_mut().push(Ev::F);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Variant {
    /// Every write before the index reached the media.
    Prefix,
    /// Only writes before the last flush reached the media.
    FlushedOnly,
    /// A seeded random subset of the unflushed writes.
    Subset(u64),
    /// Prefix, with the last unflushed write torn after this many bytes
    /// (new bytes before, old bytes after): half a block, or one sector.
    TornLast(usize),
}

const VARIANTS: [Variant; 6] = [
    Variant::Prefix,
    Variant::FlushedOnly,
    Variant::Subset(1),
    Variant::Subset(2),
    Variant::TornLast(BLOCK / 2),
    Variant::TornLast(512),
];

/// Variants applied to crashes during recovery (reordered subsets
/// included).
const RECOVERY_VARIANTS: [Variant; 4] = [
    Variant::Prefix,
    Variant::FlushedOnly,
    Variant::Subset(3),
    Variant::TornLast(BLOCK / 2),
];

/// Crash image after the first `k` events of `log`, applied to `base`.
fn crash_image(base: &Image, log: &[Ev], k: usize, var: Variant) -> Image {
    let mut img = base.clone();
    let last_flush = log[..k].iter().rposition(|e| matches!(e, Ev::F));
    let durable_end = last_flush.map_or(0, |i| i + 1);
    for e in &log[..durable_end] {
        if let Ev::W(b, d) = e {
            img.put_shared(*b, d);
        }
    }
    let pending: Vec<(u64, &Rc<[u8; BLOCK]>)> = log[durable_end..k]
        .iter()
        .filter_map(|e| match e {
            Ev::W(b, d) => Some((*b, d)),
            Ev::F => None,
        })
        .collect();
    match var {
        Variant::Prefix => {
            for (b, d) in &pending {
                img.put_shared(*b, d);
            }
        }
        Variant::FlushedOnly => {}
        Variant::Subset(seed) => {
            let mut r = Rng(0x1234_5678 ^ (seed << 32) ^ k as u64);
            for (b, d) in &pending {
                if r.below(2) == 0 {
                    img.put_shared(*b, d);
                }
            }
        }
        Variant::TornLast(cut) => {
            for (i, (b, d)) in pending.iter().enumerate() {
                if i + 1 == pending.len() {
                    let mut t = match img.blocks.get(b) {
                        Some(o) => **o,
                        None => [0u8; BLOCK],
                    };
                    t[..cut].copy_from_slice(&d[..cut]);
                    img.put(*b, &t);
                } else {
                    img.put_shared(*b, d);
                }
            }
        }
    }
    img
}

/// Visible state: name -> (is_dir, content) for the root and one level.
/// Visible state per path: (is_dir, content, sorted xattrs).
type State = BTreeMap<Vec<u8>, (bool, Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>)>;

fn xattrs_of<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut names = v.list_xattr(r).unwrap();
    names.sort();
    names
        .into_iter()
        .map(|n| {
            let val = v.get_xattr(r, &n).unwrap();
            (n, val)
        })
        .collect()
}

/// Visible state of every live subvolume (paths prefixed by the
/// subvolume's name; the origin has an empty name).
fn state<D: BlockDevice>(v: &mut Volume<D>) -> State {
    let orig = v.selected_subvol();
    let mut out = State::new();
    for sv in v.list_subvols().unwrap() {
        if sv.deleting {
            continue;
        }
        // Switching needs no open handles (`Op::Open`); the selected
        // subvolume is read in place.
        if sv.id != v.selected_subvol() {
            v.select_subvol(sv.id).unwrap();
        }
        for (path, val) in state_one(v) {
            let mut p = sv.name.clone();
            p.push(b':');
            p.extend_from_slice(&path);
            out.insert(p, val);
        }
    }
    if v.selected_subvol() != orig {
        v.select_subvol(orig).unwrap();
    }
    out
}

fn state_one<D: BlockDevice>(v: &mut Volume<D>) -> State {
    let mut out = State::new();
    let root = v.root().unwrap();
    let mut dirs = vec![(Vec::new(), root)];
    while let Some((prefix, d)) = dirs.pop() {
        let mut cookie = 0;
        loop {
            let ents = v.readdir(d, cookie, 64).unwrap();
            if ents.is_empty() {
                break;
            }
            for e in ents {
                cookie = e.next;
                let mut path = prefix.clone();
                path.push(b'/');
                path.extend_from_slice(&e.name);
                let r = v.lookup(d, &e.name).unwrap();
                let a = v.getattr(r).unwrap();
                let x = xattrs_of(v, r);
                if a.is_dir() {
                    dirs.push((path.clone(), r));
                    out.insert(path, (true, Vec::new(), x));
                } else {
                    let mut b = vec![0u8; a.size as usize];
                    let n = v.read_at(r, 0, &mut b).unwrap();
                    assert_eq!(n, b.len());
                    out.insert(path, (false, b, x));
                }
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
enum Op {
    Create(&'static str),
    Mkdir(&'static str),
    Write(&'static str, u64, usize, u8),
    Truncate(&'static str, u64),
    Unlink(&'static str),
    Rename(&'static str, &'static str),
    Rmdir(&'static str),
    Link(&'static str, &'static str),
    /// Commit the running batch (batched mode).
    Sync,
    /// RENAME_EXCHANGE of two paths.
    Exchange(&'static str, &'static str),
    /// set_xattr(path, name, value of `len` bytes of `byte`).
    SetX(&'static str, &'static str, usize, u8),
    /// remove_xattr(path, name).
    RemoveX(&'static str, &'static str),
    /// fallocate(path, mode, off, len).
    Falloc(&'static str, u32, u64, u64),
    /// snapshot(name, read_only) of the selected subvolume.
    Snapshot(&'static str, bool),
    /// select the subvolume with this name ("" = the origin, 256).
    Select(&'static str),
    /// delete the subvolume with this name.
    DeleteSnap(&'static str),
    /// enable LZ4 for a file (the harness formats with the LZ4 feature
    /// when a workload uses this op).
    Compress(&'static str),
    /// Open the file at a path and keep the handle in slot `n`.
    Open(u8, &'static str),
    /// Release the handle in slot `n` (the last release of an unlinked
    /// file reclaims it).
    Release(u8),
    /// write_at through the handle in slot `n` (works after unlink).
    WriteH(u8, u64, usize, u8),
    /// truncate through the handle in slot `n`.
    TruncH(u8, u64),
    /// No-op: the harness formats with the `INLINE_DATA` feature when a
    /// workload holds it, so small files are stored inline.
    InlineFs,
}

std::thread_local! {
    /// Open handles of the workload being recorded (`Op::Open`).
    static HANDLES: RefCell<BTreeMap<u8, InodeRef>> = const { RefCell::new(BTreeMap::new()) };
}

fn handle(n: u8) -> InodeRef {
    HANDLES.with(|h| *h.borrow().get(&n).expect("no handle in slot"))
}

fn subvol_by_name(v: &mut Volume<CrashDisk>, n: &str) -> u64 {
    if n.is_empty() {
        return FIRST_SUBVOL;
    }
    v.list_subvols()
        .unwrap()
        .into_iter()
        .find(|s| s.name == n.as_bytes())
        .unwrap()
        .id
}

/// Resolve "a" or "d/a" relative to root.
fn split(v: &mut Volume<CrashDisk>, p: &str) -> (InodeRef, Vec<u8>) {
    let root = v.root().unwrap();
    match p.split_once('/') {
        Some((d, n)) => (v.lookup(root, d.as_bytes()).unwrap(), n.as_bytes().to_vec()),
        None => (root, p.as_bytes().to_vec()),
    }
}

fn apply(v: &mut Volume<CrashDisk>, op: &Op) {
    match *op {
        Op::Sync => v.sync().unwrap(),
        Op::Open(n, p) => {
            let (d, nm) = split(v, p);
            let f = v.lookup(d, &nm).unwrap();
            v.open(f).unwrap();
            HANDLES.with(|h| h.borrow_mut().insert(n, f));
        }
        Op::Release(n) => {
            let f = handle(n);
            HANDLES.with(|h| h.borrow_mut().remove(&n));
            v.release(f).unwrap();
        }
        Op::WriteH(n, off, len, byte) => {
            v.write_at(handle(n), off, &vec![byte; len]).unwrap();
        }
        Op::TruncH(n, size) => v.truncate(handle(n), size).unwrap(),
        Op::SetX(p, n, len, byte) => {
            let (d, nm) = split(v, p);
            let f = if nm.is_empty() {
                d
            } else {
                v.lookup(d, &nm).unwrap()
            };
            v.set_xattr(f, n.as_bytes(), &vec![byte; len], 0).unwrap();
        }
        Op::RemoveX(p, n) => {
            let (d, nm) = split(v, p);
            let f = if nm.is_empty() {
                d
            } else {
                v.lookup(d, &nm).unwrap()
            };
            v.remove_xattr(f, n.as_bytes()).unwrap();
        }
        Op::InlineFs => {}
        Op::Compress(p) => {
            let (d, n) = split(v, p);
            let f = v.lookup(d, &n).unwrap();
            v.set_compression(f, true).unwrap();
        }
        Op::Snapshot(n, ro) => {
            v.snapshot(n.as_bytes(), ro).unwrap();
        }
        Op::Select(n) => {
            let id = subvol_by_name(v, n);
            v.select_subvol(id).unwrap();
        }
        Op::DeleteSnap(n) => {
            let id = subvol_by_name(v, n);
            v.delete_subvol(id).unwrap();
        }
        Op::Falloc(p, mode, off, len) => {
            let (d, n) = split(v, p);
            let f = v.lookup(d, &n).unwrap();
            v.fallocate(f, mode, off, len).unwrap();
        }
        Op::Exchange(a, b) => {
            let (da, na) = split(v, a);
            let (db, nb) = split(v, b);
            v.rename(da, &na, db, &nb, RENAME_EXCHANGE).unwrap();
        }
        Op::Create(p) => {
            let (d, n) = split(v, p);
            v.create(d, &n, 0o644).unwrap();
        }
        Op::Mkdir(p) => {
            let (d, n) = split(v, p);
            v.mkdir(d, &n, 0o755).unwrap();
        }
        Op::Write(p, off, len, byte) => {
            let (d, n) = split(v, p);
            let f = v.lookup(d, &n).unwrap();
            v.write_at(f, off, &vec![byte; len]).unwrap();
        }
        Op::Truncate(p, size) => {
            let (d, n) = split(v, p);
            let f = v.lookup(d, &n).unwrap();
            v.truncate(f, size).unwrap();
        }
        Op::Unlink(p) => {
            let (d, n) = split(v, p);
            v.unlink(d, &n).unwrap();
        }
        Op::Rename(a, b) => {
            let (da, na) = split(v, a);
            let (db, nb) = split(v, b);
            v.rename(da, &na, db, &nb, 0).unwrap();
        }
        Op::Rmdir(p) => {
            let (d, n) = split(v, p);
            v.rmdir(d, &n).unwrap();
        }
        Op::Link(a, b) => {
            let (da, na) = split(v, a);
            let f = v.lookup(da, &na).unwrap();
            let (db, nb) = split(v, b);
            v.link(f, db, &nb).unwrap();
        }
    }
}

struct Run {
    base: Image,
    log: Vec<Ev>,
    /// Log length when each op returned (its commits are durable).
    op_end: Vec<usize>,
    /// Model state before op 0 and after each op.
    states: Vec<State>,
}

fn record(blocks: u64, group: u32, setup: &[Op], ops: &[Op]) -> Run {
    record_mode(blocks, group, setup, ops, false)
}

/// Record a workload. In batched mode only `Op::Sync` makes changes
/// durable, so the model states (and op boundaries) are the sync points.
fn record_mode(blocks: u64, group: u32, setup: &[Op], ops: &[Op], batched: bool) -> Run {
    record_mode_with(blocks, group, setup, ops, batched, RECLAIM_ITEMS_PER_TXN)
}

fn record_mode_with(
    blocks: u64,
    group: u32,
    setup: &[Op],
    ops: &[Op],
    batched: bool,
    reclaim_items: usize,
) -> Run {
    HANDLES.with(|h| h.borrow_mut().clear());
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(blocks),
        log: log.clone(),
    };
    let has = |f: fn(&Op) -> bool| setup.iter().chain(ops.iter()).any(f);
    let mut features = 0;
    if has(|o| matches!(o, Op::Compress(_))) {
        features |= WITH_LZ4;
    }
    if has(|o| matches!(o, Op::InlineFs)) {
        features |= WITH_INLINE;
    }
    let mut v = Volume::format_features(dev, UUID, HKEY, (1000, 0), group, features).unwrap();
    v.set_reclaim_items_per_txn(reclaim_items).unwrap();
    for op in setup {
        apply(&mut v, op);
    }
    if batched {
        v.set_durability(Durability::Batched {
            max_dirty_nodes: usize::MAX,
        })
        .unwrap();
    }
    let base = v.store.dev.img.clone();
    log.borrow_mut().clear();
    let mut states = vec![state(&mut v)];
    let mut op_end = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        v.set_now((2000 + i as u64, 0)).unwrap();
        apply(&mut v, op);
        if batched && !matches!(op, Op::Sync) {
            assert!(log.borrow().is_empty() || v.store.in_txn());
            continue;
        }
        op_end.push(log.borrow().len());
        states.push(state(&mut v));
        let r = v.check();
        assert!(r.ok(), "uncrashed run, after {op:?}: {:#?}", r.problems);
    }
    let log = log.borrow().clone();
    Run {
        base,
        log,
        op_end,
        states,
    }
}

#[derive(Default, Debug)]
struct Stats {
    images: u64,
    recovery_images: u64,
    newer_state: u64,
    recovery_writes: u64,
}

/// What came out of a crash image: the model states that the recovered
/// volume equals, and what recovery wrote.
struct Outcome {
    img: Image,
    states: Vec<usize>,
    log: Vec<Ev>,
}

/// Crash images that were looked at, by `Image::sum`. Several crash points
/// and variants leave the same bytes on the device, for example all variants
/// right after a flush. What the engine makes of them is the same each time,
/// so it is worked out once per image; every case is still compared with the
/// states that its own crash point allows.
#[derive(Default)]
struct Seen(std::collections::HashMap<u64, Vec<Rc<Outcome>>>);

impl Seen {
    fn outcome(&mut self, img: Image, run: &Run, ctx: &str, reclaim_items: usize) -> Rc<Outcome> {
        let known = self.0.entry(img.sum()).or_default();
        if let Some(o) = known.iter().find(|o| o.img.same(&img)) {
            return Rc::clone(o);
        }
        let o = Rc::new(recover(img, run, ctx, reclaim_items));
        known.push(Rc::clone(&o));
        o
    }
}

/// Mount a crash image and check it.
fn recover(img: Image, run: &Run, ctx: &str, reclaim_items: usize) -> Outcome {
    // Every committed state is consistent as it stands, before any
    // recovery: a read-only mount runs none, as the CLI fsck and the boot
    // reader see it.
    let mut ro = Volume::mount(CrashDisk::from_image(img.clone()), true, (9000, 0))
        .unwrap_or_else(|e| panic!("{ctx}: read-only mount failed: {e:?}"));
    let r = ro.check();
    assert!(
        r.ok(),
        "{ctx}: fsck of the crash image (read-only): {:#?}",
        r.problems
    );
    drop(ro);
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: img.clone(),
        log: log.clone(),
    };
    let opts = MountOptions {
        reclaim_items_per_txn: reclaim_items,
        ..MountOptions::default()
    };
    let mut v = match Volume::mount_with(dev, false, (9000, 0), &opts) {
        Ok(v) => v,
        Err(e) => panic!("{ctx}: mount failed: {e:?}"),
    };
    let rec_log = log.borrow().clone();
    let r = v.check();
    assert!(r.ok(), "{ctx}: fsck after recovery: {:#?}", r.problems);
    let s = state(&mut v);
    let states = (0..run.states.len()).filter(|&i| s == run.states[i]);
    let states = states.collect();
    // The recovered volume stays usable.
    let root = v.root().unwrap();
    let f = v.create(root, b"post-crash", 0o644).unwrap();
    v.write_at(f, 0, b"ok").unwrap();
    let r = v.check();
    assert!(
        r.ok(),
        "{ctx}: fsck after post-crash write: {:#?}",
        r.problems
    );
    Outcome {
        img,
        states,
        log: rec_log,
    }
}

/// Check one case: a crash image, and what may be on it. `done` operations
/// had returned.
fn verify_with(o: &Outcome, run: &Run, done: usize, ctx: &str, stats: &mut Stats, nested: bool) {
    let ok_old = o.states.contains(&done);
    let ok_new = done + 1 < run.states.len() && o.states.contains(&(done + 1));
    assert!(
        ok_old || ok_new,
        "{ctx}: recovered state matches neither before nor after in-flight op {done}"
    );
    if ok_new && !ok_old {
        stats.newer_state += 1;
    }
    if nested {
        stats.recovery_images += 1;
    } else {
        stats.images += 1;
    }
}

fn sweep(name: &str, blocks: u64, group: u32, setup: &[Op], ops: &[Op]) -> Stats {
    sweep_run(name, record(blocks, group, setup, ops))
}

/// Crash events to sweep: all of them, or `NXFS_SWEEP_RANGE=lo:hi`
/// (inclusive lo, exclusive hi, clamped) to run a long sweep in bounded
/// batches; the union of the batches is the full sweep.
fn sweep_events(n: usize) -> core::ops::Range<usize> {
    let all = 0..n + 1;
    let Ok(r) = std::env::var("NXFS_SWEEP_RANGE") else {
        return all;
    };
    let mut it = r.split(':').map(|x| x.trim().parse::<usize>());
    match (it.next(), it.next()) {
        (Some(Ok(lo)), Some(Ok(hi))) => lo.min(n + 1)..hi.min(n + 1),
        _ => panic!("NXFS_SWEEP_RANGE must be lo:hi, got {r:?}"),
    }
}

fn sweep_run(name: &str, run: Run) -> Stats {
    sweep_run_with(name, run, RECLAIM_ITEMS_PER_TXN)
}

fn sweep_run_with(name: &str, run: Run, reclaim_items: usize) -> Stats {
    let mut stats = Stats::default();
    let mut seen = Seen::default();
    let events = sweep_events(run.log.len());
    let (lo, hi) = (events.start, events.end);
    for k in events {
        let done = run.op_end.iter().filter(|&&e| e <= k).count();
        for var in VARIANTS {
            let img = crash_image(&run.base, &run.log, k, var);
            let ctx = alloc::format!("{name}: event {k}/{} {var:?}", run.log.len());
            let out = seen.outcome(img.clone(), &run, &ctx, reclaim_items);
            verify_with(&out, &run, done, &ctx, &mut stats, false);
            let rec = &out.log;
            if rec.is_empty() {
                continue;
            }
            // Recovery wrote: crash it at every event and recover again.
            stats.recovery_writes += rec.len() as u64;
            for j in 0..rec.len() {
                for rv in RECOVERY_VARIANTS {
                    let img2 = crash_image(&img, rec, j, rv);
                    let ctx2 = alloc::format!("{ctx} / recovery event {j}/{} {rv:?}", rec.len());
                    let out2 = seen.outcome(img2, &run, &ctx2, reclaim_items);
                    verify_with(&out2, &run, done, &ctx2, &mut stats, true);
                }
            }
        }
    }
    std::println!(
        "{name}: {} events (swept {lo}..{hi}), {stats:?}, {} different images",
        run.log.len(),
        seen.0.values().map(Vec::len).sum::<usize>()
    );
    assert!(stats.images > 0 || lo >= hi);
    stats
}

#[test]
fn crash_sweep_create_write_truncate() {
    let ops = [
        Op::Create("a"),
        Op::Write("a", 0, 10_000, 1),
        Op::Write("a", 5_000, 20_000, 2),
        Op::Write("a", 100_000, 3, 3),
        Op::Truncate("a", 7_000),
        Op::Truncate("a", 50_000),
        Op::Mkdir("d"),
        Op::Create("d/b"),
        Op::Write("d/b", 0, 4096 * 3, 4),
    ];
    sweep("create_write_truncate", 2048, 512, &[], &ops);
}

#[test]
fn crash_sweep_unlink_rename_reclaim() {
    // A fragmented file whose reclamation needs several transactions, so
    // crashes land between reclamation commits and recovery has work.
    let mut setup = vec![
        Op::Create("big"),
        Op::Create("v"),
        Op::Write("v", 0, 9000, 7),
    ];
    for i in 0..(RECLAIM_ITEMS_PER_TXN as u64 * 2 + 5) {
        setup.push(Op::Write("big", i * 8192, 4096, (i % 200) as u8 + 1));
    }
    let ops = [
        Op::Link("v", "v2"),
        Op::Rename("big", "v"), // replaces v (v2 keeps it alive)
        Op::Unlink("v"),        // last link of the old big file: orphan + reclaim
        Op::Mkdir("d"),
        Op::Rename("v2", "d/x"),
        Op::Unlink("d/x"),
        Op::Rmdir("d"),
    ];
    let st = sweep("unlink_rename_reclaim", 4096, 1024, &setup, &ops);
    assert!(
        st.recovery_writes > 0,
        "sweep must exercise crashes during recovery"
    );
}

#[test]
fn crash_sweep_format_never_yields_a_bad_volume() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(2048),
        log: log.clone(),
    };
    Volume::format_with(dev, UUID, HKEY, (1000, 0), 512).unwrap();
    let log = log.borrow().clone();
    let base = Image::new(2048);
    let mut mounted = 0;
    for k in 0..=log.len() {
        for var in VARIANTS {
            let img = crash_image(&base, &log, k, var);
            let dev = CrashDisk {
                img,
                log: Rc::new(RefCell::new(Vec::new())),
            };
            match Volume::mount(dev, false, (2000, 0)) {
                Ok(mut v) => {
                    let r = v.check();
                    assert!(r.ok(), "format crash at {k} {var:?}: {:#?}", r.problems);
                    mounted += 1;
                }
                Err(NxfsError::Corrupted) | Err(NxfsError::Invalid) => {
                    // Incomplete format: no valid label/commit.
                    assert!(k < log.len(), "complete format must mount ({var:?})");
                }
                Err(e) => panic!("format crash at {k} {var:?}: {e:?}"),
            }
        }
    }
    assert!(mounted > 0);
}

const NAMES: [&str; 24] = [
    "m00", "m01", "m02", "m03", "m04", "m05", "m06", "m07", "m08", "m09", "m10", "m11", "m12",
    "m13", "m14", "m15", "m16", "m17", "m18", "m19", "m20", "m21", "m22", "m23",
];

/// Heavy (each crash image re-reads a 1,600-entry directory and runs fsck
/// twice). Run with:
/// `cargo test --release --features test-internals --lib crash_sweep_multilevel -- --ignored --nocapture`
#[test]
#[ignore = "heavy: run in release (see doc comment)"]
fn crash_sweep_multilevel_tree_split_and_merge() {
    // A directory large enough for a multi-level FS tree, so crashes land
    // inside leaf/internal splits, merges and root changes.
    let mut setup = vec![Op::Mkdir("d")];
    let many: Vec<&'static str> = (0..1600)
        .map(|i| {
            &*alloc::boxed::Box::leak(
                alloc::format!("d/file-with-a-longish-name-{i:04}").into_boxed_str(),
            )
        })
        .collect();
    for p in &many {
        setup.push(Op::Create(p));
    }
    let mut ops = Vec::new();
    for n in NAMES.iter().take(6) {
        ops.push(Op::Create(n));
    }
    // Remove a contiguous run of the large directory: leaf merges.
    for p in many.iter().take(60).step_by(8) {
        ops.push(Op::Unlink(p));
    }
    // Depth check on the uncrashed setup.
    {
        let log = Rc::new(RefCell::new(Vec::new()));
        let dev = CrashDisk {
            img: Image::new(8192),
            log,
        };
        let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), 1024).unwrap();
        for op in &setup {
            apply(&mut v, op);
        }
        let mut depth = 0;
        v.store
            .walk(super::format::FIRST_SUBVOL, &mut |_, n| {
                depth = depth.max(n.level);
                Ok(())
            })
            .unwrap();
        assert!(
            depth >= 2,
            "setup must build a multi-level tree (depth {depth})"
        );
    }
    sweep("multilevel_tree", 8192, 1024, &setup, &ops);
}

/// Re-formatting a populated volume, crashed at every
/// event, must never leave the old volume mountable with damaged data:
/// each image either refuses to mount, mounts the old volume fsck-clean
/// with its old contents, or mounts the new empty volume fsck-clean.
#[test]
fn crash_sweep_reformat_over_populated_volume() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(2048),
        log: log.clone(),
    };
    let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), 512).unwrap();
    apply(&mut v, &Op::Create("a"));
    apply(&mut v, &Op::Write("a", 0, 5000, 1));
    // Remount resets the allocation cursors, so the next file's data lands
    // in the low blocks a re-format overwrites first.
    let mut v = Volume::mount(v.into_dev(), false, (1500, 0)).unwrap();
    apply(&mut v, &Op::Create("b"));
    apply(&mut v, &Op::Write("b", 0, 4096 * 12, 2));
    let old_state = state(&mut v);
    let base = v.store.dev.img.clone();
    log.borrow_mut().clear();
    let dev = CrashDisk {
        img: base.clone(),
        log: log.clone(),
    };
    Volume::format_with(dev, [0x77; 16], HKEY, (3000, 0), 512).unwrap();
    let log = log.borrow().clone();
    let (mut old_ok, mut new_ok, mut refused) = (0, 0, 0);
    for k in 0..=log.len() {
        for var in VARIANTS {
            let img = crash_image(&base, &log, k, var);
            let dev = CrashDisk {
                img,
                log: Rc::new(RefCell::new(Vec::new())),
            };
            match Volume::mount(dev, false, (4000, 0)) {
                Ok(mut m) => {
                    let r = m.check();
                    assert!(r.ok(), "reformat crash at {k} {var:?}: {:#?}", r.problems);
                    let s = state(&mut m);
                    if m.store.label.volume_uuid == UUID {
                        assert_eq!(s, old_state, "old volume changed at {k} {var:?}");
                        old_ok += 1;
                    } else {
                        assert!(s.is_empty());
                        new_ok += 1;
                    }
                }
                Err(_) => refused += 1,
            }
        }
    }
    std::println!(
        "reformat: {} events, old volume intact {old_ok}, new volume {new_ok}, refused {refused}",
        log.len()
    );
    assert!(new_ok > 0);
}

/// A populated image and the blocks the fuzzer mutates.
pub(crate) struct FuzzBase {
    pub(crate) base: Image,
    nodes: Vec<u64>,
    node_info: Vec<super::format::TreePtr>,
    slots: Vec<u64>,
    labels: [u64; 3],
    uuid: [u8; 16],
    total: u64,
}

/// The fuzz base image: LZ4 volume with directories, links, a symlink,
/// xattrs (inline and extent), preallocation, a compressed file and a
/// diverged snapshot; with `spread`, also a 3 MiB file (and a second
/// snapshot) so data covers several block groups.
pub(crate) fn fuzz_base(blocks: u64, group: u32, spread: bool) -> FuzzBase {
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(blocks),
        log,
    };
    let mut v =
        Volume::format_features(dev, UUID, HKEY, (1000, 0), group, WITH_LZ4 | WITH_INLINE).unwrap();
    for op in [
        Op::Mkdir("d"),
        // A small file kept inline.
        Op::Create("i"),
        Op::Write("i", 0, 300, 5),
        Op::Create("d/x"),
        Op::Write("d/x", 0, 20_000, 1),
        Op::Create("a"),
        Op::Write("a", 4096, 9_000, 2),
        Op::Link("a", "d/a2"),
        Op::Create("b"),
        Op::Truncate("b", 70_000),
    ] {
        apply(&mut v, &op);
    }
    let r = v.root().unwrap();
    v.symlink(r, b"s", b"d/x").unwrap();
    v.set_xattr(r, b"user.root", &[7u8; 100], 0).unwrap();
    let fa = v.lookup(r, b"a").unwrap();
    v.set_xattr(fa, b"user.big", &[8u8; 9000], 0).unwrap();
    v.set_xattr(fa, b"user.small", b"s", 0).unwrap();
    let fbb = v.lookup(r, b"b").unwrap();
    v.fallocate(fbb, FALLOC_KEEP_SIZE, 0, 40 * 4096).unwrap();
    v.fallocate(fa, 0, 20 * 4096, 8 * 4096).unwrap();
    // A compressed file (whole and trimmed pieces).
    let zc = v.create(r, b"z", 0o644).unwrap();
    v.set_compression(zc, true).unwrap();
    v.write_at(zc, 0, &vec![3u8; 60_000]).unwrap();
    v.write_at(zc, 10_000, &[4u8; 5000]).unwrap();
    // A snapshot that then diverges: shared nodes and extents in the image.
    v.snapshot(b"fz", false).unwrap();
    v.write_at(fa, 0, &[6u8; 5000]).unwrap();
    if spread {
        // Data across several block groups (window tests).
        let big = v.create(r, b"big", 0o644).unwrap();
        v.write_at(big, 0, &vec![9u8; 3 << 20]).unwrap();
        let sv = v.snapshot(b"fz2", true);
        assert!(sv.is_ok());
        v.write_at(big, 1 << 20, &[1u8; 70_000]).unwrap();
    }
    let total = v.store.committed.total_blocks;
    let mut nodes = Vec::new();
    for t in super::fsck::tree_ids(&mut v.store).unwrap() {
        v.store
            .walk(t, &mut |b, _| {
                nodes.push(b);
                Ok(())
            })
            .unwrap();
    }
    let base = v.store.dev.img.clone();
    let uuid = v.store.label.volume_uuid;
    let node_info: Vec<super::format::TreePtr> = nodes
        .iter()
        .map(|&blk| {
            let d = base.blocks.get(&blk).expect("node block");
            let generation = super::format::get_u64(&d[..], 40);
            super::format::TreePtr::open(
                blk,
                generation,
                d[48],
                crate::format::registry::NODE_PLAIN,
            )
        })
        .collect();
    let slots: Vec<u64> = (0..RING_SLOTS_T)
        .flat_map(|i| super::format::slot_blocks(total, i))
        .collect();
    let labels = super::format::label_blocks(total);
    FuzzBase {
        base,
        nodes,
        node_info,
        slots,
        labels,
        uuid,
        total,
    }
}

/// One mutated copy of the base image: 1-4 bytes of a node (70 %), commit
/// slot (20 %) or label (10 %), CRC recomputed; half of the node mutations
/// are structure-aware (`mutate_items`). Returns the image and whether the
/// mutation was structure-aware.
pub(crate) fn mutate_once(fz: &FuzzBase, rng: &mut Rng) -> (Image, bool) {
    let mut img = fz.base.clone();
    let pick = rng.below(10);
    let (blk, kind) = if pick < 7 {
        (fz.nodes[rng.below(fz.nodes.len() as u64) as usize], 0)
    } else if pick < 9 {
        (fz.slots[rng.below(fz.slots.len() as u64) as usize], 1)
    } else {
        (fz.labels[rng.below(3) as usize], 2)
    };
    let mut b = match img.blocks.get(&blk) {
        Some(d) => **d,
        None => [0u8; BLOCK],
    };
    // Half of the node mutations are structure-aware: decode the
    // node, change whole items or child pointers, and re-encode it at its
    // own block and generation, so the node passes every decoder check and
    // the damage reaches the semantic layers.
    let structural = kind == 0
        && rng.below(2) == 0
        && mutate_items(&mut b, &fz.uuid, rng, &fz.node_info, fz.total);
    let n = if structural { 0 } else { 1 + rng.below(4) };
    for _ in 0..n {
        // Bias towards headers, item directories and small values.
        let pos = match rng.below(3) {
            0 => 8 + rng.below(120) as usize,
            1 => 96 + rng.below(600) as usize,
            _ => rng.below(BLOCK as u64 - 8) as usize + 8,
        };
        let pos = pos.min(BLOCK - 5);
        b[pos] = match rng.below(4) {
            0 => 0xff,
            1 => 0,
            2 => b[pos] ^ (1 << rng.below(8)),
            _ => rng.below(256) as u8,
        };
    }
    match kind {
        0 => {
            let c = crate::storage::crc32c(&b[8..]);
            b[4..8].copy_from_slice(&c.to_le_bytes());
        }
        _ => {
            let c = crate::storage::crc32c(&b[..BLOCK - 4]);
            b[BLOCK - 4..].copy_from_slice(&c.to_le_bytes());
        }
    }
    img.put(blk, &b);
    // One in eight stays as a write that got lost: its parent has another CRC.
    if rng.below(8) != 0 {
        super::relink::relink(&mut img, &fz.slots);
    }
    (img, structural)
}

/// Structure-aware image fuzzing: mutate
/// fields of valid nodes, commit slots and labels of a populated image
/// (recomputing CRCs so structural checks are reached), then mount it and
/// exercise it. Any outcome but a panic or a hang is acceptable; a mounted
/// image must also survive fsck, a full read and a write.
#[test]
fn fuzz_mutated_images_never_panic() {
    let fz = fuzz_base(2048, 512, false);
    // NXFS_FUZZ_ITERS raises the count for long hunts (release mode);
    // NXFS_FUZZ_SEED changes the seed.
    let iters: u32 = std::env::var("NXFS_FUZZ_ITERS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(3000);
    let seed: u64 = std::env::var("NXFS_FUZZ_SEED")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0x00f0_0d5e_ed00);
    let mut rng = Rng(seed | 1);
    let (mut mounted, mut refused, mut structured) = (0u32, 0u32, 0u32);
    let (mut repaired, mut clean_after, mut unrepaired) = (0u32, 0u32, 0u32);
    let trace = std::env::var("NXFS_FUZZ_TRACE").is_ok();
    for iter in 0..iters {
        if trace {
            std::eprintln!("fuzz iter {iter}");
        }
        let (img, structural) = mutate_once(&fz, &mut rng);
        structured += u32::from(structural);
        let dev = CrashDisk {
            img,
            log: Rc::new(RefCell::new(Vec::new())),
        };
        let rw = iter % 2 == 0;
        let Ok(mut m) = Volume::mount(dev, !rw, (5000, 0)) else {
            refused += 1;
            continue;
        };
        mounted += 1;
        let ph = |p: &str| {
            if trace {
                std::eprintln!("  phase {p}");
            }
        };
        ph("check");
        let _ = m.check();
        ph("exercise");
        exercise(&mut m);
        ph("writes");
        if rw && let Ok(root) = m.root() {
            if let Ok(f) = m.create(root, b"fuzz-new", 0o644) {
                let _ = m.write_at(f, 0, &[9u8; 10_000]);
            }
            let _ = m.unlink(root, b"a");
            let _ = m.rename(root, b"b", root, b"bb", 0);
            let _ = m.check();
        }
        // Repair on every fourth read-write image: it may refuse or
        // fail, but must not panic, and a successful repair is re-checked.
        if rw && iter % 4 == 0 {
            let opts = RepairOptions {
                raise_refcounts: rng.below(2) == 0,
                trust_data: rng.below(2) == 0,
                salvage: false,
                drop_tree: None,
            };
            ph("oracle");
            let free_before = m.in_use_but_free().unwrap_or_default();
            // Blocks already cross-linked (node and mapping) before repair
            // are exempt: the node block follows its tree.
            let cross = m.cross_linked().unwrap_or_default();
            ph("repair");
            if let Ok(log) = m.repair(opts) {
                ph("after repair");
                repaired += 1;
                // Safety: a repair never leaves a block in use (live node,
                // file or xattr mapping) in a free-space run, so nothing can
                // reallocate it. If it refused the rebuild (overlapping
                // extents), it at least adds no such block.
                let rebuilt = !log.refused.iter().any(|r| r.contains("not rebuilt"));
                if let Ok(free_after) = m.in_use_but_free() {
                    let free_after: Vec<(u64, u64)> = free_after
                        .into_iter()
                        .filter(|r| !covered_by(core::slice::from_ref(r), &cross))
                        .collect();
                    assert!(
                        if rebuilt {
                            free_after.is_empty()
                        } else {
                            covered_by(&free_after, &free_before)
                        },
                        "iter {iter} (seed {seed:#x}): blocks in use are free after repair: {free_after:?}\n log {:?}\n refused {:?}\n after {:?}",
                        log.actions,
                        log.refused,
                        log.after.problems
                    );
                }
                // Once it reports a clean volume, a second repair keeps it
                // clean.
                if log.after.ok() {
                    clean_after += 1;
                    let l2 = m.repair(opts).expect("second repair");
                    assert!(
                        l2.after.ok(),
                        "iter {iter} (seed {seed:#x}): second repair not clean: {:?}",
                        l2.after.problems
                    );
                } else {
                    unrepaired += 1;
                }
                let _ = m.check();
                exercise(&mut m);
            }
        }
    }
    std::println!(
        "fuzz: {iters} mutated images (seed {seed:#x}), mounted {mounted}, refused {refused}, \
         structure-aware {structured}, repairs completed {repaired} (clean after {clean_after}, findings that repair does not promise to correct {unrepaired})"
    );
    assert!(mounted > 0 && refused > 0 && structured > 0);
}

const RING_SLOTS_T: u64 = super::format::RING_SLOTS;

/// One random operation on a possibly damaged volume. Errors are fine;
/// only a panic or a hang is not.
fn random_op<D: BlockDevice>(v: &mut Volume<D>, rng: &mut Rng) -> alloc::string::String {
    const NAMES: [&[u8]; 6] = [b"a", b"b", b"d", b"n1", b"n2", b"x"];
    let Ok(root) = v.root() else {
        return "no root".into();
    };
    let name = NAMES[rng.below(NAMES.len() as u64) as usize];
    let other = NAMES[rng.below(NAMES.len() as u64) as usize];
    // A directory to work in: the root or one of its subdirectories.
    let dir = match v.lookup(root, b"d") {
        Ok(d) if rng.below(3) == 0 && v.getattr(d).is_ok_and(|a| a.is_dir()) => d,
        _ => root,
    };
    let target = v.lookup(dir, name);
    let len = [1usize, 100, 4096, 9000, 70_000][rng.below(5) as usize];
    let off = [0u64, 1, 4095, 4096 * 7, 1 << 20][rng.below(5) as usize];
    let kind = rng.below(14);
    let what = alloc::format!(
        "kind {kind} in {} name {:?} other {:?} off {off} len {len}",
        if dir == root { "/" } else { "d" },
        core::str::from_utf8(name),
        core::str::from_utf8(other)
    );
    match kind {
        0 => drop(v.create(dir, name, 0o644)),
        1 => drop(v.mkdir(dir, name, 0o755)),
        2 => {
            if let Ok(f) = target {
                let _ = v.write_at(f, off, &vec![rng.below(256) as u8; len]);
            }
        }
        3 => {
            if let Ok(f) = target {
                let _ = v.truncate(f, off + len as u64 / 2);
            }
        }
        4 => drop(v.unlink(dir, name)),
        5 => drop(v.rmdir(dir, name)),
        6 => drop(v.rename(dir, name, root, other, 0)),
        7 => drop(v.rename(dir, name, root, other, RENAME_EXCHANGE)),
        8 => {
            if let Ok(f) = target {
                let _ = v.link(f, root, other);
            }
        }
        9 => {
            if let Ok(f) = target {
                let _ = v.set_xattr(f, b"user.f", &vec![7u8; len], 0);
            }
        }
        10 => {
            if let Ok(f) = target {
                let _ = v.fallocate(f, 0, off, len as u64);
            }
        }
        11 => {
            if let Ok(f) = target {
                let mut b = vec![0u8; len];
                let _ = v.read_at(f, off, &mut b);
                let _ = v.remove_xattr(f, b"user.f");
            }
        }
        12 => drop(v.snapshot(name, rng.below(2) == 0)),
        _ => drop(v.sync()),
    }
    what
}

/// Operation sequences on damaged images. Each image is a
/// mutated fuzz base (as above), mounted read-write; a random sequence of
/// operations runs on it, with a remount in the middle. Nothing may panic.
/// When fsck finds the mounted image clean, every later fsck must find it
/// clean too: operations must not turn damage that fsck accepts into
/// damage it reports.
#[test]
fn fuzz_op_sequences_on_mutated_images() {
    let fz = fuzz_base(2048, 512, false);
    let iters: u32 = std::env::var("NXFS_FUZZ_OPS_ITERS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(400);
    let seed: u64 = std::env::var("NXFS_FUZZ_SEED")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0x0005_eed0_f0d5);
    let mut rng = Rng(seed | 1);
    let (mut mounted, mut stayed_clean) = (0u32, 0u32);
    let trace = std::env::var("NXFS_FUZZ_TRACE").is_ok();
    for iter in 0..iters {
        let (img, _) = mutate_once(&fz, &mut rng);
        let dev = CrashDisk {
            img,
            log: Rc::new(RefCell::new(Vec::new())),
        };
        let Ok(mut m) = Volume::mount(dev, false, (5000, 0)) else {
            continue;
        };
        mounted += 1;
        let clean = m.check().ok();
        let ops = 10 + rng.below(20);
        for k in 0..ops {
            let what = random_op(&mut m, &mut rng);
            if trace {
                std::eprintln!("iter {iter} op {k}: {what}");
            }
            if clean {
                let r = m.check();
                assert!(
                    r.ok(),
                    "iter {iter} (seed {seed:#x}), op {k}: a clean image turned unclean: {:#?}",
                    r.problems
                );
            }
            if k == ops / 2 {
                let Ok(dev) = m.unmount() else { break };
                match Volume::mount(dev, false, (6000, 0)) {
                    Ok(n) => m = n,
                    Err(e) => {
                        assert!(
                            !clean,
                            "iter {iter}: a clean image failed to remount: {e:?}"
                        );
                        break;
                    }
                }
            }
        }
        stayed_clean += u32::from(clean);
    }
    std::println!(
        "op sequences on mutated images: {iters} images, {mounted} mounted, {stayed_clean} clean throughout"
    );
    assert!(mounted > iters / 4);
}

/// Whether every range of `a` lies inside the union of `b` (range
/// arithmetic, never per block: fuzzed lengths can be huge).
fn covered_by(a: &[(u64, u64)], b: &[(u64, u64)]) -> bool {
    let mut set = super::store::RangeSet::default();
    for &(s, l) in b {
        set.insert(s, l);
    }
    a.iter().all(|&(s, l)| {
        let e = s.saturating_add(l);
        matches!(set.first_overlap(s, e), Some((x, y)) if x <= s && y >= e)
    })
}

/// Structure-aware node mutation (fuzzing helper): decode `b` against its
/// own header, apply one whole-item or pointer change, and re-encode it.
/// Returns false if nothing was changed (the caller then flips bytes).
pub(crate) fn mutate_items(
    b: &mut [u8; BLOCK],
    uuid: &[u8; 16],
    rng: &mut Rng,
    nodes: &[super::format::TreePtr],
    total: u64,
) -> bool {
    use super::format::{Key, TreePtr, get_u64};
    use super::node::{Body, Expect, Node};
    let dec_key = |r: &[u8]| Key::decode(r).ok();
    let Some(low) = dec_key(&b[56..73]) else {
        return false;
    };
    let high = if b[73..90].iter().all(|&x| x == 0xff) {
        None
    } else {
        match dec_key(&b[73..90]) {
            Some(h) => Some(h),
            None => return false,
        }
    };
    let (block, generation) = (get_u64(&b[..], 24), get_u64(&b[..], 40));
    let p = TreePtr {
        crc: super::format::get_u32(&b[..], 4),
        ..TreePtr::open(block, generation, b[48], super::format::NODE_PLAIN)
    };
    let exp = Expect::child(get_u64(&b[..], 32), p, low, high);
    let Ok(mut n) = Node::decode(b, uuid, &exp) else {
        return false;
    };
    let in_range = |k: &Key| *k >= low && high.is_none_or(|h| *k < h) && *k != Key::MAX;
    match &mut n.body {
        Body::Leaf(items) => {
            if items.is_empty() {
                return false;
            }
            let i = rng.below(items.len() as u64) as usize;
            match rng.below(6) {
                // Drop an item (missing inode, entry, extent, checksum...).
                0 => {
                    items.remove(i);
                }
                // Give an item another item's value.
                1 => {
                    let j = rng.below(items.len() as u64) as usize;
                    items[i].1 = items[j].1.clone();
                }
                // Truncate or extend a value.
                2 => {
                    let v = &mut items[i].1;
                    if rng.below(2) == 0 && !v.is_empty() {
                        let l = rng.below(v.len() as u64) as usize;
                        v.truncate(l);
                    } else {
                        let extra = 1 + rng.below(16) as usize;
                        v.extend(core::iter::repeat_n(0xa5, extra));
                    }
                }
                // Overwrite one 8-byte field of a value with a boundary
                // number (block address, length, count, inode).
                3 => {
                    let v = &mut items[i].1;
                    if v.len() < 8 {
                        return false;
                    }
                    let at = rng.below((v.len() - 7) as u64) as usize;
                    let x: u64 = match rng.below(5) {
                        0 => 0,
                        1 => u64::MAX,
                        2 => total,
                        3 => nodes[rng.below(nodes.len() as u64) as usize].block,
                        _ => rng.below(total),
                    };
                    v[at..at + 8].copy_from_slice(&x.to_le_bytes());
                }
                // Move an item to another key (type or offset), keeping the
                // directory sorted and the fences valid.
                4 => {
                    let (mut k, d) = items.remove(i);
                    match rng.below(3) {
                        0 => k.objectid = k.objectid.wrapping_add(1 + rng.below(3)),
                        1 => k.ty = (1 + rng.below(24)) as u8,
                        _ => k.offset = k.offset.wrapping_add(1 + rng.below(4096)),
                    }
                    if !in_range(&k) || items.iter().any(|(x, _)| *x == k) {
                        return false;
                    }
                    let at = items.partition_point(|(x, _)| *x < k);
                    items.insert(at, (k, d));
                }
                // Duplicate an item under the next free offset.
                _ => {
                    let (mut k, d) = items[i].clone();
                    k.offset = k.offset.wrapping_add(1);
                    if !in_range(&k) || items.iter().any(|(x, _)| *x == k) {
                        return false;
                    }
                    let at = items.partition_point(|(x, _)| *x < k);
                    items.insert(at, (k, d));
                }
            }
        }
        Body::Internal(items) => {
            let i = rng.below(items.len() as u64) as usize;
            let lvl = items[i].1.level;
            match rng.below(4) {
                // Point at another valid node of the same level (wrong
                // fences or tree; a cross-link or a cycle).
                0 => {
                    let same: Vec<&TreePtr> = nodes
                        .iter()
                        .filter(|p| p.level == lvl && p.generation <= generation)
                        .collect();
                    if same.is_empty() {
                        return false;
                    }
                    items[i].1 = *same[rng.below(same.len() as u64) as usize];
                }
                // Point at an arbitrary block (data, free, out of range).
                1 => {
                    items[i].1.block = match rng.below(3) {
                        0 => rng.below(total),
                        1 => total + rng.below(16),
                        _ => block,
                    };
                }
                // Swap two children.
                2 => {
                    if items.len() < 2 {
                        return false;
                    }
                    let j = (i + 1) % items.len();
                    let (a, c) = (items[i].1, items[j].1);
                    items[i].1 = c;
                    items[j].1 = a;
                }
                // Drop a child (its key range is absorbed by its left
                // neighbour; the first entry must keep the low fence).
                _ => {
                    if items.len() < 2 || i == 0 {
                        return false;
                    }
                    items.remove(i);
                }
            }
        }
    }
    match n.encode(uuid, block, generation) {
        Ok(e) => {
            *b = e;
            true
        }
        Err(_) => false,
    }
}

/// Read everything reachable, ignoring errors (fuzzing helper).
pub(crate) fn exercise<D: BlockDevice>(v: &mut Volume<D>) {
    let Ok(root) = v.root() else { return };
    let mut dirs = vec![root];
    let mut steps = 0;
    while let Some(d) = dirs.pop() {
        steps += 1;
        if steps > 64 {
            return;
        }
        let Ok(ents) = v.readdir(d, 0, 256) else {
            continue;
        };
        for e in ents {
            let Ok(r) = v.lookup(d, &e.name) else {
                continue;
            };
            let Ok(a) = v.getattr(r) else { continue };
            if let Ok(names) = v.list_xattr(r) {
                for n in names.iter().take(16) {
                    let _ = v.get_xattr(r, n);
                }
            }
            if a.is_dir() {
                dirs.push(r);
            } else if a.mode & S_IFMT == S_IFLNK {
                let _ = v.readlink(r);
            } else {
                let mut b = vec![0u8; (a.size as usize).min(1 << 20)];
                let _ = v.read_at(r, 0, &mut b);
            }
        }
    }
}

/// G5 batched durability: a crash at any event recovers to the state at a
/// sync boundary (the last durable batch or the one being committed), never
/// to a state inside a batch.
#[test]
fn crash_sweep_batched_durability() {
    let ops = [
        Op::Create("a"),
        Op::Write("a", 0, 9000, 1),
        Op::Mkdir("d"),
        Op::Sync,
        Op::Create("d/b"),
        Op::Write("d/b", 0, 4096 * 3, 2),
        Op::Rename("a", "d/a"),
        Op::Truncate("d/b", 100),
        Op::Sync,
        Op::Unlink("d/a"),
        Op::Write("d/b", 50, 20_000, 3),
        Op::Sync,
    ];
    let st = sweep_run("batched", record_mode(2048, 512, &[], &ops, true));
    assert!(st.images > 0);
}

#[test]
fn crash_sweep_packed_orphan_reclaim() {
    const SMALL: [&str; 12] = [
        "f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11",
    ];
    let mut setup = Vec::new();
    for (idx, name) in SMALL[..6].iter().enumerate() {
        setup.push(Op::Create(name));
        setup.push(Op::Write(name, 0, 4096, idx as u8 + 1));
    }
    setup.push(Op::Create("big"));
    for i in 0..(RECLAIM_ITEMS_PER_TXN as u64 + 10) {
        setup.push(Op::Write("big", i * 8192, 4096, (i % 200) as u8 + 1));
    }
    for (idx, name) in SMALL[6..].iter().enumerate() {
        setup.push(Op::Create(name));
        setup.push(Op::Write(name, 0, 4096, idx as u8 + 20));
    }
    setup.push(Op::Sync);

    let mut ops = Vec::new();
    for name in &SMALL[..6] {
        ops.push(Op::Unlink(name));
    }
    ops.push(Op::Unlink("big"));
    for name in &SMALL[6..] {
        ops.push(Op::Unlink(name));
    }
    ops.push(Op::Sync);

    let st = sweep_run(
        "packed_orphan_reclaim",
        record_mode(4096, 1024, &setup, &ops, true),
    );
    assert!(
        st.recovery_writes > 0,
        "sweep must exercise crashes during recovery"
    );
    assert!(st.images > 0);
}

#[test]
fn crash_sweep_packed_orphan_reclaim_n8() {
    const N: usize = 8;
    const SMALL: [&str; 4] = ["f0", "f1", "f2", "f3"];
    let mut setup = Vec::new();
    for (idx, name) in SMALL[..2].iter().enumerate() {
        setup.push(Op::Create(name));
        setup.push(Op::Write(name, 0, 4096, idx as u8 + 1));
    }
    setup.push(Op::Create("big"));
    for i in 0..(N as u64 + 2) {
        setup.push(Op::Write("big", i * 8192, 4096, (i % 200) as u8 + 1));
    }
    for (idx, name) in SMALL[2..].iter().enumerate() {
        setup.push(Op::Create(name));
        setup.push(Op::Write(name, 0, 4096, idx as u8 + 20));
    }
    setup.push(Op::Sync);

    let mut ops = Vec::new();
    for name in &SMALL[..2] {
        ops.push(Op::Unlink(name));
    }
    ops.push(Op::Unlink("big"));
    for name in &SMALL[2..] {
        ops.push(Op::Unlink(name));
    }
    ops.push(Op::Sync);

    let st = sweep_run_with(
        "packed_orphan_reclaim_n8",
        record_mode_with(4096, 1024, &setup, &ops, true, N),
        N,
    );
    assert!(
        st.recovery_writes > 0,
        "sweep must exercise crashes during recovery"
    );
    assert!(st.images > 0);
}

/// G7b tail marker under crashes: bounded shrink of a fragmented file,
/// reclamation batches (crashed during recovery too), growth over a
/// pending tail, unlink with a pending tail.
#[test]
fn crash_sweep_truncate_tail_marker() {
    let mut setup = vec![Op::Create("big")];
    for i in 0..(RECLAIM_ITEMS_PER_TXN as u64 * 2 + 20) {
        setup.push(Op::Write("big", i * 8192, 4096, (i % 200) as u8 + 1));
    }
    let ops = [
        Op::Truncate("big", 3 * 4096 + 11),
        Op::Truncate("big", 400 * 4096),
        Op::Write("big", 500 * 4096 + 5, 9000, 9),
        Op::Truncate("big", 4096),
        Op::Unlink("big"),
    ];
    let st = sweep("truncate_tail_marker", 8192, 1024, &setup, &ops);
    assert!(st.recovery_writes > 0);
}

/// Unlink of open files under crashes. An unlinked file
/// stays readable and writable through its handle as an orphan; the last
/// release reclaims it, freeing its extents. A crash
/// anywhere, including while the orphan is held open, must recover to the
/// state before or after the operation, with the orphan reclaimed at mount.
#[test]
fn crash_sweep_unlink_open_files() {
    let mut setup = vec![
        Op::Create("big"),
        Op::Create("t"),
        Op::Write("t", 0, 6000, 3),
        Op::Create("r"),
        Op::Write("r", 0, 5000, 4),
    ];
    // A few separate extents: reclamation has work, and crashes during
    // the mount-time reclamation of the orphan are swept too.
    for i in 0..6u64 {
        setup.push(Op::Write("big", i * 8192, 4096, (i % 200) as u8 + 1));
    }
    let ops = [
        Op::Open(0, "big"),
        Op::Open(1, "big"),
        Op::Unlink("big"), // orphan, held open twice
        Op::WriteH(0, 3 * 4096, 9000, 9),
        Op::Release(0), // still open through slot 1
        Op::Open(2, "t"),
        Op::Rename("r", "t"), // replaces t while it is open
        Op::TruncH(2, 100),
        Op::Release(1), // last handle: reclaims the big orphan
        Op::Release(2), // reclaims the replaced t
    ];
    let st = sweep("unlink_open_files", 4096, 1024, &setup, &ops);
    assert!(
        st.recovery_writes > 0,
        "crashes must land while orphans wait for reclamation"
    );
}

/// G4 RENAME_EXCHANGE under crashes, including file/directory swaps across
/// directories (".." link moves) and hard links.
#[test]
fn crash_sweep_rename_exchange() {
    let setup = [
        Op::Mkdir("d"),
        Op::Mkdir("e"),
        Op::Create("a"),
        Op::Write("a", 0, 5000, 1),
        Op::Create("d/b"),
        Op::Write("d/b", 0, 300, 2),
        Op::Mkdir("e/sub"),
    ];
    let ops = [
        Op::Exchange("a", "d/b"),
        Op::Exchange("d/b", "e/sub"),
        Op::Link("a", "e/a2"),
        Op::Exchange("e/a2", "d/b"),
        Op::Exchange("d", "e"),
    ];
    sweep("rename_exchange", 2048, 512, &setup, &ops);
}

/// A rename, overwrite or exchange inside one
/// directory reuses the entry's dir index within the same transaction.
/// Crash at every write of each op (between the old index's removal and
/// its re-insertion included), then mount, fsck and compare with the model.
#[test]
fn crash_sweep_same_dir_rename_keeps_index() {
    let setup = [
        Op::Mkdir("d"),
        Op::Create("d/a"),
        Op::Write("d/a", 0, 3000, 1),
        Op::Create("d/b"),
        Op::Write("d/b", 0, 200, 2),
        Op::Create("d/c"),
        Op::Mkdir("d/sub"),
    ];
    let ops = [
        Op::Rename("d/a", "d/a2"),    // plain same-directory rename
        Op::Rename("d/b", "d/a2"),    // same-directory overwrite (old a2 freed)
        Op::Exchange("d/c", "d/sub"), // same-directory file/directory exchange
        Op::Rename("d/c", "d/c2"),    // the exchanged directory, renamed in place
        Op::Exchange("d/a2", "d/sub"),
    ];
    sweep("same_dir_rename_keeps_index", 2048, 512, &setup, &ops);
}

/// Xattrs under crashes: inline and extent values, replace (old
/// blocks freed in the same commit), remove, and unlink of a file whose
/// xattrs hold extents (reclamation, crashed during recovery too).
#[test]
fn crash_sweep_xattrs() {
    let setup = [Op::Create("a"), Op::Write("a", 0, 3000, 1), Op::Mkdir("d")];
    let ops = [
        Op::SetX("a", "user.small", 100, 1),
        Op::SetX("a", "user.big", 50_000, 2),
        Op::SetX("a", "user.big", 9_000, 3),
        Op::SetX("d", "trusted.dir", 2_000, 4),
        Op::RemoveX("a", "user.small"),
        Op::SetX("a", "user.big", 10, 5),
        Op::SetX("a", "user.big2", 70_000, 6),
        Op::Unlink("a"),
    ];
    let st = sweep("xattrs", 2048, 512, &setup, &ops);
    assert!(st.recovery_writes > 0);
}

/// Preallocation under crashes: allocate, in-place conversion by
/// writes (whole and partial blocks), punch hole, zero range, KEEP_SIZE past
/// EOF, growth over preallocation, shrink freeing it.
#[test]
fn crash_sweep_preallocation() {
    const B: u64 = 4096;
    let setup = [Op::Create("p"), Op::Write("p", 0, 3 * 4096, 1)];
    let ops = [
        Op::Falloc("p", 0, 0, 20 * B),
        Op::Write("p", 5 * B + 10, 9000, 2),
        Op::Write("p", 12 * B, 4 * 4096, 3),
        Op::Falloc("p", FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 2 * B + 7, 4 * B),
        Op::Falloc("p", FALLOC_ZERO_RANGE, 10 * B + 1, 5 * B),
        Op::Falloc("p", FALLOC_KEEP_SIZE, 18 * B, 30 * B),
        Op::Truncate("p", 40 * B),
        Op::Write("p", 45 * B, 100, 4),
        Op::Truncate("p", B + 5),
    ];
    sweep("preallocation", 2048, 512, &setup, &ops);
}

/// Snapshots under crashes: snapshot creation, CoW of shared nodes
/// and extents from both sides, a read-only snapshot, and deletion (drop
/// batches crashed during recovery too). The model covers every subvolume.
#[test]
fn crash_sweep_snapshots() {
    let mut setup = vec![
        Op::Mkdir("d"),
        Op::Create("a"),
        Op::Write("a", 0, 20_000, 1),
    ];
    for i in 0..40 {
        let n: &'static str = alloc::boxed::Box::leak(
            alloc::format!("d/entry-with-a-long-name-{i:03}").into_boxed_str(),
        );
        setup.push(Op::Create(n));
    }
    setup.push(Op::SetX("a", "user.v", 9000, 2));
    let ops = [
        Op::Snapshot("s1", false),
        Op::Write("a", 4096, 8192, 3),
        Op::Unlink("d/entry-with-a-long-name-005"),
        Op::Select("s1"),
        Op::Write("a", 0, 100, 4),
        Op::Create("d/new-in-s1"),
        Op::Select(""),
        Op::Snapshot("ro", true),
        Op::Truncate("a", 3000),
        Op::DeleteSnap("s1"),
    ];
    let st = sweep("snapshots", 4096, 1024, &setup, &ops);
    assert!(st.recovery_writes > 0);
}

/// LZ4 under crashes: compressed writes, partial overwrites (pieces
/// via extent_offset), truncate into a compressed piece, a snapshot sharing
/// compressed extents, and unlink (bookend free with the last reference).
#[test]
fn crash_sweep_lz4() {
    let setup = [Op::Create("c"), Op::Compress("c")];
    let ops = [
        Op::Write("c", 0, 100_000, 7),
        Op::Write("c", 20_000, 9_000, 8),
        Op::Truncate("c", 45_000),
        Op::Snapshot("z", true),
        Op::Write("c", 0, 30_000, 9),
        Op::Unlink("c"),
    ];
    sweep("lz4", 2048, 512, &setup, &ops);
}

/// Inline small files under crashes: create inline, overwrite and extend
/// inline, grow past the inline limit (data moves to a block), shrink
/// back, a snapshot sharing an inline item, truncate of inline data, and
/// unlink.
#[test]
fn crash_sweep_inline_small_files() {
    let setup = [Op::InlineFs, Op::Create("i")];
    let ops = [
        Op::Write("i", 0, 700, 1),
        Op::Write("i", 300, 1_000, 2),
        Op::Snapshot("z", true),
        Op::Truncate("i", 200),
        Op::Write("i", 1_500, 3_000, 3),
        Op::Truncate("i", 100),
        Op::Create("j"),
        Op::Write("j", 0, 50, 4),
        Op::Truncate("j", 1_900),
        Op::Unlink("j"),
    ];
    sweep("inline", 2048, 512, &setup, &ops);
}

fn model_crash_campaign(seed: u64, steps: usize, cuts: usize) -> Stats {
    use super::model_ops::{apply, execute, generate, matches_model, setup_model};

    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(65_536),
        log: log.clone(),
    };
    let mut v = Volume::format_features(dev, UUID, HKEY, (1000, 0), 1024, WITH_INLINE).unwrap();
    let mut model = setup_model(&mut v);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v.sync().unwrap();
    let base = v.store.dev.img.clone();
    log.borrow_mut().clear();

    let mut models = vec![model.clone()];
    let mut sync_points = vec![(0, 0)];
    let mut rng = Rng(seed | 1);
    for step in 0..steps {
        let op = generate(&model, &mut rng, step);
        let invalid = matches!(op, super::model_ops::Op::Invalid(_));
        let result = execute(&mut v, &op);
        if invalid {
            assert!(
                result.is_err(),
                "seed {seed:#x} step {step}: invalid op succeeded"
            );
        } else {
            let effect = result.unwrap_or_else(|e| {
                panic!("seed {seed:#x} step {step}: valid model op failed: {e:?}")
            });
            apply(&mut model, &op, effect);
        }
        models.push(model.clone());
        if step % 17 == 16 {
            v.sync().unwrap();
            sync_points.push((log.borrow().len(), models.len() - 1));
        }
    }
    v.sync().unwrap();
    sync_points.push((log.borrow().len(), models.len() - 1));
    let events = log.borrow().clone();
    let write_events: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| matches!(event, Ev::W(_, _)).then_some(i + 1))
        .collect();
    assert!(!write_events.is_empty(), "model workload wrote no blocks");

    let mut cut_rng = Rng(seed ^ 0xD1B5_4A32_D192_ED03);
    let variants = [
        Variant::FlushedOnly,
        Variant::Subset(seed),
        Variant::TornLast(BLOCK / 2),
    ];
    let mut stats = Stats::default();
    for cut_no in 0..cuts.min(write_events.len()) {
        let event_index = if cuts >= write_events.len() {
            write_events[cut_no]
        } else {
            write_events[cut_rng.below(write_events.len() as u64) as usize]
        };
        let last_call = sync_points
            .iter()
            .filter_map(|&(event, state)| (event <= event_index).then_some(state))
            .next_back()
            .unwrap_or(0);
        let next_sync = sync_points
            .iter()
            .find_map(|&(event, state)| (event >= event_index).then_some(state))
            .unwrap_or(models.len() - 1);
        for variant in variants {
            let img = crash_image(&base, &events, event_index, variant);
            let ctx = alloc::format!(
                "model seed {seed:#x} event {event_index}/{} {variant:?}",
                events.len()
            );
            let mut ro = Volume::mount(
                CrashDisk {
                    img: img.clone(),
                    log: Rc::new(RefCell::new(Vec::new())),
                },
                true,
                (9000, 0),
            )
            .unwrap_or_else(|e| panic!("{ctx}: read-only mount failed: {e:?}"));
            let report = ro.check();
            assert!(report.ok(), "{ctx}: read-only fsck: {:#?}", report.problems);
            assert!(
                models[last_call..=next_sync]
                    .iter()
                    .any(|m| matches_model(&mut ro, m)),
                "{ctx}: read-only state is not a permitted call-boundary model"
            );
            drop(ro);

            let recovery_log = Rc::new(RefCell::new(Vec::new()));
            let mut recovered = Volume::mount_with(
                CrashDisk {
                    img,
                    log: recovery_log,
                },
                false,
                (9000, 0),
                &MountOptions::default(),
            )
            .unwrap_or_else(|e| panic!("{ctx}: recovery mount failed: {e:?}"));
            let report = recovered.check();
            assert!(report.ok(), "{ctx}: fsck: {:#?}", report.problems);
            assert!(
                models[last_call..=next_sync]
                    .iter()
                    .any(|m| matches_model(&mut recovered, m)),
                "{ctx}: recovered state is not a permitted call-boundary model"
            );
            stats.images += 1;
        }
    }
    std::println!(
        "model crash seed {seed:#x}: steps={steps} events={} cuts={cuts} {stats:?}",
        events.len()
    );
    stats
}

#[test]
fn crash_sweep_model_ops() {
    let start = std::time::Instant::now();
    for seed in [0xA11C_E551, 0xC0FF_EE17] {
        model_crash_campaign(seed, 52, 8);
    }
    std::println!("MODEL_CRASH elapsed {:?}", start.elapsed());
}

#[test]
#[ignore = "long seeded model crash campaign"]
fn crash_sweep_model_ops_long() {
    for seed in 0..8 {
        model_crash_campaign(0x5EED_1234 ^ seed, 180, 40);
    }
}

/// Expand range findings ("blocks (b, n): reason") to one line per block,
/// so reports from different window sizes compare by blocks and reasons
/// (a run crossing a window boundary is reported as two segments).
pub(crate) fn per_block_findings(r: &super::fsck::Report) -> Vec<String> {
    let mut out = Vec::new();
    for p in &r.problems {
        if let Some(rest) = p.strip_prefix("blocks (")
            && let Some((nums, reason)) = rest.split_once("): ")
            && let Some((b, n)) = nums.split_once(", ")
            && let (Ok(b), Ok(n)) = (b.parse::<u64>(), n.parse::<u64>())
            && n <= 1 << 16
            && !reason.contains("referenced twice")
        {
            for x in b..b + n {
                out.push(alloc::format!("block {x}: {reason}"));
            }
        } else {
            out.push(p.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// REPAIR 2: checking one block group per
/// window finds exactly what one window over the whole volume finds, on
/// the populated fuzz base and on mutated copies of it (structural and
/// byte-level damage across several groups).
#[test]
fn fsck_windows_agree_on_mutated_images() {
    let group = 256u32;
    let fz = fuzz_base(4096, group, true);
    let one_group = super::fsck::CheckOptions {
        window_blocks: u64::from(group),
    };
    let whole = super::fsck::CheckOptions {
        window_blocks: u64::MAX,
    };
    // The base spans several windows and is clean either way.
    let nwin;
    {
        let dev = CrashDisk {
            img: fz.base.clone(),
            log: Rc::new(RefCell::new(Vec::new())),
        };
        let mut m = Volume::mount(dev, true, (5000, 0)).unwrap();
        let used_groups = super::fsck::windows(&m.store, &one_group).unwrap().len();
        assert!(used_groups >= 8, "windows {used_groups}");
        nwin = used_groups;
        let (a, b) = (m.check_with(&one_group), m.check_with(&whole));
        assert!(a.ok() && b.ok(), "{:?} / {:?}", a.problems, b.problems);
    }
    let iters: u32 = std::env::var("NXFS_WINDOW_ITERS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(600);
    let seed: u64 = std::env::var("NXFS_FUZZ_SEED")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0x0517_0000_0001);
    let mut rng = Rng(seed | 1);
    let (mut compared, mut with_findings) = (0u32, 0u32);
    for iter in 0..iters {
        let (img, _) = mutate_once(&fz, &mut rng);
        let dev = CrashDisk {
            img,
            log: Rc::new(RefCell::new(Vec::new())),
        };
        let Ok(mut m) = Volume::mount(dev, true, (5000, 0)) else {
            continue;
        };
        let (a, b) = (m.check_with(&one_group), m.check_with(&whole));
        if a.suppressed > 0 || b.suppressed > 0 {
            // Capped reports keep different subsets: compare totals.
            assert_eq!(
                a.problems.len() as u64 + a.suppressed,
                b.problems.len() as u64 + b.suppressed,
                "iter {iter}"
            );
            continue;
        }
        compared += 1;
        with_findings += u32::from(!b.ok());
        assert_eq!(
            per_block_findings(&a),
            per_block_findings(&b),
            "iter {iter} (seed {seed:#x}): window size changed the findings"
        );
        assert_eq!(a.pending, b.pending, "iter {iter}");
    }
    std::println!(
        "fsck windows: {iters} mutated images (seed {seed:#x}) over {nwin} one-group windows, compared {compared}, with findings {with_findings}"
    );
    assert!(compared > 0 && with_findings > 0);
}

/// Reclaiming an unlinked inode with few extents and more
/// than one batch of xattrs commits in several transactions; every crash
/// point between them must leave an fsck-clean volume (the inode's blocks
/// and xattr_count follow what is already deleted).
#[test]
fn crash_sweep_reclaim_inode_with_many_xattrs() {
    for extents in [1u64, 10] {
        let mut setup = alloc::vec![Op::Create("a")];
        for e in 0..extents {
            // Separate extents: every other block.
            setup.push(Op::Write("a", e * 2 * 4096, 4096, e as u8 + 1));
        }
        for x in 0..70 {
            let name: &'static str =
                std::boxed::Box::leak(alloc::format!("user.k{x:03}").into_boxed_str());
            setup.push(Op::SetX("a", name, 16, x as u8));
        }
        let ops = [Op::Unlink("a")];
        // Read-only mounts run no orphan recovery, so fsck sees each
        // committed state exactly as the crash left it (the CLI fsck and
        // the boot reader see it that way too).
        let run = record(2048, 512, &setup, &ops);
        let mut checked = 0;
        for k in 0..=run.log.len() {
            for var in VARIANTS {
                let img = crash_image(&run.base, &run.log, k, var);
                let dev = CrashDisk {
                    img,
                    log: Rc::new(RefCell::new(Vec::new())),
                };
                let mut v = Volume::mount(dev, true, (9000, 0)).unwrap();
                let r = v.check();
                assert!(
                    r.ok(),
                    "{extents} extents: event {k}/{} {var:?}: {:#?}",
                    run.log.len(),
                    r.problems
                );
                checked += 1;
            }
        }
        std::println!("reclaim_many_xattrs ({extents} extents): {checked} read-only images clean");
        sweep(
            &alloc::format!("reclaim_many_xattrs ({extents} extents)"),
            2048,
            512,
            &setup,
            &ops,
        );
    }
}

/// Under crashes: unaligned punch and zero range over a
/// preallocated extent (whole blocks freed and an edge block converted in
/// one transaction), a write into the right piece, then the left piece
/// emptied; per call, and batched (several of these in one transaction).
/// Every crash image is fsck-clean read-only and after recovery.
#[test]
fn crash_sweep_unaligned_prealloc_split() {
    const B: u64 = 4096;
    let ph = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    let zr = FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE;
    let setup = [Op::Create("p"), Op::Falloc("p", 0, 0, 64 * B)];
    // Offsets relative to the first preallocated extent of at least 24
    // blocks (the 64 blocks may come back as several extents), found by
    // replaying the same deterministic setup.
    let base = {
        let dev = CrashDisk {
            img: Image::new(2048),
            log: Rc::new(RefCell::new(Vec::new())),
        };
        let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), 512).unwrap();
        for op in &setup {
            apply(&mut v, op);
        }
        let (r, _) = split(&mut v, "p");
        let p = v.lookup(r, b"p").unwrap();
        v.store
            .range(
                SV,
                super::format::Key::new(p.ino, super::format::T_EXTENT_DATA, 0),
                super::format::Key::new(p.ino, super::format::T_EXTENT_DATA + 1, 0),
                usize::MAX,
            )
            .unwrap()
            .into_iter()
            .find_map(|(k, val)| {
                let e = FileExtent::decode(&val).unwrap();
                (e.kind == EXT_PREALLOC && e.lblocks() >= 24).then_some(k.offset)
            })
            .expect("a 24-block preallocated extent")
    };
    let ops = [
        Op::Falloc("p", ph, base + 3 * B, 4 * B + 512),
        Op::Falloc("p", zr, base + 12 * B + 512, 5 * B),
        Op::Write("p", base + 20 * B, 4096, 7),
        Op::Falloc("p", zr, base, 3 * B),
        Op::Falloc("p", ph, base + 18 * B, 2 * B + 100),
        Op::Truncate("p", base + 10 * B + 3),
    ];
    sweep("unaligned_prealloc", 2048, 512, &setup, &ops);
    let batched = [
        Op::Falloc("p", zr, base + 3 * B, 3 * B),
        Op::Write("p", base + 7 * B, 4096, 0x77),
        Op::Falloc("p", zr, base, 3 * B),
        Op::Sync,
        Op::Falloc("p", ph, base + 6 * B, B),
        Op::Falloc("p", ph, base + 8 * B + 100, 4 * B),
        Op::Write("p", base + 9 * B + 7, 5000, 3),
        Op::Sync,
    ];
    sweep_run(
        "unaligned_prealloc_batched",
        record_mode(2048, 512, &setup, &batched, true),
    );
}

fn build_send_streams() -> (
    Volume<crate::storage::MemoryDisk>,
    u64,
    u64,
    Vec<u8>,
    Vec<u8>,
) {
    let mut src = Volume::format_with(
        crate::storage::MemoryDisk::new(4096),
        [0x21; 16],
        [0x22; 16],
        (1000, 0),
        1024,
    )
    .unwrap();
    let root = src.root().unwrap();
    let d = src.mkdir(root, b"d", 0o755).unwrap();
    let a = src.create(root, b"a", 0o644).unwrap();
    src.write_at(a, 0, &[0x11u8; 12_000]).unwrap();
    src.link(a, d, b"a-link").unwrap();
    src.set_xattr(a, b"nex.tag", b"v1", 0).unwrap();
    let b = src.create(d, b"b", 0o644).unwrap();
    src.write_at(b, 8192, &[0x22u8; 8192]).unwrap();
    src.symlink(root, b"sym", b"d/b").unwrap();
    src.mknod(root, b"fifo", S_IFIFO | 0o644, 0).unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();

    // Mutate for S2.
    src.set_now((1500, 0)).unwrap();
    src.write_at(a, 4096, &[0x33u8; 4096]).unwrap();
    src.fallocate(b, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 8192, 4096)
        .unwrap();
    src.unlink(root, b"fifo").unwrap();
    src.rename(d, b"a-link", root, b"a-moved", 0).unwrap();
    src.set_xattr(a, b"nex.tag", b"v2", 0).unwrap();
    let c = src.create(d, b"c", 0o644).unwrap();
    src.write_at(c, 0, b"hello incremental").unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();

    let mut st1 = Vec::new();
    src.send(
        s1,
        None,
        &super::send::SendOptions::new().with_lz4(true),
        &mut st1,
    )
    .unwrap();
    let mut st2 = Vec::new();
    src.send(s2, Some(s1), &super::send::SendOptions::new(), &mut st2)
        .unwrap();
    (src, s1, s2, st1, st2)
}

/// Crash sweep at every write and flush event during a full receive:
/// every crash image mounts cleanly, passes fsck, never exposes a partial
/// subvolume, and removes any incomplete `RECEIVING` subvolume on the next
/// receive.
#[test]
fn crash_sweep_receive_full() {
    let (mut src, s1, _, stream1, _) = build_send_streams();
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(4096),
        log: Rc::clone(&log),
    };
    let mut dst = Volume::format_with(dev, UUID, HKEY, (2000, 0), 1024).unwrap();
    let base_img = dst.store.dev.image();
    log.borrow_mut().clear();

    let mut slice = stream1.as_slice();
    dst.receive(&mut slice, &super::send::ReceiveOptions::new())
        .unwrap();
    let events = log.borrow().clone();
    assert!(!events.is_empty());

    let mut saw_partial = 0usize;
    let mut saw_done = 0usize;
    for k in 0..=events.len() {
        for &var in &VARIANTS {
            let img = crash_image(&base_img, &events, k, var);
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (9000, 0))
                .unwrap_or_else(|e| panic!("full receive crash k={k} {var:?}: mount {e:?}"));
            let rep = v.check();
            assert!(
                rep.ok(),
                "full receive crash k={k} {var:?}: fsck {:#?}",
                rep.problems
            );
            let found = v
                .list_subvols()
                .unwrap()
                .into_iter()
                .find(|s| s.name == b"s1");
            if let Some(sv) = found {
                saw_done += 1;
                super::send_tests::assert_subvols_equal(
                    &mut src,
                    s1,
                    &mut v,
                    sv.id,
                    &alloc::format!("full crash k={k} {var:?} finalized"),
                );
            } else {
                saw_partial += 1;
                // Re-running receive must clean up any incomplete RECEIVING
                // subvolume and succeed cleanly.
                let mut s = stream1.as_slice();
                let id = v
                    .receive(&mut s, &super::send::ReceiveOptions::new())
                    .unwrap_or_else(|e| panic!("full receive retry k={k} {var:?}: {e:?}"));
                super::send_tests::assert_subvols_equal(
                    &mut src,
                    s1,
                    &mut v,
                    id,
                    &alloc::format!("full crash k={k} {var:?} recovered"),
                );
            }
        }
    }
    assert!(saw_partial > 0 && saw_done > 0);
}

/// A receive that was cut off at each write, then a repair that finds it as it
/// is: nothing is left of it (REPAIR 6, test 14).
#[test]
fn crash_sweep_receive_then_repair() {
    let (mut src, s1, _, stream1, stream2) = build_send_streams();
    let options = MountOptions {
        defer_reclaim: true,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    for incremental in [false, true] {
        let log = Rc::new(RefCell::new(Vec::new()));
        let dev = CrashDisk {
            img: Image::new(4096),
            log: Rc::clone(&log),
        };
        let mut dst = Volume::format_with(dev, UUID, HKEY, (2000, 0), 1024).unwrap();
        let how = super::send::ReceiveOptions::new();
        let mut base = None;
        if incremental {
            base = Some(dst.receive(&mut stream1.as_slice(), &how).unwrap());
        }
        let base_img = dst.store.dev.image();
        log.borrow_mut().clear();
        let stream = if incremental { &stream2 } else { &stream1 };
        dst.receive(&mut stream.as_slice(), &how).unwrap();
        let events = log.borrow().clone();
        let mut cleaned = 0;
        for k in 0..=events.len() {
            let var = VARIANTS[k % VARIANTS.len()];
            let ctx = alloc::format!("incremental {incremental}, k={k} {var:?}");
            let img = crash_image(&base_img, &events, k, var);
            let dev = CrashDisk::from_image(img);
            let mut v = Volume::mount_with(dev, false, (9000, 0), &options).unwrap();
            let receiving = |v: &mut Volume<CrashDisk>| {
                let all = v.subvol_entries().unwrap();
                all.iter().any(|s| s.1 & SUBVOL_RECEIVING != 0)
            };
            let had = receiving(&mut v);
            let r = v.repair(RepairOptions::default()).unwrap();
            assert!(r.after.ok(), "{ctx}: {:#?}", r.after.problems);
            assert!(!receiving(&mut v), "{ctx}");
            let after = v.check();
            assert!(after.ok() && after.pending.is_empty(), "{ctx}: {after:#?}");
            if had {
                cleaned += 1;
                assert_eq!(
                    v.list_subvols().unwrap().len(),
                    1 + usize::from(incremental)
                );
            }
            if let Some(id) = base {
                super::send_tests::assert_subvols_equal(&mut src, s1, &mut v, id, &ctx);
            }
        }
        assert!(cleaned > 3, "{cleaned}");
    }
}

/// Crash sweep at every write and flush event during an incremental receive:
/// the base snapshot stays intact across all crash points, fsck stays clean,
/// and retrying the incremental receive removes any partial subvolume and
/// reproduces S2 exactly.
#[test]
fn crash_sweep_receive_incremental() {
    let (mut src, s1, s2, stream1, stream2) = build_send_streams();
    let log = Rc::new(RefCell::new(Vec::new()));
    let dev = CrashDisk {
        img: Image::new(4096),
        log: Rc::clone(&log),
    };
    let mut dst = Volume::format_with(dev, UUID, HKEY, (2000, 0), 1024).unwrap();
    let mut s = stream1.as_slice();
    let d1 = dst
        .receive(&mut s, &super::send::ReceiveOptions::new())
        .unwrap();
    let base_img = dst.store.dev.image();
    log.borrow_mut().clear();

    let mut s = stream2.as_slice();
    dst.receive(&mut s, &super::send::ReceiveOptions::new())
        .unwrap();
    let events = log.borrow().clone();
    assert!(!events.is_empty());

    let mut saw_partial = 0usize;
    let mut saw_done = 0usize;
    for k in 0..=events.len() {
        for &var in &VARIANTS {
            let img = crash_image(&base_img, &events, k, var);
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (9000, 0))
                .unwrap_or_else(|e| panic!("inc receive crash k={k} {var:?}: mount {e:?}"));
            let rep = v.check();
            assert!(
                rep.ok(),
                "inc receive crash k={k} {var:?}: fsck {:#?}",
                rep.problems
            );
            super::send_tests::assert_subvols_equal(
                &mut src,
                s1,
                &mut v,
                d1,
                &alloc::format!("inc crash k={k} {var:?} base intact"),
            );
            let found = v
                .list_subvols()
                .unwrap()
                .into_iter()
                .find(|sv| sv.name == b"s2");
            if let Some(sv) = found {
                saw_done += 1;
                super::send_tests::assert_subvols_equal(
                    &mut src,
                    s2,
                    &mut v,
                    sv.id,
                    &alloc::format!("inc crash k={k} {var:?} finalized"),
                );
            } else {
                saw_partial += 1;
                let mut s = stream2.as_slice();
                let id = v
                    .receive(&mut s, &super::send::ReceiveOptions::new())
                    .unwrap_or_else(|e| panic!("inc receive retry k={k} {var:?}: {e:?}"));
                super::send_tests::assert_subvols_equal(
                    &mut src,
                    s2,
                    &mut v,
                    id,
                    &alloc::format!("inc crash k={k} {var:?} recovered"),
                );
            }
        }
    }
    assert!(saw_partial > 0 && saw_done > 0);
}
