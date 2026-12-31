// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Preallocation, unwritten extents, seek_data / seek_hole.

use alloc::vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::{Class, Cost};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const B: u64 = BLOCK as u64;

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    super::audit5_remount(v)
}

fn read(v: &mut Volume<MemoryDisk>, f: InodeRef, off: u64, len: usize) -> alloc::vec::Vec<u8> {
    let mut b = vec![0xEEu8; len];
    let n = v.read_at(f, off, &mut b).unwrap();
    b.truncate(n);
    b
}

#[test]
fn fallocate_reserves_space_and_reads_zeros() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let used0 = v.statfs().1;
    v.fallocate(f, 0, 0, 100 * B).unwrap();
    let a = v.getattr(f).unwrap();
    assert_eq!(a.size, 100 * B);
    assert_eq!(a.blocks, 100);
    assert!(v.statfs().1 >= used0 + 100);
    assert!(
        read(&mut v, f, 0, (100 * B) as usize)
            .iter()
            .all(|&x| x == 0)
    );
    clean(&mut v);
    let mut v = remount(v);
    assert!(read(&mut v, f, 50 * B, 8192).iter().all(|&x| x == 0));
    // Re-preallocating an allocated range allocates nothing.
    let used1 = v.statfs().1;
    v.fallocate(f, 0, 10 * B, 20 * B).unwrap();
    assert_eq!(v.statfs().1, used1);
    clean(&mut v);
}

/// Writes into preallocated space need no data blocks: when the free space
/// left outside the reserve is too small for an ordinary write, the same
/// write into the reserved range succeeds (only metadata is copied).
#[test]
fn writes_into_preallocated_space_need_no_data_blocks() {
    let mut v = vol(1024, 256);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, 64 * B).unwrap();
    let g = v.create(root, b"filler", 0o644).unwrap();
    let mut n = 0u64;
    while v.write_at(g, n * 8192, &[1u8; 4096]).is_ok() {
        n += 1;
    }
    let k = 32;
    assert_eq!(
        v.write_at(g, 1 << 30, &vec![2u8; (k * B) as usize]),
        Err(NxfsError::NoSpace),
        "an ordinary {k}-block write does not fit"
    );
    let used = v.statfs().1;
    v.write_at(f, 0, &vec![7u8; (k * B) as usize]).unwrap();
    assert!(
        v.statfs().1 <= used + 16,
        "conversion must not allocate data blocks"
    );
    let d = read(&mut v, f, 0, (64 * B) as usize);
    assert!(d[..(k * B) as usize].iter().all(|&x| x == 7));
    assert!(d[(k * B) as usize..].iter().all(|&x| x == 0));
    clean(&mut v);
    let mut v = remount(v);
    assert_eq!(read(&mut v, f, 0, 4), vec![7u8; 4]);
    v.write_at(f, 63 * B + 100, &[9u8; 50]).unwrap();
    assert_eq!(read(&mut v, f, 63 * B + 100, 3), vec![9u8; 3]);
    clean(&mut v);
}

#[test]
fn keep_size_preallocation_past_eof() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[5u8; 6000]).unwrap();
    v.fallocate(f, FALLOC_KEEP_SIZE, 0, 50 * B).unwrap();
    assert_eq!(v.getattr(f).unwrap().size, 6000);
    assert_eq!(v.getattr(f).unwrap().blocks, 50);
    clean(&mut v); // prealloc past EOF and straddling EOF are valid
    // Growing over it keeps the reservation and reads zeros.
    v.truncate(f, 30 * B).unwrap();
    assert_eq!(v.getattr(f).unwrap().blocks, 50);
    let d = read(&mut v, f, 0, (30 * B) as usize);
    assert!(d[..6000].iter().all(|&x| x == 5));
    assert!(d[6000..].iter().all(|&x| x == 0));
    // A shrink frees preallocation past the new size (tail).
    v.truncate(f, 2 * B).unwrap();
    assert_eq!(v.getattr(f).unwrap().blocks, 2);
    clean(&mut v);
}

