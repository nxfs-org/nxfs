// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Inline small files (`INLINE_DATA` feature, NAMESPACE.md 2): a regular
//! file of at most `MAX_INLINE` bytes with no block extents keeps its
//! content in its one extent item; anything that needs block mappings moves
//! it to a block first.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::format::{WITH_INLINE, WITH_LZ4};
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

pub(super) fn ivol() -> Volume<MemoryDisk> {
    Volume::format_features(
        MemoryDisk::new(4096),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_INLINE,
    )
    .unwrap()
}

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    let now = v.now();
    Volume::mount(v.into_dev(), false, now).unwrap()
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(7) ^ seed).collect()
}

fn read_all(v: &mut Volume<MemoryDisk>, f: InodeRef) -> Vec<u8> {
    let n = v.getattr(f).unwrap().size as usize;
    let mut b = vec![0u8; n];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), n);
    b
}

#[test]
fn a_small_file_is_stored_inline_and_survives_a_remount() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    let data = pattern(300, 1);
    v.write_at(f, 0, &data).unwrap();
    let a = v.getattr(f).unwrap();
    assert_eq!((a.size, a.blocks), (300, 0), "no data block for 300 bytes");
    assert_eq!(read_all(&mut v, f), data);
    // A read window past EOF and a partial one.
    let mut w = vec![0u8; 50];
    assert_eq!(v.read_at(f, 280, &mut w).unwrap(), 20);
    assert_eq!(&w[..20], &data[280..]);
    clean(&mut v);
    let mut v = remount(v);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"s").unwrap();
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
}

#[test]
fn overwrites_sparse_writes_and_appends_stay_inline_up_to_the_limit() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    // A write at 500 of an empty file: zeros before it.
    v.write_at(f, 500, b"abc").unwrap();
    let mut want = vec![0u8; 503];
    want[500..].copy_from_slice(b"abc");
    assert_eq!(read_all(&mut v, f), want);
    v.write_at(f, 10, b"xy").unwrap();
    want[10..12].copy_from_slice(b"xy");
    assert_eq!(read_all(&mut v, f), want);
    // Append up to exactly MAX_INLINE bytes.
    let tail = pattern(MAX_INLINE - 503, 9);
    v.write_at(f, 503, &tail).unwrap();
    want.extend_from_slice(&tail);
    let a = v.getattr(f).unwrap();
    assert_eq!((a.size, a.blocks), (MAX_INLINE as u64, 0));
    assert_eq!(read_all(&mut v, f), want);
    clean(&mut v);
}

#[test]
fn growing_past_the_limit_moves_the_data_to_a_block() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    let mut want = pattern(1000, 2);
    v.write_at(f, 0, &want).unwrap();
    let more = pattern(5000, 3);
    v.write_at(f, 1900, &more).unwrap();
    want.resize(1900, 0);
    want.extend_from_slice(&more);
    let a = v.getattr(f).unwrap();
    assert_eq!((a.size, a.blocks), (6900, 2));
    assert_eq!(read_all(&mut v, f), want);
    clean(&mut v);
    // A large first write never uses inline data.
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &pattern(MAX_INLINE + 1, 4)).unwrap();
    assert_eq!(v.getattr(g).unwrap().blocks, 1);
    // Nor does a small write into a file that already has blocks.
    let h = v.create(root, b"h", 0o644).unwrap();
    v.write_at(h, 8192, b"far").unwrap();
    v.write_at(h, 0, b"near").unwrap();
    assert_eq!(v.getattr(h).unwrap().blocks, 2);
    clean(&mut v);
}

