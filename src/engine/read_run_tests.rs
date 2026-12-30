// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Sequential read-run equivalence and bulk-device fallback tests.

use alloc::rc::Rc;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;

use super::crypt::CRYPT_FLAG_LZ4;
use super::crypt_store_tests::create_enc_root_flags;
use super::format::{FIRST_SUBVOL, PROFILE_MIRROR2, WITH_INLINE, WITH_LZ4};
use super::fs::{FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FileExtent, InodeRef, Volume};
use super::pool_test_help::{closed, mount, new_pool};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const UUID: [u8; 16] = [0x41; 16];
const HKEY: [u8; 16] = [0x42; 16];
const T0: (u64, u32) = (1000, 0);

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

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed);
    (0..len).map(|_| rng.next() as u8).collect()
}

fn reference_read<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef, off: u64, len: usize) -> Vec<u8> {
    let size = v.getattr(f).unwrap().size;
    let n = if off >= size {
        0
    } else {
        len.min((size - off) as usize)
    };
    let mut out = vec![0u8; n];
    let mut done = 0;
    while done < n {
        let pos = off + done as u64;
        let fb = pos / BLOCK_SIZE as u64;
        let bo = (pos % BLOCK_SIZE as u64) as usize;
        let take = (BLOCK_SIZE - bo).min(n - done);
        let b = v.test_read_file_block(f.ino, fb).unwrap();
        out[done..done + take].copy_from_slice(&b[bo..bo + take]);
        done += take;
    }
    out
}

fn check_random_reads<D: BlockDevice>(
    v: &mut Volume<D>,
    files: &[InodeRef],
    seed: u64,
    rounds: usize,
) {
    let mut rng = Rng(seed);
    for _ in 0..rounds {
        let f = files[rng.below(files.len() as u64) as usize];
        let size = v.getattr(f).unwrap().size;
        let off = rng.below(size + 4 * BLOCK_SIZE as u64);
        let len = rng.below(3 * BLOCK_SIZE as u64) as usize;
        let expected = reference_read(v, f, off, len);
        let mut actual = vec![0u8; len];
        let n = v.read_at(f, off, &mut actual).unwrap();
        actual.truncate(n);
        assert_eq!(actual, expected, "read off={off} len={len}");
    }
}

#[test]
fn run_reads_match_per_block_reads_for_sparse_and_special_extents() {
    let features = WITH_LZ4 | WITH_INLINE;
    let mut v =
        Volume::format_features(MemoryDisk::new(65_536), UUID, HKEY, T0, 256, features).unwrap();
    let root = v.root().unwrap();
    let mut files = Vec::new();

    let inline = v.create(root, b"inline", 0o644).unwrap();
    v.write_at(inline, 0, &[0x31; 700]).unwrap();
    files.push(inline);

    let sparse = v.create(root, b"sparse", 0o644).unwrap();
    v.write_at(sparse, 0, &noise(3 * BLOCK_SIZE + 17, 0x1020_3040))
        .unwrap();
    v.write_at(
        sparse,
        9 * BLOCK_SIZE as u64 + 33,
        &vec![0x43; 2 * BLOCK_SIZE + 19],
    )
    .unwrap();
    v.truncate(sparse, 17 * BLOCK_SIZE as u64 + 7).unwrap();
    v.write_at(sparse, BLOCK_SIZE as u64 + 111, &[0x44; 8111])
        .unwrap();
    files.push(sparse);

    let pre = v.create(root, b"prealloc", 0o644).unwrap();
    v.write_at(pre, 0, &vec![0x51; 8 * BLOCK_SIZE]).unwrap();
    v.fallocate(
        pre,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        2 * BLOCK_SIZE as u64,
        2 * BLOCK_SIZE as u64,
    )
    .unwrap();
    v.fallocate(
        pre,
        FALLOC_KEEP_SIZE,
        3 * BLOCK_SIZE as u64,
        2 * BLOCK_SIZE as u64,
    )
    .unwrap();
    v.fallocate(pre, 0, 10 * BLOCK_SIZE as u64, 3 * BLOCK_SIZE as u64)
        .unwrap();
    files.push(pre);

    let plain = v.create(root, b"plain", 0o644).unwrap();
    let initial = noise(600_000, 0x8877_6655_4433);
    v.write_at(plain, 0, &initial).unwrap();
    v.write_at(plain, 123_123, &noise(90_111, 0xabcd_9876))
        .unwrap();
    files.push(plain);

    let compressed = v.create(root, b"compressed", 0o644).unwrap();
    v.set_compression(compressed, true).unwrap();
    let mut packed = Vec::new();
    for _ in 0..150 {
        packed.extend_from_slice(&[0x71; 512]);
    }
    v.write_at(compressed, 0, &packed).unwrap();
    files.push(compressed);

    check_random_reads(&mut v, &files, 0x92d6_8ac3_17f4_2b51, 800);

    let snapshot = v.snapshot(b"before", true).unwrap();
    let before = reference_read(&mut v, plain, 0, usize::MAX);
    v.write_at(plain, 0x4000, &noise(200_000, 0x55aa_55aa))
        .unwrap();
    check_random_reads(&mut v, &[plain], 0x3141_5926, 150);
    v.select_subvol(snapshot).unwrap();
    let sroot = v.root().unwrap();
    let shared = v.lookup(sroot, b"plain").unwrap();
    let mut old = vec![0u8; before.len()];
    assert_eq!(v.read_at(shared, 0, &mut old).unwrap(), before.len());
    assert_eq!(old, before);
    check_random_reads(&mut v, &[shared], 0x2718_2818, 150);
    v.select_subvol(FIRST_SUBVOL).unwrap();
}

