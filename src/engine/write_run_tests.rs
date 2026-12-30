// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Sequential data-run writes preserve the per-block transaction semantics.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;

use super::format::{PROFILE_MIRROR2, PROFILE_RAIDZ1, WITH_LZ4};
use super::fs::{FALLOC_KEEP_SIZE, InodeRef, Volume};
use super::pool_test_help::{closed, mount, pool_with, sound};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const T0: (u64, u32) = (2000, 0);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn data(len: usize, seed: u64, compressible: bool) -> Vec<u8> {
    if compressible {
        (0..len).map(|i| (i / 317) as u8).collect()
    } else {
        let mut rng = Rng(seed | 1);
        (0..len).map(|_| rng.next() as u8).collect()
    }
}

fn read_all<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Vec<u8> {
    let len = v.getattr(f).unwrap().size as usize;
    let mut out = vec![0u8; len];
    assert_eq!(v.read_at(f, 0, &mut out).unwrap(), len);
    out
}

fn check<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef, model: &[u8], rng: &mut Rng) {
    assert_eq!(read_all(v, f), model);
    for _ in 0..12 {
        let off = rng.below(model.len() as u64 + 8193);
        let len = rng.below(20_000) as usize;
        let mut got = vec![0u8; len];
        let n = v.read_at(f, off, &mut got).unwrap();
        got.truncate(n);
        let expected = if off < model.len() as u64 {
            let end = (off as usize + len).min(model.len());
            model[off as usize..end].to_vec()
        } else {
            Vec::new()
        };
        assert_eq!(got, expected, "off={off} len={len}");
    }
}

fn random_workload<D: BlockDevice>(v: &mut Volume<D>, compressed: bool) -> (InodeRef, Vec<u8>) {
    let root = v.root().unwrap();
    let f = v.create(root, b"random", 0o644).unwrap();
    if compressed {
        v.set_compression(f, true).unwrap();
    }
    let mut model = data(256 * 1024 + 37, 0x1234_5678, compressed);
    v.write_at(f, 0, &model).unwrap();
    v.fallocate(f, FALLOC_KEEP_SIZE, 700_000, 12 * BLOCK_SIZE as u64)
        .unwrap();
    let pre = data(29_123, 0x5050_6060, compressed);
    v.write_at(f, 703_111, &pre).unwrap();
    model.resize(703_111 + pre.len(), 0);
    model[703_111..703_111 + pre.len()].copy_from_slice(&pre);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    let snapshot = v
        .snapshot(if compressed { b"compressed" } else { b"plain" }, true)
        .unwrap();
    let shared = model.clone();
    let shared_write = data(41_777, 0x7777_8888, compressed);
    v.write_at(f, 700_003, &shared_write).unwrap();
    if model.len() < 700_003 + shared_write.len() {
        model.resize(700_003 + shared_write.len(), 0);
    }
    model[700_003..700_003 + shared_write.len()].copy_from_slice(&shared_write);

    for step in 0..64u64 {
        let off = rng.below(760_000) as usize;
        let len = 1 + rng.below(31_000) as usize;
        let bytes = data(len, 0xfeed_0000 + step, compressed && step % 4 == 0);
        v.write_at(f, off as u64, &bytes).unwrap();
        if model.len() < off + len {
            model.resize(off + len, 0);
        }
        model[off..off + len].copy_from_slice(&bytes);
        if step % 7 == 0 {
            check(v, f, &model, &mut rng);
        }
        if step % 19 == 0 {
            v.fallocate(
                f,
                FALLOC_KEEP_SIZE,
                520_000 + step * 4096,
                3 * BLOCK_SIZE as u64,
            )
            .unwrap();
        }
    }

    check(v, f, &model, &mut rng);
    v.select_subvol(snapshot).unwrap();
    let old_root = v.root().unwrap();
    let old = v.lookup(old_root, b"random").unwrap();
    check(v, old, &shared, &mut rng);
    v.select_subvol(super::format::FIRST_SUBVOL).unwrap();
    let report = v.check();
    assert!(report.ok(), "{:#?}", report.problems);
    (f, model)
}

fn exercise_memory_round_trip(compressed: bool) {
    let mut v = Volume::format_features(
        MemoryDisk::new(65_536),
        UUID,
        HKEY,
        T0,
        1024,
        if compressed { WITH_LZ4 } else { 0 },
    )
    .unwrap();
    let (_, expected) = random_workload(&mut v, compressed);
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (T0.0 + 1, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"random").unwrap();
    assert_eq!(read_all(&mut v, f), expected);
    let report = v.check();
    assert!(report.ok(), "{:#?}", report.problems);
}

#[test]
fn random_writes_match_model_and_survive_memory_remount() {
    exercise_memory_round_trip(false);
    exercise_memory_round_trip(true);
}

fn exercise_pool(profile: u8, members: usize) {
    let devs = (0..members).map(|_| MemoryDisk::new(65_536)).collect();
    let mut v = pool_with(devs, profile, WITH_LZ4);
    let (_, expected) = random_workload(&mut v, profile != PROFILE_RAIDZ1);
    let mut v = mount(closed(v), false);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"random").unwrap();
    assert_eq!(read_all(&mut v, f), expected);
    sound(&mut v, "random writes");
}

