// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Tests for the mixed-device allocator's locality preference.

use super::format::RING_SLOTS;
use super::fs::{InodeRef, MountOptions, Volume};
use super::fs_tests::{clean, vol};
use super::store::BackRef;
use super::windows_tests::peak_of;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

fn alloc_one(v: &mut super::fs::Volume<crate::storage::MemoryDisk>, hint: Option<u64>) -> u64 {
    v.store.begin().unwrap();
    let r = v.store.alloc_data(
        1,
        hint,
        BackRef::Data {
            subvol: v.selected_subvol(),
            ino: 1,
            offset: 0,
        },
    );
    match r {
        Ok((block, _)) => {
            v.store.commit((1000, 0)).unwrap();
            block
        }
        Err(e) => {
            v.store.abort();
            panic!("allocation failed: {e:?}");
        }
    }
}

fn free_one(v: &mut super::fs::Volume<crate::storage::MemoryDisk>, block: u64) {
    v.store.begin().unwrap();
    v.store.free_blocks(block, 1).unwrap();
    v.store.commit((1000, 0)).unwrap();
}

#[test]
fn held_blocks_are_not_returned_and_rejoin_locality_after_release() {
    let mut v = vol(4096, 1024);
    v.store.set_locality(true);
    let old = alloc_one(&mut v, None);
    free_one(&mut v, old);
    let held = v.store.deferred_blocks();
    assert!(held > 0);

    let during_hold = alloc_one(&mut v, None);
    assert_ne!(during_hold, old, "a ring-held block was reused");

    for _ in 0..(RING_SLOTS * 3) {
        v.store.begin().unwrap();
        v.store.commit((1000, 0)).unwrap();
    }
    let after_release = alloc_one(&mut v, None);
    assert!(after_release <= old + 2, "freed hole lost locality");
}

#[test]
fn preferred_regions_wrap_and_fall_back_when_nearly_full() {
    let mut v = vol(4096, 1024);
    v.store.set_locality(true);
    let first = alloc_one(&mut v, None);
    let end_hint = v.store.data_end() - 1;
    let wrapped = alloc_one(&mut v, Some(end_hint));
    assert_eq!(wrapped, first + 1, "hinted allocation did not wrap locally");
    assert_eq!(alloc_one(&mut v, None), wrapped + 1);

    let mut small = vol(1024, 256);
    small.store.set_locality(true);
    let mut allocated = 0;
    loop {
        small.store.begin().unwrap();
        match small.store.alloc_data(
            1,
            None,
            BackRef::Data {
                subvol: small.selected_subvol(),
                ino: 2,
                offset: allocated,
            },
        ) {
            Ok(_) => match small.store.commit((1000, 0)) {
                Ok(()) => allocated += 1,
                Err(NxfsError::NoSpace) => {
                    small.store.abort();
                    break;
                }
                Err(e) => panic!("unexpected commit error: {e:?}"),
            },
            Err(NxfsError::NoSpace) => {
                small.store.abort();
                break;
            }
            Err(e) => panic!("unexpected allocation error: {e:?}"),
        }
    }
    assert!(allocated > 128, "allocator did not use the available space");
}

/// Bytes a file can take on a fresh volume before NoSpace, written in
/// 64 KiB chunks with one commit per chunk, plus a snapshot-churn pass.
fn fill_bytes(locality: bool) -> u64 {
    let mut v = vol(4096, 1024);
    v.store.set_locality(locality);
    let root = v.root().unwrap();
    let f = v.create(root, b"fill", 0o644).unwrap();
    let chunk = alloc::vec![0x5au8; 64 << 10];
    let mut off = 0u64;
    while v.write_at(f, off, &chunk).is_ok() {
        off += chunk.len() as u64;
        assert!(off < (64 << 20), "fill did not stop");
    }
    clean(&mut v);
    // Free half, refill: the freed space must be found again.
    v.truncate(f, off / 2).unwrap();
    for _ in 0..(RING_SLOTS * 3) {
        v.store.begin().unwrap();
        v.store.commit((1000, 0)).unwrap();
    }
    let mut again = off / 2;
    while v.write_at(f, again, &chunk).is_ok() {
        again += chunk.len() as u64;
    }
    clean(&mut v);
    off.min(again)
}