#[test]
fn truncate_shrinks_extends_and_converts_inline_data() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    let data = pattern(800, 5);
    v.write_at(f, 0, &data).unwrap();
    v.truncate(f, 10).unwrap();
    assert_eq!(read_all(&mut v, f), &data[..10]);
    clean(&mut v);
    v.truncate(f, 1500).unwrap();
    let mut want = data[..10].to_vec();
    want.resize(1500, 0);
    assert_eq!(read_all(&mut v, f), want);
    assert_eq!(v.getattr(f).unwrap().blocks, 0);
    clean(&mut v);
    v.truncate(f, 10_000).unwrap();
    want.resize(10_000, 0);
    assert_eq!(read_all(&mut v, f), want);
    assert_eq!(v.getattr(f).unwrap().blocks, 1);
    clean(&mut v);
    // To zero and back: an empty file, then inline again.
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, b"hello").unwrap();
    v.truncate(g, 0).unwrap();
    assert_eq!(v.getattr(g).unwrap().size, 0);
    clean(&mut v);
    v.write_at(g, 0, b"again").unwrap();
    assert_eq!(read_all(&mut v, g), b"again");
    assert_eq!(v.getattr(g).unwrap().blocks, 0);
    clean(&mut v);
}

#[test]
fn fallocate_and_seek_work_on_inline_files() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    let data = pattern(600, 6);
    v.write_at(f, 0, &data).unwrap();
    assert_eq!(v.seek_data(f, 100).unwrap(), 100);
    assert_eq!(v.seek_hole(f, 100).unwrap(), 600);
    assert_eq!(v.seek_data(f, 600), Err(NxfsError::NoSuchOffset));
    // Preallocation needs block mappings: the data moves to a block.
    v.fallocate(f, FALLOC_KEEP_SIZE, 0, 3 * 4096).unwrap();
    assert_eq!(read_all(&mut v, f), data);
    assert_eq!(v.getattr(f).unwrap().blocks, 3);
    clean(&mut v);
    // Punching a hole in an inline file.
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &data).unwrap();
    v.fallocate(g, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 100, 50)
        .unwrap();
    let mut want = data.clone();
    want[100..150].fill(0);
    assert_eq!(read_all(&mut v, g), want);
    clean(&mut v);
}

#[test]
fn snapshots_keep_the_old_inline_content() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    v.write_at(f, 0, b"before").unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    v.write_at(f, 0, b"AFTER!").unwrap();
    v.write_at(f, 3000, b"grown").unwrap();
    let sr = v.root_in(snap).unwrap();
    let sf = v.lookup_in(snap, sr, b"s").unwrap();
    let mut b = vec![0u8; 6];
    assert_eq!(v.read_at_in(snap, sf, 0, &mut b).unwrap(), 6);
    assert_eq!(&b, b"before");
    clean(&mut v);
    v.delete_subvol(snap).unwrap();
    v.unlink(root, b"s").unwrap();
    clean(&mut v);
}

#[test]
fn the_boot_reader_reads_inline_files() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let f = v.create(root, b"cfg", 0o644).unwrap();
    let data = pattern(1234, 7);
    v.write_at(f, 0, &data).unwrap();
    let dev = v.unmount().unwrap();
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    let bf = b.lookup(b"/cfg", &mut sc).unwrap();
    let mut got = vec![0u8; 1234];
    assert_eq!(b.read(&bf, 0, &mut got, &mut sc).unwrap(), 1234);
    assert!(got == data);
}

#[test]
fn without_the_feature_small_files_use_a_block() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"s", 0o644).unwrap();
    v.write_at(f, 0, b"tiny").unwrap();
    assert_eq!(v.getattr(f).unwrap().blocks, 1);
    clean(&mut v);
}

#[test]
fn format_features_takes_only_what_it_knows() {
    let ok = Volume::format_features(
        MemoryDisk::new(4096),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_LZ4 | WITH_INLINE | super::format::WITH_BASIC,
    );
    assert!(ok.is_ok());
    let bad = Volume::format_features(MemoryDisk::new(4096), UUID, HKEY, (1000, 0), 1024, 1 << 3);
    assert!(matches!(bad, Err(NxfsError::Invalid)));
}

#[test]
fn many_small_files_take_no_data_blocks() {
    let mut v = ivol();
    let root = v.root().unwrap();
    let used0 = v.statfs().1;
    for n in 0..200u32 {
        let name = alloc::format!("f{n}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &pattern(100 + (n as usize % 7) * 100, n as u8))
            .unwrap();
    }
    let used = v.statfs().1 - used0;
    // Metadata only: far fewer blocks than one per file.
    assert!(used < 100, "200 small files used {used} blocks");
    clean(&mut v);
}