#[test]
fn random_writes_keep_mirror2_and_raidz1_clean() {
    exercise_pool(PROFILE_MIRROR2, 2);
    exercise_pool(PROFILE_RAIDZ1, 3);
}

#[derive(Clone)]
struct CountingDisk {
    inner: MemoryDisk,
    bulk_calls: Rc<Cell<usize>>,
    bulk_blocks: Rc<Cell<usize>>,
}

impl BlockDevice for CountingDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.write_block(b, buf)
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), i32> {
        self.bulk_calls.set(self.bulk_calls.get() + 1);
        self.bulk_blocks
            .set(self.bulk_blocks.get() + buf.len() / BLOCK_SIZE);
        self.inner.write_blocks(start, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

#[test]
fn one_megabyte_aligned_write_uses_few_bulk_device_calls() {
    let calls = Rc::new(Cell::new(0));
    let blocks = Rc::new(Cell::new(0));
    let disk = CountingDisk {
        inner: MemoryDisk::new(8192),
        bulk_calls: calls.clone(),
        bulk_blocks: blocks.clone(),
    };
    let mut v = Volume::format(disk, UUID, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"large", 0o644).unwrap();
    calls.set(0);
    blocks.set(0);
    let bytes = data(1024 * 1024, 0xd00d, false);
    assert_eq!(v.write_at(f, 0, &bytes).unwrap(), bytes.len());
    // 256 blocks in runs of IO_RUN_BLOCKS, not 256 single-block calls.
    assert_eq!(calls.get(), 256 / super::fs::IO_RUN_BLOCKS as usize);
    assert_eq!(blocks.get(), 256);
}

#[derive(Clone)]
struct FailingDisk {
    inner: MemoryDisk,
    fail_bulk: Rc<Cell<bool>>,
}

impl BlockDevice for FailingDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.write_block(b, buf)
    }

    fn write_blocks(&mut self, _start: u64, _buf: &[u8]) -> Result<(), i32> {
        if self.fail_bulk.get() {
            Err(-5)
        } else {
            self.inner.write_blocks(_start, _buf)
        }
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn flush(&mut self) -> Result<(), i32> {
        self.inner.flush()
    }
}

#[test]
fn failed_bulk_write_rolls_back_and_remounts_old_contents() {
    let fail = Rc::new(Cell::new(false));
    let disk = FailingDisk {
        inner: MemoryDisk::new(8192),
        fail_bulk: fail.clone(),
    };
    let mut v = Volume::format(disk, UUID, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"stable", 0o644).unwrap();
    let old = data(80_123, 0x1122_3344, false);
    v.write_at(f, 0, &old).unwrap();
    fail.set(true);
    let new = data(70_007, 0xaabb_ccdd, false);
    assert_eq!(
        v.write_at(f, 1233, &new),
        Err(NxfsError::Io),
        "the new data run must fail before metadata changes"
    );
    fail.set(false);
    let dev = v.into_dev();
    let mut v = Volume::mount(dev, false, (T0.0 + 1, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"stable").unwrap();
    assert_eq!(read_all(&mut v, f), old);
    assert!(v.check().ok());
}

/// A heap that cannot supply a full I/O run (fragmented) shortens the run
/// instead of failing: reads and writes give the same bytes with runs of
/// 3 blocks and of 1 block; only a heap that cannot give one block fails,
/// with NoMem, and leaves the file as it was.
#[test]
fn run_reservation_failures_shorten_the_run() {
    use super::fs::RUN_RESERVE_LIMIT;
    let mut v = Volume::format(MemoryDisk::new(65_536), UUID, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let mut expect = Vec::new();
    for (i, limit) in [3u64, 1, u64::MAX].into_iter().enumerate() {
        RUN_RESERVE_LIMIT.with(|l| l.set(limit));
        let name = alloc::format!("f{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        let body = data(300 * 1024 + 123, 7, false);
        assert_eq!(v.write_at(f, 0, &body).unwrap(), body.len());
        assert_eq!(read_all(&mut v, f), body, "limit {limit}");
        expect.push((f, body));
    }
    // Every file reads back the same under every limit.
    for limit in [1u64, 5, u64::MAX] {
        RUN_RESERVE_LIMIT.with(|l| l.set(limit));
        for (f, body) in &expect {
            assert_eq!(&read_all(&mut v, *f), body, "limit {limit}");
        }
    }
    // Not even one block: NoMem, and the file keeps its contents. A write
    // of whole blocks needs no buffer and still works.
    RUN_RESERVE_LIMIT.with(|l| l.set(0));
    let (f, body) = expect[0].clone();
    let other = data(64 * 1024, 9, false);
    assert_eq!(v.write_at(f, 1, &other), Err(NxfsError::NoMem));
    assert_eq!(v.write_at(f, 0, &other[..9000]), Err(NxfsError::NoMem));
    let (g, whole) = expect[1].clone();
    assert_eq!(v.write_at(g, 0, &other), Ok(other.len()));
    RUN_RESERVE_LIMIT.with(|l| l.set(u64::MAX));
    assert_eq!(read_all(&mut v, f), body);
    let got = read_all(&mut v, g);
    assert!(got[..other.len()] == other && got[other.len()..] == whole[other.len()..]);
}
