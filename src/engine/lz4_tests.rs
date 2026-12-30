// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! LZ4-compressed extents.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

fn lz4_vol(blocks: usize) -> Volume<MemoryDisk> {
    Volume::format_lz4(MemoryDisk::new(blocks), UUID, HKEY, (1000, 0), 1024).unwrap()
}

fn compressible(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| ((i / 512) as u8).wrapping_add(seed))
        .collect()
}

fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn read_all(v: &mut Volume<MemoryDisk>, f: InodeRef) -> Vec<u8> {
    let n = v.getattr(f).unwrap().size as usize;
    let mut b = vec![0u8; n];
    v.read_at(f, 0, &mut b).unwrap();
    b
}

#[test]
fn compressible_data_takes_less_space_and_round_trips() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let base = v.statfs().1;
    let data = compressible(200 * 1024, 3);
    v.write_at(f, 0, &data).unwrap();
    let used = v.statfs().1 - base;
    assert!(used < 25, "200 KiB of compressible data used {used} blocks");
    assert_eq!(
        v.getattr(f).unwrap().blocks,
        50,
        "blocks counts logical blocks"
    );
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
}

#[test]
fn incompressible_data_is_stored_plain() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"n", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let base = v.statfs().1;
    let data = noise(64 * 1024, 7);
    v.write_at(f, 0, &data).unwrap();
    assert!(v.statfs().1 - base >= 16);
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
}

#[test]
fn partial_overwrite_truncate_and_unlink_of_compressed_data() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let mut model = compressible(128 * 1024, 1);
    v.write_at(f, 0, &model).unwrap();
    // Overwrite the middle of a compressed extent (pieces via extent_offset).
    let patch = vec![0xABu8; 10_000];
    v.write_at(f, 20_000, &patch).unwrap();
    model[20_000..30_000].copy_from_slice(&patch);
    assert_eq!(read_all(&mut v, f), model);
    clean(&mut v);
    // Truncate into a compressed piece, then extend.
    v.truncate(f, 50_000).unwrap();
    model.truncate(50_000);
    v.truncate(f, 70_000).unwrap();
    model.resize(70_000, 0);
    assert_eq!(read_all(&mut v, f), model);
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert_eq!(read_all(&mut v, f), model);
    v.unlink(root, b"c").unwrap();
    assert_eq!(v.statfs().1, base, "every compressed block freed");
    clean(&mut v);
}

#[test]
fn compressed_data_and_snapshots() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let orig = compressible(100 * 1024, 5);
    v.write_at(f, 0, &orig).unwrap();
    let s = v.snapshot(b"s", true).unwrap();
    let mut changed = orig.clone();
    v.write_at(f, 8192, &[1u8; 30_000]).unwrap();
    changed[8192..38_192].fill(1);
    assert_eq!(read_all(&mut v, f), changed);
    v.select_subvol(s).unwrap();
    let sroot = v.root().unwrap();
    let fs_ = v.lookup(sroot, b"c").unwrap();
    assert_eq!(read_all(&mut v, fs_), orig, "snapshot view intact");
    v.select_subvol(FIRST_SUBVOL).unwrap();
    clean(&mut v);
    v.delete_subvol(s).unwrap();
    v.unlink(root, b"c").unwrap();
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

#[test]
fn the_first_compressed_file_turns_the_feature_on() {
    let mut v = super::fs_tests::vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let lz4 = crate::format::registry::LZ4_FEATURE.bit;
    assert!(!v.store.committed.incompat.has(lz4));
    v.set_compression(f, true).unwrap();
    v.write_at(f, 0, &compressible(64 * 1024, 9)).unwrap();
    assert!(v.store.committed.incompat.has(lz4));
}

#[test]
fn corrupted_compressed_block_is_detected() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    v.write_at(f, 0, &compressible(64 * 1024, 9)).unwrap();
    let (_, val) = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    assert_eq!(e.compression, COMPRESS_LZ4);
    let mut blk = [0u8; BLOCK];
    v.store.dev.read_block(e.disk_start, &mut blk).unwrap();
    blk[20] ^= 0x40;
    v.store.dev.write_block(e.disk_start, &blk).unwrap();
    let mut v = super::audit5_remount(v); // drop the decompression cache
    let mut b = vec![0u8; 100];
    assert_eq!(v.read_at(f, 0, &mut b), Err(NxfsError::Corrupted));
    assert!(!v.check().ok());
}