fn first_data_extent<D: BlockDevice>(v: &mut Volume<D>, ino: u64) -> (u64, FileExtent) {
    let (k, value) = v
        .store
        .seek_ge(
            super::fs::SV,
            &crate::engine::format::Key::new(ino, crate::engine::format::T_EXTENT_DATA, 0),
        )
        .unwrap()
        .unwrap();
    assert_eq!(k.objectid, ino);
    (
        k.offset / BLOCK_SIZE as u64,
        FileExtent::decode(&value).unwrap(),
    )
}

fn flip(d: &mut MemoryDisk, block: u64) {
    let mut b = [0u8; BLOCK_SIZE];
    d.read_block(block, &mut b).unwrap();
    b[137] ^= 0x5a;
    d.write_block(block, &b).unwrap();
}

#[test]
fn corrupt_block_in_bulk_run_fails_or_uses_a_mirror_copy() {
    let mut single = Volume::format(MemoryDisk::new(8192), UUID, HKEY, T0).unwrap();
    let root = single.root().unwrap();
    let f = single.create(root, b"data", 0o644).unwrap();
    let expected: Vec<u8> = (0..(128 * 1024)).map(|x| x as u8).collect();
    single.write_at(f, 0, &expected).unwrap();
    let (_, e) = first_data_extent(&mut single, f.ino);
    let bad = e.disk_start + e.disk_len / 2;
    flip(&mut single.store.dev, bad);
    let mut out = vec![0u8; expected.len()];
    assert_eq!(single.take_fault(), None);
    // (Each bad block is told once, however often a program tries it.)
    for told in [true, false, false] {
        assert_eq!(single.read_at(f, 0, &mut out), Err(NxfsError::Corrupted));
        assert!(out.iter().all(|&b| b == 0), "bytes that nobody has checked");
        let fault = single.take_fault().map(|f| f.to_string());
        let want = format!("block {bad}, data of a file, is damaged");
        assert_eq!(fault, told.then_some(want));
    }
    assert_eq!(single.take_fault(), None);
    // The same for a node.
    let node = single.store.root_of(FIRST_SUBVOL).unwrap().block;
    flip(&mut single.store.dev, node);
    single.store.set_cache_limit(0);
    assert!(single.lookup(root, b"data").is_err());
    let fault = single.take_fault().unwrap();
    let want = (node, Some(FIRST_SUBVOL), Some(NxfsError::Corrupted));
    assert_eq!((fault.block, fault.tree, fault.error), want);

    let mut mirror = new_pool(2, PROFILE_MIRROR2);
    let root = mirror.root().unwrap();
    let f = mirror.create(root, b"data", 0o644).unwrap();
    mirror.write_at(f, 0, &expected).unwrap();
    let (_, e) = first_data_extent(&mut mirror, f.ino);
    let bad = e.disk_start + e.disk_len / 2;
    let physical = mirror.store.dev.place_on(0, bad).unwrap();
    let mut members = closed(mirror);
    flip(&mut members[0], physical);
    let mut mirror = mount(members, false);
    let mut actual = vec![0u8; expected.len()];
    assert_eq!(mirror.read_at(f, 0, &mut actual).unwrap(), expected.len());
    assert_eq!(actual, expected);
    assert!(mirror.store.corrected_reads() >= 1);
    let fault = mirror.take_fault().unwrap();
    assert_eq!((fault.block, fault.tree, fault.error), (bad, None, None));
}

#[derive(Clone)]
struct CountingDisk {
    inner: MemoryDisk,
    bulk_calls: Rc<Cell<usize>>,
    bulk_blocks: Rc<Cell<usize>>,
}

impl BlockDevice for CountingDisk {
    fn read_block(
        &self,
        block_id: u64,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        self.inner.read_block(block_id, buf)
    }