#[test]
fn keep_size_preallocation_finishes_a_pending_tail_first() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    for i in (0..200u64).rev() {
        v.write_at(f, i * 2 * B, &[3u8; 4096]).unwrap();
    }
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v.truncate(f, B).unwrap(); // leaves a marked tail
    v.fallocate(f, FALLOC_KEEP_SIZE, 0, 100 * B).unwrap();
    v.sync().unwrap();
    assert!(!v.store.mark_has(FIRST_SUBVOL, f.ino).unwrap());
    assert_eq!(v.getattr(f).unwrap().blocks, 100);
    clean(&mut v);
}

#[test]
fn punch_hole_and_zero_range() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[6u8; (20 * B) as usize]).unwrap();
    // Punch an unaligned range: whole blocks freed, edges zeroed.
    v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 2 * B + 100, 5 * B)
        .unwrap();
    let a = v.getattr(f).unwrap();
    assert_eq!(a.size, 20 * B);
    assert!(a.blocks < 20, "whole blocks deallocated ({})", a.blocks);
    let d = read(&mut v, f, 0, (20 * B) as usize);
    assert!(d[..(2 * B + 100) as usize].iter().all(|&x| x == 6));
    assert!(
        d[(2 * B + 100) as usize..(7 * B + 100) as usize]
            .iter()
            .all(|&x| x == 0)
    );
    assert!(d[(7 * B + 100) as usize..].iter().all(|&x| x == 6));
    // Zero range: reads zero, stays allocated; extends the size.
    v.fallocate(f, FALLOC_ZERO_RANGE, 15 * B, 10 * B).unwrap();
    let a = v.getattr(f).unwrap();
    assert_eq!(a.size, 25 * B);
    let d = read(&mut v, f, 15 * B, (10 * B) as usize);
    assert!(d.iter().all(|&x| x == 0));
    assert_eq!(
        v.fallocate(f, FALLOC_PUNCH_HOLE, 0, B),
        Err(NxfsError::NotSupported),
        "punch requires KEEP_SIZE"
    );
    assert_eq!(v.fallocate(f, 0, 0, 0), Err(NxfsError::Invalid));
    clean(&mut v);
    let mut v = remount(v);
    assert_eq!(read(&mut v, f, 0, 4), vec![6u8; 4]);
    clean(&mut v);
}

#[test]
fn seek_data_and_seek_hole() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; (2 * B) as usize]).unwrap(); // data 0..2
    v.fallocate(f, 0, 10 * B, 3 * B).unwrap(); // unwritten 10..13
    v.write_at(f, 13 * B, &[2u8; 100]).unwrap(); // data 13
    let size = v.getattr(f).unwrap().size;
    assert_eq!(v.seek_data(f, 0).unwrap(), 0);
    assert_eq!(v.seek_data(f, 100).unwrap(), 100);
    assert_eq!(v.seek_hole(f, 0).unwrap(), 2 * B);
    assert_eq!(
        v.seek_data(f, 2 * B).unwrap(),
        13 * B,
        "unwritten is not data"
    );
    assert_eq!(v.seek_hole(f, 13 * B).unwrap(), size, "EOF is a hole");
    assert_eq!(v.seek_hole(f, 11 * B).unwrap(), 11 * B);
    assert_eq!(v.seek_data(f, size), Err(NxfsError::NoSuchOffset));
    assert_eq!(v.seek_hole(f, size), Err(NxfsError::NoSuchOffset));
}

#[test]
fn fsck_rejects_checksums_on_unwritten_blocks() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, 4 * B).unwrap();
    clean(&mut v);
    let (_, val) = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    assert_eq!(e.kind, EXT_PREALLOC);
    v.store.begin().unwrap();
    v.store.csum_insert(e.disk_start, &[1]).unwrap();
    v.store.commit((1, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("unwritten")),
        "{:#?}",
        r.problems
    );
}

/// Unlinking a file frees its preallocated blocks too.
#[test]
fn unlink_frees_preallocated_blocks() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 5000]).unwrap();
    v.fallocate(f, FALLOC_KEEP_SIZE, 0, 64 * B).unwrap();
    v.fallocate(f, 0, 100 * B, 10 * B).unwrap();
    v.write_at(f, 105 * B, &[2u8; 100]).unwrap();
    v.unlink(root, b"f").unwrap();
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

