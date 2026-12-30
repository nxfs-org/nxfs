// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! One call on many extents (hole punch, zero range, clone) works in bounded
//! transactions: it needs little memory and little space at a time, and a
//! full volume does not lose the other calls of the batch.

use crate::engine::fs::{Class, Cost};
use alloc::vec;
use alloc::vec::Vec;

use super::crash_tests::CrashDisk;
use super::fs::{
    Durability, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, InodeRef, Strip, Volume,
};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const B: u64 = 4096;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;

const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 100_000,
};

/// Two files of `n` blocks of `1` and `2`, no two adjacent ones of a file in
/// one extent.
fn two_fragmented<D: BlockDevice>(v: &mut Volume<D>, n: u64) -> (InodeRef, InodeRef) {
    v.set_durability(BATCHED).unwrap();
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    for i in 0..n {
        v.write_at(a, i * B, &[1; B as usize]).unwrap();
        v.write_at(b, i * B, &[2; B as usize]).unwrap();
    }
    v.sync().unwrap();
    (a, b)
}

fn content<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Vec<u8> {
    let mut out = vec![0; v.getattr(f).unwrap().size as usize];
    let n = v.read_at(f, 0, &mut out).unwrap();
    assert_eq!(n, out.len());
    out
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Punch,
    Zero,
    Clone,
}

const CALLS: [Call; 3] = [Call::Punch, Call::Zero, Call::Clone];

impl Call {
    /// Change the first `n` blocks of `b`; how many bytes were changed.
    fn run<D: BlockDevice>(
        self,
        v: &mut Volume<D>,
        a: InodeRef,
        b: InodeRef,
        n: u64,
    ) -> Result<u64, NxfsError> {
        match self {
            Call::Punch => v.fallocate(b, PUNCH, 0, n * B).map(|()| n * B),
            Call::Zero => v.fallocate(b, FALLOC_ZERO_RANGE, 0, n * B).map(|()| n * B),
            Call::Clone => v.clone_range(a, 0, b, 0, n * B),
        }
    }

    fn fill(self) -> u8 {
        u8::from(matches!(self, Call::Clone))
    }
}

/// `b` after a call that stopped early: a changed part, then the old content.
fn assert_changed_up_to_some_block(got: &[u8], new: u8, what: &str) -> usize {
    let changed = got
        .chunks(B as usize)
        .take_while(|c| c.iter().all(|&x| x == new))
        .count();
    let rest = &got[changed * B as usize..];
    assert!(rest.iter().all(|&x| x == 2), "{what}: not a prefix");
    changed
}

#[test]
fn a_call_on_many_extents_takes_several_transactions() {
    const N: u64 = 1000;
    for call in CALLS {
        let mut v = Volume::format(MemoryDisk::new(16_384), UUID, HKEY, (50, 0)).unwrap();
        let (a, b) = two_fragmented(&mut v, N);
        v.set_durability(Durability::PerCall).unwrap();
        let before = v.statfs().2;
        assert_eq!(call.run(&mut v, a, b, N), Ok(N * B));
        let commits = v.statfs().2 - before;
        assert!(
            commits >= N / 64,
            "{call:?}: {N} extents in {commits} transactions"
        );
        assert!(content(&mut v, b).iter().all(|&x| x == call.fill()));
        assert!(content(&mut v, a).iter().all(|&x| x == 1));
        assert!(v.check().ok(), "{call:?}");
    }
}

/// On a nearly full volume, in one batch with a finished write to another file.
#[test]
fn a_call_on_many_extents_never_loses_the_batch() {
    const N: u64 = 6000;
    for snapshot in [false, true] {
        let mut v = Volume::format(MemoryDisk::new(32_768), UUID, HKEY, (50, 0)).unwrap();
        let (a, b) = two_fragmented(&mut v, N);
        if snapshot {
            v.snapshot(b"s", true).unwrap();
        }
        let dev = v.unmount().unwrap();
        for call in CALLS {
            for slack in (100..1500).step_by(200) {
                let what = alloc::format!("{call:?}, snapshot {snapshot}, slack {slack}");
                let mut v = Volume::mount(dev.clone(), false, (60, 0)).unwrap();
                v.set_durability(BATCHED).unwrap();
                let root = v.root().unwrap();
                let filler = v.create(root, b"filler", 0o644).unwrap();
                let mut at = 0;
                while v.store.data_available() > slack {
                    let n = (v.store.data_available() - slack).min(256);
                    if v.write_at(filler, at, &vec![3; (n * B) as usize]).is_err() {
                        break;
                    }
                    at += n * B;
                }
                v.sync().unwrap();
                let g = v.create(root, b"g", 0o644);
                let g = g.and_then(|g| v.write_at(g, 0, &[7; 5000]).map(|_| g));
                match call.run(&mut v, a, b, N) {
                    Ok(_) | Err(NxfsError::NoSpace) => {}
                    Err(e) => panic!("{what}: {e:?}"),
                }
                v.sync().unwrap_or_else(|e| panic!("{what}: sync: {e:?}"));
                if let Ok(g) = g {
                    assert_eq!(content(&mut v, g), [7; 5000], "{what}");
                }
                let got = content(&mut v, b);
                assert_changed_up_to_some_block(&got, call.fill(), &what);
                let report = v.check();
                assert!(report.ok(), "{what}: {:#?}", report.problems);
            }
        }
    }
}