#[test]
fn locality_keeps_fill_level() {
    let with = fill_bytes(true);
    let without = fill_bytes(false);
    std::println!("fill with locality {with} B, without {without} B");
    assert!(with * 100 >= without * 99, "with={with} without={without}");
}

fn mounted(blocks: usize, group: u32, locality: bool, on_request: bool) -> Volume<MemoryDisk> {
    let v = vol(blocks, group);
    Volume::mount_with(
        v.into_dev(),
        false,
        (2000, 0),
        &MountOptions {
            locality,
            reclaim_on_request: on_request,
            ..MountOptions::default()
        },
    )
    .unwrap()
}

const UNIT: usize = 32 << 10;

/// Writes one `UNIT` per file and slot (stride 2 * `UNIT`, so extents stay
/// separate and the two files interleave on disk) until `stop` or NoSpace.
/// Returns the next slot, the bytes written and whether NoSpace ended it.
fn fragmented_fill(
    v: &mut Volume<MemoryDisk>,
    files: [InodeRef; 2],
    mut slot: u64,
    stop: impl Fn(&Volume<MemoryDisk>) -> bool,
) -> (u64, u64, bool) {
    let block = [0x33u8; UNIT];
    let mut bytes = 0;
    while !stop(v) {
        for f in files {
            match v.write_at(f, slot * 2 * UNIT as u64, &block) {
                Ok(_) => bytes += UNIT as u64,
                Err(NxfsError::NoSpace) => return (slot, bytes, true),
                Err(e) => panic!("unexpected write error: {e:?}"),
            }
        }
        slot += 1;
    }
    (slot, bytes, false)
}

struct Near {
    reached_target: bool,
    used_pct: u64,
    full_bytes: u64,
    worst_step: usize,
    steps: usize,
}

fn nearly_full(locality: bool, target_pct: u64) -> Near {
    let mut v = mounted(16_384, 4096, locality, true);
    let root = v.root().unwrap();
    let frag = v.create(root, b"frag", 0o644).unwrap();
    let other = v.create(root, b"other", 0o644).unwrap();
    let files = [frag, other];
    // "Full" is the writable capacity: the total less the global reserve.
    let at = |pct: u64| {
        move |v: &Volume<MemoryDisk>| {
            v.statfs().1 * 100 >= (v.statfs().0 - v.reserve_blocks()) * pct
        }
    };

    let (mut slot, mut bytes, mut full) = fragmented_fill(&mut v, files, 0, at(target_pct / 2));
    let snap = v.snapshot(b"snap", true).unwrap();
    // Copy-on-write of snapshot-shared extents.
    let block = [0x44u8; UNIT];
    for s in (0..slot).step_by(4) {
        if v.write_at(frag, s * 2 * UNIT as u64, &block).is_err() {
            break;
        }
    }
    if !full {
        let (s, b, f) = fragmented_fill(&mut v, files, slot, at(target_pct));
        (slot, bytes, full) = (s, bytes + b, f);
    }
    let reached_target = !full;
    let (_, more, _) = fragmented_fill(&mut v, files, slot, |_| false);
    let full_bytes = bytes + more;
    let used_full = v.statfs().1;
    let used_pct = used_full * 100 / (v.statfs().0 - v.reserve_blocks());

    v.unlink(root, b"other").unwrap();
    v.delete_subvol(snap).unwrap();
    v.truncate(frag, 0).unwrap();
    let (mut worst_step, mut steps) = (0, 0);
    while v.reclaim_pending().unwrap() {
        let (r, peak) = peak_of(|| v.reclaim(1));
        r.expect("reclaim hit an error on a nearly full volume");
        worst_step = worst_step.max(peak);
        steps += 1;
        assert!(steps < 100_000, "reclaim did not drain");
    }
    assert!(v.statfs().1 < used_full, "drain freed nothing");
    let again_a = v.create(root, b"again_a", 0o644).unwrap();
    let again_b = v.create(root, b"again_b", 0o644).unwrap();
    let again = fragmented_fill(&mut v, [again_a, again_b], 0, |_| false);
    assert!(again.1 > 0, "no space usable after the drain");
    clean(&mut v);
    Near {
        reached_target,
        used_pct,
        full_bytes,
        worst_step,
        steps,
    }
}