/// In one batched transaction, preallocate, convert the
/// first block in place, overwrite it, then truncate (or unlink): no data
/// extent may stay allocated with no mapping item.
#[test]
fn batched_prealloc_convert_overwrite_truncate_leaks_nothing() {
    for unlink in [false, true] {
        let mut v = vol(4096, 1024);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 256,
        })
        .unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"pre", 0o644).unwrap();
        v.fallocate(f, 0, 0, 16384).unwrap();
        v.write_at(f, 0, &[0x11; 4096]).unwrap();
        v.write_at(f, 0, &[0x22; 4096]).unwrap();
        if unlink {
            v.unlink(root, b"pre").unwrap();
        } else {
            v.truncate(f, 0).unwrap();
        }
        v.sync().unwrap();
        clean(&mut v);
        let v = remount(v);
        let mut v = v;
        clean(&mut v);
    }
}

/// ZERO_RANGE past EOF on a range with partial edge blocks
/// allocates every block of the range, so writes there cannot fail for
/// lack of space afterwards.
#[test]
fn zero_range_past_eof_allocates_partial_edge_blocks() {
    for (off, len, blocks) in [(0u64, 6000u64, 2u64), (500, 1000, 1), (5000, 10_000, 3)] {
        let mut v = vol(1024, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"z", 0o644).unwrap();
        v.fallocate(f, FALLOC_ZERO_RANGE, off, len).unwrap();
        let a = v.getattr(f).unwrap();
        assert_eq!((a.size, a.blocks), (off + len, blocks), "range {off}+{len}");
        // Fill the volume, then write over the whole range.
        let g = v.create(root, b"fill", 0o644).unwrap();
        let mut o = 0;
        while v.write_at(g, o, &[1u8; 4096]).is_ok() {
            o += 4096;
        }
        v.write_at(f, off, &vec![9u8; len as usize])
            .unwrap_or_else(|e| panic!("range {off}+{len}: {e:?}"));
        clean(&mut v);
    }
}

/// File block of the first preallocated extent of `f` with at least `n`
/// blocks (the auditor's setup: offsets are relative to it).
fn prealloc_run(v: &mut Volume<MemoryDisk>, f: InodeRef, n: u64) -> u64 {
    let items = v
        .store
        .range(
            SV,
            Key::new(f.ino, T_EXTENT_DATA, 0),
            Key::new(f.ino, T_EXTENT_DATA + 1, 0),
            usize::MAX,
        )
        .unwrap();
    for (k, val) in items {
        let e = FileExtent::decode(&val).unwrap();
        if e.kind == EXT_PREALLOC && e.lblocks() >= n {
            return k.offset / B;
        }
    }
    panic!("no preallocated extent of {n} blocks");
}

/// Per call, single device: one unaligned PUNCH_HOLE or
/// ZERO_RANGE over a preallocated extent frees whole blocks and converts a
/// partial edge block in the same transaction. The reference the
/// conversion adds belongs to its piece only; fsck stays clean through
/// later punches and truncation, and the data reads back.
#[test]
fn unaligned_punch_and_zero_over_preallocation_keep_refcounts() {
    let cases: [(u32, u64, u64); 6] = [
        (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 3 * B, 4 * B + 512),
        (FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE, 3 * B, 4 * B + 512),
        (
            FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
            2 * B + 512,
            5 * B - 512,
        ),
        (
            FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
            2 * B + 512,
            5 * B - 512,
        ),
        (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 2 * B + 512, 5 * B),
        (FALLOC_ZERO_RANGE, 2 * B + 512, 5 * B),
    ];
    for (mode, off, len) in cases {
        let mut v = vol(2048, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.fallocate(f, 0, 0, 64 * B).unwrap();
        let base = prealloc_run(&mut v, f, 12) * B;
        v.fallocate(f, mode, base + off, len).unwrap();
        let r = v.check();
        assert!(r.ok(), "mode {mode:#x} {off}+{len}: {:#?}", r.problems);
        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, base, 3 * B)
            .unwrap();
        let r = v.check();
        assert!(
            r.ok(),
            "mode {mode:#x} {off}+{len}, after punch: {:#?}",
            r.problems
        );
        v.truncate(f, 0).unwrap();
        clean(&mut v);
    }
}