/// A power cut in the middle leaves the first blocks changed and the rest as
/// it was, like a write that was split.
#[test]
fn a_power_cut_in_a_call_on_many_extents_leaves_a_changed_part() {
    const N: u64 = 40;
    for call in CALLS {
        let mut v = Volume::format(CrashDisk::new(2048), UUID, HKEY, (50, 0)).unwrap();
        let (a, b) = two_fragmented(&mut v, N);
        v.set_durability(Durability::PerCall).unwrap();
        v.set_reclaim_items_per_txn(8).unwrap();
        let base = v.store.dev.image();
        v.store.dev.clear_log();
        assert_eq!(call.run(&mut v, a, b, N), Ok(N * B));
        let mut seen = alloc::collections::BTreeSet::new();
        for (k, img) in v.store.dev.crash_images(&base) {
            let what = alloc::format!("{call:?} event {k}");
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (60, 0))
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let got = content(&mut v, b);
            assert_eq!(got.len() as u64, N * B, "{what}");
            seen.insert(assert_changed_up_to_some_block(&got, call.fill(), &what));
            assert!(content(&mut v, a).iter().all(|&x| x == 1), "{what}");
            let report = v.check();
            assert!(report.ok(), "{what}: {:#?}", report.problems);
        }
        assert!(
            seen.contains(&0) && seen.contains(&(N as usize)),
            "{seen:?}"
        );
        assert!(seen.len() > 3, "{call:?}: {seen:?}");
    }
}

/// What a change takes from the file goes with the first part of it.
#[test]
fn a_power_cut_never_leaves_changed_blocks_with_privileges() {
    const N: u64 = 40;
    let strip = Strip {
        mode: 0o6000,
        capability: true,
    };
    for call in CALLS {
        let mut v = Volume::format(CrashDisk::new(2048), UUID, HKEY, (50, 0)).unwrap();
        let (a, b) = two_fragmented(&mut v, N);
        v.setattr(b, Some(0o6755), None, None, None, None).unwrap();
        v.set_xattr(b, b"security.capability", b"cap", 0).unwrap();
        v.set_durability(Durability::PerCall).unwrap();
        v.set_reclaim_items_per_txn(8).unwrap();
        let base = v.store.dev.image();
        v.store.dev.clear_log();
        let done = v.with_strip(strip, |v| call.run(v, a, b, N));
        assert_eq!(done, Ok(N * B));
        for (k, img) in v.store.dev.crash_images(&base) {
            let what = alloc::format!("{call:?} event {k}");
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (60, 0)).unwrap();
            let changed = content(&mut v, b).iter().any(|&x| x != 2);
            let mode = v.getattr(b).unwrap().mode;
            assert_eq!(mode & 0o6000 == 0, changed, "{what}");
            let cap = v.get_xattr(b, b"security.capability").is_ok();
            assert_eq!(cap, !changed, "{what}");
            let report = v.check();
            assert!(report.ok(), "{what}: {:#?}", report.problems);
        }
    }
}

/// Calls in one group are all on disk or none is; a group that fails leaves
/// nothing and the batch goes on.
#[test]
fn a_group_of_calls_is_one_transaction() {
    let group = |v: &mut Volume<CrashDisk>, fail: bool| {
        let root = v.root().unwrap();
        let cost = Cost::CREATE + Cost::attribute(3000) + Cost::INODE;
        v.grouped(Class::Adding, cost, |v| {
            let f = v.create(root, b"f", 0o600)?;
            v.set_xattr(f, b"user.big", &[3; 3000], 0)?;
            v.setattr(f, Some(0o640), None, None, None, None)?;
            if fail {
                v.create(root, b"f", 0o600)?;
            }
            Ok(f)
        })
    };
    for batched in [false, true] {
        let mut v = Volume::format(CrashDisk::new(2048), UUID, HKEY, (50, 0)).unwrap();
        if batched {
            v.set_durability(BATCHED).unwrap();
        }
        let root = v.root().unwrap();
        v.create(root, b"before", 0o644).unwrap();
        assert_eq!(group(&mut v, true), Err(NxfsError::Exist));
        assert_eq!(v.lookup(root, b"f"), Err(NxfsError::NotFound));
        assert!(v.lookup(root, b"before").is_ok());
        v.sync().unwrap();
        let base = v.store.dev.image();
        v.store.dev.clear_log();
        group(&mut v, false).unwrap();
        v.sync().unwrap();
        let mut seen = [false; 2];
        for (k, img) in v.store.dev.crash_images(&base) {
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (60, 0)).unwrap();
            let root = v.root().unwrap();
            assert!(v.lookup(root, b"before").is_ok());
            let f = v.lookup(root, b"f");
            seen[usize::from(f.is_ok())] = true;
            if let Ok(f) = f {
                assert_eq!(v.getattr(f).unwrap().mode & 0o7777, 0o640, "event {k}");
                assert_eq!(v.get_xattr(f, b"user.big").unwrap(), [3; 3000]);
            }
            assert!(v.check().ok(), "event {k}");
        }
        assert_eq!(seen, [true; 2]);
    }
}