#[test]
fn locality_nearly_full_reclaims_without_nospace() {
    for pct in [95, 99] {
        let on = nearly_full(true, pct);
        let off = nearly_full(false, pct);
        std::println!(
            "nearly full {pct}%: on: reached={} full at {}% wrote {} B, reclaim(1) worst {} B in {} steps; \
             off: reached={} full at {}% wrote {} B, worst {} B in {} steps",
            on.reached_target,
            on.used_pct,
            on.full_bytes,
            on.worst_step,
            on.steps,
            off.reached_target,
            off.used_pct,
            off.full_bytes,
            off.worst_step,
            off.steps
        );
        assert!(on.reached_target || !off.reached_target, "{pct}%");
        assert!(on.full_bytes * 100 >= off.full_bytes * 99, "{pct}%");
    }
}

struct Small {
    data_bytes: u64,
    meta_ops: u64,
    fallbacks: [u64; 2],
}

fn small_volume(blocks: usize, locality: bool) -> Small {
    let mut v = mounted(blocks, (blocks / 4) as u32, locality, false);
    let root = v.root().unwrap();
    let f = v.create(root, b"fill", 0o644).unwrap();
    let mut off = 0u64;
    for chunk in [16384usize, 4096] {
        let data = alloc::vec![0x5au8; chunk];
        loop {
            match v.write_at(f, off, &data) {
                Ok(_) => off += chunk as u64,
                Err(NxfsError::NoSpace) => break,
                Err(e) => panic!("unexpected write error: {e:?}"),
            }
        }
    }
    let mut meta_ops = 0u64;
    'meta: for i in 0.. {
        let name = alloc::format!("n{i:05}");
        let Ok(_) = v.mkdir(root, name.as_bytes(), 0o755) else {
            break;
        };
        meta_ops += 1;
        let Ok(e) = v.create(root, alloc::format!("e{i:05}").as_bytes(), 0o644) else {
            break;
        };
        meta_ops += 1;
        if v.set_xattr(e, b"user.k", &[7u8; 100], 0).is_err() {
            break 'meta;
        }
        meta_ops += 1;
        assert!(i < 100_000, "metadata work did not stop");
    }
    clean(&mut v);
    Small {
        data_bytes: off,
        meta_ops,
        fallbacks: v.store.locality_fallbacks,
    }
}

#[test]
fn locality_small_volumes_fill_and_metadata_work() {
    for blocks in [2048usize, 4096] {
        let on = small_volume(blocks, true);
        let off = small_volume(blocks, false);
        std::println!(
            "{blocks} blocks: data on {} B / off {} B; metadata ops after fill on {} / off {}; \
             fallback (meta, data) on {:?} off {:?}",
            on.data_bytes,
            off.data_bytes,
            on.meta_ops,
            off.meta_ops,
            on.fallbacks,
            off.fallbacks
        );
        assert_eq!(off.fallbacks, [0, 0], "policy off must not fall back");
        assert!(
            on.data_bytes * 100 >= off.data_bytes * 99,
            "{blocks}: on {} off {}",
            on.data_bytes,
            off.data_bytes
        );
    }
}