/// Batched, single device: a sequence that once went wrong. A
/// zero range splits a preallocated extent, a write converts a block of
/// the right piece, a second zero range empties the left piece; after
/// sync and further punches, the live block still reads back and fsck is
/// clean (it was a use-after-free).
#[test]
fn batched_split_convert_and_zero_never_frees_live_blocks() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, 64 * B).unwrap();
    let b = prealloc_run(&mut v, f, 12) * B;
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let zr = FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE;
    v.fallocate(f, zr, b + 3 * B, 3 * B).unwrap();
    v.write_at(f, b + 7 * B, &[0x77; 4096]).unwrap();
    v.fallocate(f, zr, b, 3 * B).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    v.set_durability(Durability::PerCall).unwrap();
    let ph = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    v.fallocate(f, ph, b + 6 * B, B).unwrap();
    v.fallocate(f, ph, b + 8 * B, 4 * B).unwrap();
    clean(&mut v);
    assert_eq!(read(&mut v, f, b + 7 * B, 4096), vec![0x77; 4096]);
    let mut v = remount(v);
    assert_eq!(read(&mut v, f, b + 7 * B, 4096), vec![0x77; 4096]);
    clean(&mut v);
}

/// Random preallocate, punch, zero-range, write and
/// truncate operations at byte-granular (mostly unaligned) offsets on a
/// single device, per call and truly batched (6 operations per commit).
/// The file reads back as the model after every operation; fsck is clean
/// after every commit and after remount.
#[test]
fn random_unaligned_prealloc_operations_keep_the_volume_consistent() {
    for batched in [false, true] {
        for seed in [1u64, 2, 3] {
            let mut rng = super::tests::Rng(0xA2_0001 ^ seed ^ (batched as u64) << 16);
            let mut v = vol(4096, 1024);
            if batched {
                v.set_durability(Durability::Batched {
                    max_dirty_nodes: 1 << 20,
                })
                .unwrap();
            }
            let root = v.root().unwrap();
            let f = v.create(root, b"f", 0o644).unwrap();
            let mut model: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
            let span = 40 * B;
            for step in 0..150u32 {
                let off = rng.below(span);
                let len = 1 + rng.below(8 * B);
                let end = (off + len) as usize;
                let o = off as usize;
                match rng.below(6) {
                    0 => {
                        let keep = rng.below(2) == 0;
                        let mode = if keep { FALLOC_KEEP_SIZE } else { 0 };
                        v.fallocate(f, mode, off, len).unwrap();
                        if !keep && model.len() < end {
                            model.resize(end, 0);
                        }
                    }
                    1 => {
                        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, off, len)
                            .unwrap();
                        let e = end.min(model.len());
                        if o < e {
                            model[o..e].fill(0);
                        }
                    }
                    2 => {
                        let keep = rng.below(2) == 0;
                        let mode = FALLOC_ZERO_RANGE | if keep { FALLOC_KEEP_SIZE } else { 0 };
                        v.fallocate(f, mode, off, len).unwrap();
                        if !keep && model.len() < end {
                            model.resize(end, 0);
                        }
                        let e = end.min(model.len());
                        if o < e {
                            model[o..e].fill(0);
                        }
                    }
                    3 | 4 => {
                        let fill = (step as u8).wrapping_mul(29) | 1;
                        v.write_at(f, off, &alloc::vec![fill; len as usize])
                            .unwrap();
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[o..end].fill(fill);
                    }
                    _ => {
                        let sz = rng.below(span) as usize;
                        v.truncate(f, sz as u64).unwrap();
                        model.resize(sz, 0);
                    }
                }
                let a = v.getattr(f).unwrap();
                assert_eq!(
                    a.size,
                    model.len() as u64,
                    "seed {seed} batched {batched} step {step}"
                );
                let got = read(&mut v, f, 0, model.len());
                assert!(got == model, "seed {seed} batched {batched} step {step}");
                if !batched || step % 6 == 5 {
                    v.sync().unwrap();
                    let r = v.check();
                    assert!(
                        r.ok(),
                        "seed {seed} batched {batched} step {step}: {:#?}",
                        r.problems
                    );
                }
            }
            v.sync().unwrap();
            clean(&mut v);
            let mut v = remount(v);
            clean(&mut v);
            assert!(read(&mut v, f, 0, model.len()) == model);
        }
    }
}

/// All runs of a file, as FIEMAP asks for them.
fn runs(v: &mut Volume<MemoryDisk>, f: InodeRef) -> alloc::vec::Vec<FileRun> {
    let mut all = alloc::vec::Vec::new();
    let mut off = 0;
    while let Some(run) = v.next_run(f, off).unwrap() {
        assert!(run.start + run.len > off, "no progress at {off}: {run:?}");
        off = run.start + run.len;
        all.push(run);
    }
    all
}

