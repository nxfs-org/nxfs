// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Hunt 2 (FUSE front end), at 4a9c5a4: what a mounted volume does when it is full.
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::tests::Rng;
use crate::error::NxfsError;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

/// Write a new file in steps of 64 KiB, as the front end does.
fn put(
    v: &mut Volume<crate::storage::MemoryDisk>,
    name: &str,
    len: usize,
) -> Result<(), NxfsError> {
    let root = v.root()?;
    let f = match v.lookup(root, name.as_bytes()) {
        Ok(f) => f,
        Err(_) => v.create(root, name.as_bytes(), 0o644)?,
    };
    let step = vec![0x5A; 65_536];
    let mut off = 0;
    while off < len {
        let n = step.len().min(len - off);
        v.write_at(f, off as u64, &step[..n])?;
        off += n;
    }
    Ok(())
}

/// `rm` of old files on a full volume, then a new file that is smaller than what
/// was removed. The delete opens a batch, and the check inside a batch neither
/// commits nor reclaims: the write gets ENOSPC until a timed commit.
#[test]
fn space_of_a_deleted_file_is_usable_before_the_timed_commit() {
    let mut bad = Vec::new();
    for seed in 1..=8u64 {
        let mut v = vol(4096, 1024);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let mut rng = Rng(seed);
        let mut good = Vec::new();
        for i in 0..60 {
            let len = 1 + (rng.next() % 900_000) as usize;
            let name = format!("f{i}");
            if put(&mut v, &name, len).is_ok() {
                good.push((name, len));
            }
        }
        v.sync().unwrap(); // the timed commit: nothing is pending now
        let root = v.root().unwrap();
        let mut freed = 0;
        for (name, len) in good.iter().take(6) {
            v.unlink(root, name.as_bytes()).unwrap();
            freed += len / 4096;
        }
        let first = put(&mut v, "new", 400_000);
        v.sync().unwrap();
        let after = put(&mut v, "new", 400_000);
        v.sync().unwrap();
        clean(&mut v);
        if first.is_err() && after.is_ok() {
            bad.push(format!(
                "seed {seed}: {freed} blocks freed, 98 wanted: {first:?}, after a commit Ok"
            ));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}
