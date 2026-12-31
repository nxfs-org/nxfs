// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `write_cached_pieces`: scattered parts of a file written in one transaction.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::fallible::test_fail_allocations;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::review4_tests::Rng;
use super::store::TEST_CHECK_FULL;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;
const B: u64 = BLOCK as u64;

fn pieces(at: &[(u64, u64)]) -> Vec<Piece> {
    let piece = |&(block, blocks): &(u64, u64)| Piece {
        off: block * B,
        len: blocks * B,
    };
    at.iter().map(piece).collect()
}

fn read(v: &mut Vol, f: InodeRef) -> Vec<u8> {
    let mut b = vec![0xEE; v.getattr(f).unwrap().size as usize + 1];
    let n = v.read_at(f, 0, &mut b).unwrap();
    b.truncate(n);
    b
}

/// What a file holds after `data` was written at `off`.
fn put(file: &mut Vec<u8>, off: u64, data: &[u8]) {
    let (from, to) = (off as usize, off as usize + data.len());
    if file.len() < to {
        file.resize(to, 0);
    }
    file[from..to].copy_from_slice(data);
}

/// The first `n` pieces in the model.
fn put_pieces(file: &mut Vec<u8>, pieces: &[Piece], data: &[u8]) {
    let mut at = 0;
    for p in pieces {
        put(file, p.off, &data[at..at + p.len as usize]);
        at += p.len as usize;
    }
}

fn attrs(sec: u64) -> SetAttr {
    SetAttr {
        mtime: Some((sec, 7)),
        ctime: Some((sec, 8)),
        ..SetAttr::default()
    }
}