/// What `next_run` names as the place of a block holds what a read returns.
fn runs_hold_the_data(v: &mut Volume<MemoryDisk>, f: InodeRef) {
    let blocks = v.getattr(f).unwrap().size.div_ceil(B);
    let runs = runs(v, f);
    for fb in 0..blocks {
        let seen = read(v, f, fb * B, BLOCK);
        let run = runs
            .iter()
            .find(|r| r.start <= fb * B && fb * B < r.start + r.len);
        match run {
            Some(r) if !r.unwritten => {
                let at = (r.device.unwrap() + fb * B - r.start) / B;
                let mut raw = [0u8; BLOCK];
                v.store.dev.read_block(at, &mut raw).unwrap();
                assert_eq!(raw[..seen.len()], seen[..], "block {fb}");
            }
            _ => assert!(seen.iter().all(|&x| x == 0), "block {fb}: {run:?}"),
        }
    }
}

#[test]
fn next_run_names_holes_prealloc_and_the_place_on_the_device() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    assert_eq!(v.next_run(f, 0).unwrap(), None);
    v.write_at(f, 4 * B, &vec![1; 3 * BLOCK]).unwrap();
    v.fallocate(f, 0, 16 * B, 4 * B).unwrap();
    v.write_at(f, 40 * B, &vec![2; BLOCK + 100]).unwrap();
    v.sync().unwrap();
    let all = runs(&mut v, f);
    let shape: alloc::vec::Vec<_> = all
        .iter()
        .map(|r| (r.start / B, r.len / B, r.unwritten, r.shared))
        .collect();
    assert_eq!(
        shape,
        [
            (4, 3, false, false),
            (16, 4, true, false),
            (40, 2, false, false)
        ]
    );
    assert!(
        all.iter()
            .all(|r| !r.compressed && !r.encrypted && r.device.is_some())
    );
    // From the middle of a run: the rest of it.
    let mid = v.next_run(f, 5 * B + 7).unwrap().unwrap();
    assert_eq!((mid.start, mid.len), (5 * B, 2 * B));
    assert_eq!(mid.device, all[0].device.map(|d| d + B));
    assert_eq!(v.next_run(f, 42 * B).unwrap(), None);
    assert_eq!(v.next_run(f, u64::MAX).unwrap(), None);
    runs_hold_the_data(&mut v, f);
    assert!(matches!(v.next_run(root, 0), Err(NxfsError::Invalid)));
}

#[test]
fn next_run_tells_shared_blocks_from_others() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    let data: alloc::vec::Vec<u8> = (0..16 * BLOCK).map(|i| (i / 97) as u8).collect();
    v.write_at(f, 0, &data).unwrap();
    v.sync().unwrap();
    // The middle only: what is shared is counted for the extent as a whole.
    assert_eq!(v.clone_range(f, 4 * B, g, 0, 8 * B).unwrap(), 8 * B);
    v.sync().unwrap();
    let shape: alloc::vec::Vec<_> = runs(&mut v, f)
        .iter()
        .map(|r| (r.start / B, r.len / B, r.shared))
        .collect();
    assert_eq!(shape, [(0, 16, true)]);
    let other = runs(&mut v, g);
    assert!(other.iter().all(|r| r.shared));
    assert_eq!(
        other[0].device,
        v.next_run(f, 4 * B).unwrap().unwrap().device
    );
    runs_hold_the_data(&mut v, f);
    runs_hold_the_data(&mut v, g);

    v.unlink(root, b"g").unwrap();
    v.sync().unwrap();
    assert!(runs(&mut v, f).iter().all(|r| !r.shared));
    // A snapshot shares all that is older than it.
    v.snapshot(b"s", true).unwrap();
    v.write_at(f, 0, &data[..BLOCK]).unwrap();
    v.sync().unwrap();
    let after = runs(&mut v, f);
    assert!(!after[0].shared && after[0].len == B);
    assert!(after[1..].iter().all(|r| r.shared));
    runs_hold_the_data(&mut v, f);
    clean(&mut v);
}

