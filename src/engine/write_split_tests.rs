// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! G7b: a write bigger than `WRITE_TXN_BLOCKS` is split into bounded
//! transactions, and a later piece that fails gives a short write.

use alloc::vec;
use alloc::vec::Vec;

use super::fs::*;
use super::fs_tests::{clean, vol};
use crate::error::NxfsError;
use crate::storage::BLOCK_SIZE;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn a_huge_write_commits_in_bounded_pieces() {
    let mut v = vol(16_384, 4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"big", 0o644).unwrap();
    let off = 1000u64;
    let len = (2 * WRITE_TXN_BLOCKS as usize + 100) * BLOCK_SIZE + 77;
    let data = pattern(len);
    let g0 = v.store.generation();
    assert_eq!(v.write_at(f, off, &data).unwrap(), len);
    // Three pieces at least: one commit each.
    assert!(v.store.generation() >= g0 + 3, "the write was not split");
    let mut back = vec![0u8; len];
    assert_eq!(v.read_at(f, off, &mut back).unwrap(), len);
    assert!(back == data, "content differs after a split write");
    assert_eq!(v.getattr(f).unwrap().size, off + len as u64);
    clean(&mut v);
}

#[test]
fn a_small_write_is_still_one_transaction() {
    let mut v = vol(8192, 4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let g0 = v.store.generation();
    let len = WRITE_TXN_BLOCKS as usize * BLOCK_SIZE;
    v.write_at(f, 0, &pattern(len)).unwrap();
    assert_eq!(v.store.generation(), g0 + 1);
    clean(&mut v);
}

#[test]
fn a_huge_write_that_runs_out_of_space_is_short() {
    // Room for the first piece, and for a part of the second one.
    let mut v = vol(6000, 2048);
    let root = v.root().unwrap();
    let f = v.create(root, b"big", 0o644).unwrap();
    let len = 2 * WRITE_TXN_BLOCKS as usize * BLOCK_SIZE;
    let data = pattern(len);
    let n = v.write_at(f, 0, &data).unwrap();
    let first = WRITE_TXN_BLOCKS as usize * BLOCK_SIZE;
    assert!(n >= first && n < len, "short write: {n}");
    assert_eq!(v.getattr(f).unwrap().size, n as u64);
    let mut back = vec![0u8; n];
    v.read_at(f, 0, &mut back).unwrap();
    assert!(back[..] == data[..n]);
    clean(&mut v);
    // Nothing written at all is still an error.
    assert_eq!(
        v.write_at(f, n as u64, &data).unwrap_err(),
        NxfsError::NoSpace
    );
    clean(&mut v);
}