#[test]
fn scattered_blocks_are_written_in_one_step() {
    let mut v = vol(16384, 4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut file = vec![1; 1000 * BLOCK];
    v.write_at(f, 0, &file).unwrap();
    v.sync().unwrap();
    let blocks = v.getattr(f).unwrap().blocks;
    let p = pieces(&(0..64).map(|k| (3 + 15 * k, 1 + k % 3)).collect::<Vec<_>>());
    let len: u64 = p.iter().map(|p| p.len).sum();
    let data: Vec<u8> = (0..len).map(|k| (k / 7) as u8).collect();
    let (i, n) = v
        .write_cached_pieces(f, &p, &data, &attrs(5000), false)
        .unwrap();
    assert_eq!(n, p.len());
    assert_eq!((i.mtime, i.ctime), ((5000, 7), (5000, 8)));
    assert_eq!((i.size, i.blocks), (file.len() as u64, blocks));
    put_pieces(&mut file, &p, &data);
    assert!(read(&mut v, f) == file);
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert!(read(&mut v, f) == file);
    clean(&mut v);
}

/// What cannot go with others is written alone, as `write_cached` does it.
#[test]
fn pieces_that_do_not_fit_together_are_written_one_by_one() {
    let mut v = vol(8192, 4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut file = vec![1; 20 * BLOCK + 100];
    v.write_at(f, 0, &file).unwrap();
    v.fallocate(f, FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE, 8 * B, 4 * B)
        .unwrap();
    v.fallocate(f, 0, 8 * B, 2 * B).unwrap();
    file[8 * BLOCK..12 * BLOCK].fill(0);
    let a = SetAttr::default();
    let mut p = pieces(&[(0, 1), (2, 1), (8, 1), (11, 1), (13, 1)]);
    // The end of the file, which is not at a block, and what is behind it.
    p.push(Piece {
        off: 20 * B,
        len: 100,
    });
    p.extend(pieces(&[(30, 1), (32, 1)]));
    let len: u64 = p.iter().map(|p| p.len).sum();
    let data: Vec<u8> = (0..len).map(|k| (k % 251) as u8).collect();
    let (mut done, mut at, mut steps) = (0, 0, Vec::new());
    while done < p.len() {
        let (_, n) = v
            .write_cached_pieces(f, &p[done..], &data[at..], &a, false)
            .unwrap();
        put_pieces(&mut file, &p[done..done + n], &data[at..]);
        assert!(read(&mut v, f) == file, "after {steps:?}, {n}");
        at += p[done..done + n]
            .iter()
            .map(|p| p.len as usize)
            .sum::<usize>();
        done += n;
        steps.push(n);
    }
    assert_eq!(steps, [2, 1, 2, 1, 1, 1]);
    clean(&mut v);

    let mut call =
        |p: &[Piece], data: &[u8]| v.write_cached_pieces(f, p, data, &a, false).map(|(_, n)| n);
    let one = vec![2; 4 * BLOCK];
    assert_eq!(call(&[], &one), Err(NxfsError::Invalid));
    assert_eq!(
        call(&pieces(&[(1, 0), (2, 1)]), &one),
        Err(NxfsError::Invalid)
    );
    // Fewer bytes than the pieces have.
    let two = pieces(&[(1, 1), (3, 1)]);
    assert_eq!(call(&two, &one[..BLOCK + 5]), Err(NxfsError::Invalid));
    assert_eq!(call(&two, &one[..5]), Err(NxfsError::Invalid));
    // Not in order, or one over the other: never in one step.
    assert_eq!(call(&pieces(&[(3, 1), (1, 1)]), &one), Ok(1));
    assert_eq!(call(&pieces(&[(1, 2), (2, 1)]), &one), Ok(1));
    let huge = Piece {
        off: u64::MAX - B + 1,
        len: B,
    };
    assert_eq!(call(&[two[0], huge], &one), Ok(1));
    assert_eq!(call(&[huge], &one), Err(NxfsError::FileTooLarge));
    clean(&mut v);
}

#[test]
fn random_pieces_match_a_model() {
    TEST_CHECK_FULL.with(|c| c.set(true));
    let (mut together, mut alone) = (0, 0);
    for seed in 0..12 {
        let mut r = Rng(seed);
        let features = WITH_LZ4 | if seed % 2 == 0 { WITH_INLINE } else { 0 };
        let disk = MemoryDisk::new(32768);
        let mut v =
            Volume::format_features(disk, [7; 16], [9; 16], (1000, 0), 4096, features).unwrap();
        let root = v.root().unwrap();
        let live = v.store.selected();
        let f = v.create(root, b"f", 0o644).unwrap();
        let mut file = Vec::new();
        let mut old: Vec<(u64, Vec<u8>)> = Vec::new();
        for step in 0..250u64 {
            let any = |r: &mut Rng, blocks: u64| (r.below(700), 1 + r.below(blocks));
            match r.below(20) {
                0 | 1 => {
                    let (off, len) = (r.below(700 * B), 1 + r.below(30 * B) as usize);
                    let data = vec![step as u8; len];
                    let mut at = 0;
                    while at < len {
                        at += v.write_at(f, off + at as u64, &data[at..]).unwrap();
                    }
                    put(&mut file, off, &data);
                }
                2 => {
                    let (at, n) = any(&mut r, 60);
                    v.fallocate(f, FALLOC_KEEP_SIZE, at * B, n * B).unwrap();
                }
                3 => {
                    let (at, n) = any(&mut r, 60);
                    v.fallocate(f, FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE, at * B, n * B)
                        .unwrap();
                    let end = file.len().min((at + n) as usize * BLOCK);
                    if (at as usize * BLOCK) < end {
                        file[at as usize * BLOCK..end].fill(0);
                    }
                }
                4 => {
                    let size = r.below(700 * B);
                    v.truncate(f, size).unwrap();
                    file.resize(size as usize, 0);
                }
                5 => v.set_compression(f, r.below(2) == 0).unwrap(),
                6 if old.len() < 4 => {
                    let name = format!("s{step}");
                    old.push((v.snapshot(name.as_bytes(), false).unwrap(), file.clone()));
                }
                7 => {
                    let g = v
                        .create(root, format!("g{step}").as_bytes(), 0o644)
                        .unwrap();
                    let size = file.len() as u64;
                    let mut at = 0;
                    while at < size {
                        at += v.clone_range(f, at, g, at, size - at).unwrap();
                    }
                    assert!(read(&mut v, g) == file);
                }
                8 => v.sync().unwrap(),
                9 if step % 3 == 0 => {
                    clean(&mut v);
                    v = super::audit5_remount(v);
                    assert!(read(&mut v, f) == file, "seed {seed}, step {step}: mounted");
                }
                _ => {
                    let (most, gap) = (1 + r.below(4), 1 + r.below(12));
                    let mut at = r.below(300);
                    let mut p = Vec::new();
                    for _ in 0..1 + r.below(90) {
                        let n = 1 + r.below(most);
                        p.extend(pieces(&[(at, n)]));
                        at += n + r.below(gap);
                    }
                    let last = p.last_mut().unwrap();
                    if r.below(3) == 0 {
                        last.len -= r.below(B);
                    }
                    let len: u64 = p.iter().map(|p| p.len).sum();
                    let salt = r.next();
                    let data: Vec<u8> = match r.below(2) {
                        0 => (0..len).map(|k| (k / 512 + salt) as u8).collect(),
                        _ => (0..len).map(|_| r.next() as u8).collect(),
                    };
                    let (mut done, mut from) = (0, 0);
                    while done < p.len() {
                        let a = attrs(2000 + step);
                        let promised = r.below(4) == 0;
                        let (i, n) = v
                            .write_cached_pieces(f, &p[done..], &data[from..], &a, promised)
                            .unwrap();
                        let now = &p[done..done + n];
                        put_pieces(&mut file, now, &data[from..]);
                        assert_eq!(i.size, file.len() as u64);
                        assert_eq!(i.mtime, (2000 + step, 7));
                        from += now.iter().map(|p| p.len as usize).sum::<usize>();
                        done += n;
                        match n {
                            1 => alone += 1,
                            _ => together += 1,
                        }
                    }
                }
            }
            assert!(read(&mut v, f) == file, "seed {seed}, step {step}");
        }
        clean(&mut v);
        for (id, was) in &old {
            v.select_subvol(*id).unwrap();
            let root = v.root().unwrap();
            let f = v.lookup(root, b"f").unwrap();
            assert!(read(&mut v, f) == *was, "seed {seed}: snapshot {id}");
        }
        v.select_subvol(live).unwrap();
        assert!(read(&mut v, f) == file);
    }
    TEST_CHECK_FULL.with(|c| c.set(false));
    assert!(together > 500 && alone > 500, "{together}, {alone}");
}

/// Without space for all, some or none are written, never a part of one.
#[test]
fn pieces_on_a_full_volume_are_written_or_refused() {
    let (mut refused, mut together) = (0, 0);
    for promised in [false, true] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let mut file = vec![1; 400 * BLOCK];
        v.write_at(f, 0, &file).unwrap();
        let o = v.create(root, b"other", 0o644).unwrap();
        let mut at = 0;
        while v.cached_room() > 250 {
            at += v.write_at(o, at, &[7; 16 * BLOCK]).unwrap() as u64;
        }
        let mut r = Rng(promised as u64);
        for round in 0..60u32 {
            // It keeps what the next rounds write over.
            if round % 8 == 0 {
                let _ = v.snapshot(format!("s{round}").as_bytes(), true);
            }
            // And less room every time.
            at += v.write_at(o, at, &[7; 3 * BLOCK]).unwrap_or(0) as u64;
            let first = r.below(20);
            let p = pieces(
                &(0..64)
                    .map(|k| (first + 5 * k, 1 + k % 2))
                    .collect::<Vec<_>>(),
            );
            let len: u64 = p.iter().map(|p| p.len).sum();
            let data = vec![round as u8 + 10; len as usize];
            match v.write_cached_pieces(f, &p, &data, &SetAttr::default(), promised) {
                Ok((_, n)) => {
                    put_pieces(&mut file, &p[..n], &data);
                    together += usize::from(n > 1);
                }
                Err(e) => {
                    assert_eq!(e, NxfsError::NoSpace);
                    refused += 1;
                    let _ = v.sync();
                }
            }
            assert!(read(&mut v, f) == file, "round {round}");
        }
        clean(&mut v);
        let mut v = super::audit5_remount(v);
        assert!(read(&mut v, f) == file);
    }
    assert!(refused > 0 && together > 0, "{refused}, {together}");
}

/// Memory runs out anywhere in the call: all of the pieces are written, or none.
#[test]
fn pieces_without_memory_are_written_or_not() {
    let mut v = vol(16384, 4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut file = vec![1; 600 * BLOCK];
    v.write_at(f, 0, &file).unwrap();
    v.sync().unwrap();
    let p = pieces(&(0..40).map(|k| (1 + 14 * k, 1 + k % 3)).collect::<Vec<_>>());
    let len: u64 = p.iter().map(|p| p.len).sum();
    let mut failed = Vec::<String>::new();
    for n in 1..2000 {
        let data = vec![n as u8; len as usize];
        test_fail_allocations(n, 1);
        let res = v.write_cached_pieces(f, &p, &data, &SetAttr::default(), false);
        let left = test_fail_allocations(0, 0);
        match res {
            Ok((_, k)) => put_pieces(&mut file, &p[..k], &data),
            Err(e) => failed.push(format!("{n}: {e:?}")),
        }
        assert!(read(&mut v, f) == file, "allocation {n}");
        if n % 16 == 0 {
            v.sync().unwrap();
            clean(&mut v);
        }
        if left > 0 {
            assert!(failed.len() > 3, "{failed:?}");
            clean(&mut v);
            return;
        }
    }
    panic!("never without a failure");
}