/// An extent that a truncate could not cut ends at the end of the file.
#[test]
fn next_run_ends_where_the_file_ends() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![3; 10 * BLOCK]).unwrap();
    v.sync().unwrap();
    // As `truncate_setattr` leaves it when there is no room to cut the extent.
    v.grouped(Class::Adding, Cost::items(4, 1), |v| {
        let mut i = v.inode(f.ino)?;
        i.size = B + 5;
        v.store.mark_set(v.store.selected(), f.ino)?;
        v.put_inode(f.ino, &mut i)
    })
    .unwrap();
    let all = runs(&mut v, f);
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].start, all[0].len), (0, 2 * B));
    assert_eq!(v.next_run(f, 2 * B).unwrap(), None);
}

#[test]
fn next_run_of_small_and_compressed_files() {
    let mut v = Volume::format_features(
        MemoryDisk::new(4096),
        super::tests::UUID,
        super::tests::HKEY,
        (1000, 0),
        1024,
        WITH_INLINE | WITH_LZ4,
    )
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"small", 0o644).unwrap();
    v.write_at(f, 0, b"twelve bytes").unwrap();
    let run = v.next_run(f, 3).unwrap().unwrap();
    assert_eq!((run.start, run.len, run.device), (0, 12, None));
    assert_eq!(v.next_run(f, 12).unwrap(), None);

    let g = v.create(root, b"g", 0o644).unwrap();
    v.set_compression(g, true).unwrap();
    v.write_at(g, 0, &vec![7; 64 * BLOCK]).unwrap();
    v.sync().unwrap();
    let all = runs(&mut v, g);
    assert!(all.iter().all(|r| r.compressed && r.device.is_some()));
    assert_eq!(all.iter().map(|r| r.len).sum::<u64>(), 64 * B);
    // A place inside a compressed extent has no address: the whole extent.
    let mid = v.next_run(g, 5 * B).unwrap().unwrap();
    assert_eq!(mid, all[0]);
}

/// A truncate to the size that the file has frees what is preallocated behind the end,
/// and a longer file keeps it.
#[test]
fn a_truncate_to_the_same_size_frees_preallocated_blocks_behind_it() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    for size in [5 * B, 5 * B + 7, 0] {
        v.truncate(f, 0).unwrap();
        v.fallocate(f, FALLOC_KEEP_SIZE, 0, 10 * B).unwrap();
        let data = vec![7; size as usize];
        v.write_at(f, 0, &data).unwrap();
        assert_eq!(v.getattr(f).unwrap().blocks, 10);
        v.truncate(f, size).unwrap();
        assert_eq!(v.getattr(f).unwrap().blocks, size.div_ceil(B), "{size}");
        assert!(read(&mut v, f, 0, 11 * BLOCK) == data);
        clean(&mut v);
        v.fallocate(f, FALLOC_KEEP_SIZE, 6 * B, 4 * B).unwrap();
        v.truncate(f, 8 * B).unwrap();
        assert_eq!(v.getattr(f).unwrap().blocks, size.div_ceil(B) + 4);
        clean(&mut v);
    }
}

/// A truncate frees many extents later, step by step. Until then they are not shown.
#[test]
fn runs_that_a_truncate_has_cut_off_are_not_shown() {
    for deleted in [false, true] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        v.reclaim_on_request = true;
        let f = v.create(root, b"f", 0o644).unwrap();
        for k in 0..400 {
            v.write_at(f, 2 * k * B, &[1; BLOCK]).unwrap();
        }
        if deleted {
            v.open(f).unwrap();
            v.unlink(root, b"f").unwrap();
        }
        v.truncate(f, 0).unwrap();
        assert!(v.getattr(f).unwrap().blocks > 0, "nothing is left to free");
        assert_eq!(v.next_run(f, 0).unwrap(), None);
        v.write_at(f, 3 * B, &[2; BLOCK]).unwrap();
        let run = v.next_run(f, 0).unwrap().unwrap();
        assert_eq!((run.start, run.len), (3 * B, B));
        assert_eq!(v.next_run(f, 4 * B).unwrap(), None);
        // What is reserved behind the end is the file's.
        v.fallocate(f, FALLOC_KEEP_SIZE, 10 * B, B).unwrap();
        let run = v.next_run(f, 4 * B).unwrap().unwrap();
        assert_eq!((run.start, run.len, run.unwritten), (10 * B, B, true));
        assert_eq!(v.next_run(f, 11 * B).unwrap(), None);
    }
}