    fn read_blocks(&self, start: u64, buf: &mut [u8]) -> core::result::Result<(), i32> {
        self.bulk_calls.set(self.bulk_calls.get() + 1);
        self.bulk_blocks
            .set(self.bulk_blocks.get() + buf.len() / BLOCK_SIZE);
        self.inner.read_blocks(start, buf)
    }

    fn write_block(
        &mut self,
        block_id: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        self.inner.write_block(block_id, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

#[test]
fn aligned_megabyte_read_uses_few_bulk_device_calls() {
    let bulk_calls = Rc::new(Cell::new(0));
    let bulk_blocks = Rc::new(Cell::new(0));
    let disk = CountingDisk {
        inner: MemoryDisk::new(8192),
        bulk_calls: Rc::clone(&bulk_calls),
        bulk_blocks: Rc::clone(&bulk_blocks),
    };
    let mut v: Volume<CountingDisk> = Volume::format(disk, UUID, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"large", 0o644).unwrap();
    let expected = vec![0x7du8; 1024 * 1024];
    v.write_at(f, 0, &expected).unwrap();
    bulk_calls.set(0);
    bulk_blocks.set(0);
    let mut actual = vec![0u8; expected.len()];
    assert_eq!(v.read_at(f, 0, &mut actual).unwrap(), expected.len());
    assert_eq!(actual, expected);
    // Straight into the caller's buffer, in one call.
    assert_eq!(bulk_calls.get(), 1);
    assert_eq!(bulk_blocks.get(), 256);
    // Not whole blocks: the ends through a buffer, the middle in one call.
    bulk_calls.set(0);
    let mut part = vec![0u8; expected.len() - 200];
    assert_eq!(v.read_at(f, 100, &mut part).unwrap(), part.len());
    assert_eq!(part, expected[100..expected.len() - 100]);
    assert!(bulk_calls.get() <= 1 + 256 / super::fs::IO_RUN_BLOCKS as usize);
    // The same run and checksums for a frontend that reads by itself.
    let mut crcs = Vec::new();
    let (start, n) = v.map_read(f, 3, 1000, &mut crcs).unwrap().unwrap();
    assert_eq!((n, crcs.len()), (253, 253));
    let mut block = [0u8; BLOCK_SIZE];
    v.store.dev.read_block(start + n - 1, &mut block).unwrap();
    assert_eq!(crate::storage::crc32c(&block), crcs[252]);
    assert!(v.map_read(f, 256, 1, &mut crcs).unwrap().is_none());
}

/// A damaged tree can hold extent items that overlap (fuzzed images in
/// boot_reader_on_mutated...: seed 29). Per block, the later item maps a
/// block; a run read must stop where it starts and read the same bytes as
/// the per-block path (and the boot reader).
#[test]
fn run_read_stops_at_an_overlapping_extent_item() {
    let mut v = Volume::format(MemoryDisk::new(8192), UUID, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    v.write_at(a, 0, &vec![0xaa; 16 * BLOCK_SIZE]).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    v.write_at(b, 0, &vec![0xbb; 4 * BLOCK_SIZE]).unwrap();
    v.sync().unwrap();
    // Map blocks 4.. of `a` again, to the data of `b`: two items overlap.
    let (_, eb) = first_data_extent(&mut v, b.ino);
    v.store.begin().unwrap();
    v.store
        .insert(
            super::fs::SV,
            crate::engine::format::Key::new(
                a.ino,
                crate::engine::format::T_EXTENT_DATA,
                4 * BLOCK_SIZE as u64,
            ),
            &eb.encode(),
        )
        .unwrap();
    v.store.commit(T0).unwrap();
    let want = reference_read(&mut v, a, 0, 16 * BLOCK_SIZE);
    assert_eq!(
        &want[4 * BLOCK_SIZE..5 * BLOCK_SIZE],
        &[0xbb; BLOCK_SIZE][..]
    );
    let mut got = vec![0u8; 16 * BLOCK_SIZE];
    assert_eq!(v.read_at(a, 0, &mut got).unwrap(), got.len());
    assert_eq!(got, want);
}

/// The stored blocks of a compressed extent lie in one run: one read for each extent,
/// and none for the next piece of the extent read last.
#[test]
fn a_compressed_extent_is_one_read() {
    for encrypted in [false, true] {
        let bulk_calls = Rc::new(Cell::new(0));
        let disk = CountingDisk {
            inner: MemoryDisk::new(16_384),
            bulk_calls: Rc::clone(&bulk_calls),
            bulk_blocks: Rc::default(),
        };
        let mut v = Volume::format_lz4(disk, UUID, HKEY, T0, 16_384).unwrap();
        if encrypted {
            let (id, key) = create_enc_root_flags(&mut v, b"secret", 1, 2, CRYPT_FLAG_LZ4);
            v.crypt_unlock(id, &key).unwrap();
            v.select_subvol(id).unwrap();
        }
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        // About half of each block can be compressed.
        let mut data = noise(1 << 20, 5);
        data.chunks_mut(4096).for_each(|b| b[2000..].fill(7));
        v.write_at(f, 0, &data).unwrap();
        v.sync().unwrap();
        // The end of one extent and the start of the next, trimmed.
        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 15 * 4096, 3 * 4096)
            .unwrap();
        data[15 * 4096..18 * 4096].fill(0);
        let mut buf = vec![0; data.len()];
        assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), buf.len());
        assert!(buf == data);
        for (at, len, most) in [(0, 1 << 20, 16), (100, 60_000, 1), (300_000, 65_536, 2)] {
            bulk_calls.set(0);
            let mut buf = vec![0; len];
            assert_eq!(v.read_at(f, at as u64, &mut buf).unwrap(), len);
            assert!(buf == data[at..at + len]);
            assert!(bulk_calls.get() <= most, "{} reads", bulk_calls.get());
        }
        // In small pieces, not at block ends.
        bulk_calls.set(0);
        for (i, want) in data[70_000..190_000].chunks(1000).enumerate() {
            let mut buf = vec![0; want.len()];
            v.read_at(f, 70_000 + i as u64 * 1000, &mut buf).unwrap();
            assert!(buf == want);
        }
        assert!(bulk_calls.get() <= 2, "{} reads", bulk_calls.get());
    }
}

/// A program that appends block after block leaves one extent for each. They lie behind
/// each other and are read together, up to what really is in another place.
#[test]
fn extents_behind_each_other_are_one_read() {
    let bulk_calls = Rc::new(Cell::new(0));
    let disk = CountingDisk {
        inner: MemoryDisk::new(16_384),
        bulk_calls: Rc::clone(&bulk_calls),
        bulk_blocks: Rc::default(),
    };
    let mut v: Volume<CountingDisk> = Volume::format(disk, UUID, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"log", 0o644).unwrap();
    v.set_durability(super::fs::Durability::Batched {
        max_dirty_nodes: 512,
    })
    .unwrap();
    let mut data = noise(600 * BLOCK_SIZE, 11);
    for (i, b) in data.chunks(BLOCK_SIZE).enumerate() {
        v.write_at(f, (i * BLOCK_SIZE) as u64, b).unwrap();
    }
    v.commit_batch().unwrap();
    let items = |v: &mut Volume<CountingDisk>| {
        let (lo, hi) = (0, u64::MAX);
        let ty = super::format::T_EXTENT_DATA;
        let key = |o| super::format::Key::new(f.ino, ty, o);
        v.store
            .range_shared(FIRST_SUBVOL, key(lo), key(hi), 9999)
            .unwrap()
            .len()
    };
    assert_eq!(items(&mut v), 600);
    let read = |v: &mut Volume<CountingDisk>, want: &[u8], most: usize| {
        bulk_calls.set(0);
        let mut buf = vec![0; want.len()];
        assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), want.len());
        assert!(buf == want);
        assert!(bulk_calls.get() <= most, "{} reads", bulk_calls.get());
    };
    // (Now and then a node of a tree lies between them.)
    read(&mut v, &data, 20);
    // One written again, a hole, and preallocated blocks.
    let at = |b: usize| b * BLOCK_SIZE..(b + 1) * BLOCK_SIZE;
    data[at(100)].fill(9);
    v.write_at(f, at(100).start as u64, &[9; BLOCK_SIZE])
        .unwrap();
    data[at(200)].fill(0);
    v.fallocate(
        f,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        at(200).start as u64,
        4096,
    )
    .unwrap();
    v.commit_batch().unwrap();
    read(&mut v, &data, 26);
    // Where runs begin, for a frontend that reads by itself.
    let (mut fb, mut runs, mut crcs) = (0, Vec::new(), Vec::new());
    while fb < 600 {
        runs.push(fb);
        fb += match v.map_read(f, fb, 40, &mut crcs).unwrap() {
            Some((from, n)) => {
                assert!(n <= 40 && crcs.len() as u64 == n);
                let want = &data[fb as usize * BLOCK_SIZE..][..n as usize * BLOCK_SIZE];
                let mut buf = vec![0; want.len()];
                v.store.dev.read_blocks(from, &mut buf).unwrap();
                assert!(buf == want);
                n
            }
            None => 1,
        };
    }
    assert!(runs.len() <= 40, "{runs:?}");
    for at in [100, 101, 200, 201] {
        assert!(runs.contains(&at), "{runs:?}");
    }
    check_random_reads(&mut v, &[f], 77, 200);
}
