// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The older slots in the commit ring stay mountable across a remount:
//! the frees they depend on are held back in the next session too, not
//! only in the session that made them (FORMAT 8).

use alloc::vec;
use alloc::vec::Vec;

use super::format::{FIRST_SUBVOL, RING_SLOTS, slot_blocks};
use super::fs::*;
use super::fs_tests::vol;
use super::store::{BackRef, COMPLETE_COMMITS};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

/// Make the commit slot of generation `g` invalid (both copies).
fn wipe_slot(dev: &mut MemoryDisk, g: u64) {
    let total = dev.total_blocks();
    for b in slot_blocks(total, g % RING_SLOTS) {
        dev.write_block(b, &[0u8; BLOCK_SIZE]).unwrap();
    }
}

/// Before: a remount forgot which blocks the older slots still use, so the
/// next session reused them, and a crash that left only the oldest slot
/// found its trees and data overwritten. Now mount rebuilds the held-back
/// set from the older slots, for an unclean and a clean previous session.
#[test]
fn older_slots_stay_mountable_after_a_remount() {
    for clean_unmount in [false, true] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        for i in 0..40u32 {
            v.create(root, alloc::format!("n{i:03}").as_bytes(), 0o644)
                .unwrap();
        }
        // Each rewrite is one commit that frees the previous contents.
        let mut byte_at: Vec<(u64, u8)> = Vec::new();
        for i in 1..=6u8 {
            v.write_at(f, 0, &vec![i; 40_000]).unwrap();
            byte_at.push((v.store.generation(), i));
        }
        let dev = if clean_unmount {
            v.unmount().unwrap()
        } else {
            v.into_dev()
        };
        let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
        assert!(
            v.store.deferred_blocks() > 0,
            "clean {clean_unmount}: the older slots' blocks are held back"
        );
        // One commit that takes most of the free space.
        let root = v.root().unwrap();
        let f2 = v.lookup(root, b"f").unwrap();
        v.write_at(f2, 1 << 24, &vec![9u8; 2500 * BLOCK_SIZE])
            .unwrap();
        let newest = v.store.generation();
        let oldest = newest - (COMPLETE_COMMITS - 1);
        // Crash, and lose every slot but the oldest in the ring.
        let mut dev = v.into_dev();
        for g in oldest + 1..=newest {
            wipe_slot(&mut dev, g);
        }
        let mut v = Volume::mount(dev, false, (6000, 0)).unwrap();
        assert_eq!(v.store.generation(), oldest, "clean {clean_unmount}");
        // (Bitmaps have two copies: only the last two commits have theirs.)
        let r = v.check();
        let lost = |p: &alloc::string::String| p.contains("a block of the bitmap cannot be read");
        assert!(r.problems.iter().all(lost), "{r:#?}");
        let want = byte_at
            .iter()
            .rev()
            .find(|(g, _)| *g <= oldest)
            .map(|&(_, b)| b)
            .expect("the oldest slot is from the first session");
        let root = v.root().unwrap();
        let f = v.lookup(root, b"f").unwrap();
        let mut b = vec![0u8; 40_000];
        assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 40_000);
        assert!(
            b.iter().all(|&x| x == want),
            "clean {clean_unmount}: the oldest slot's data is intact"
        );
    }
}

/// The rebuild of the free space (`repair`) allocates from the runs that it
/// computed itself. Blocks that an older slot still uses are among them, and
/// it must leave those alone like every other commit.
#[test]
fn a_rebuild_of_the_free_space_spares_held_blocks() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    for i in 1..=6u8 {
        v.write_at(f, 0, &vec![i; 40_000]).unwrap();
    }
    let held = v.store.test_held_ranges().clone();
    assert!(held.blocks() > 0);
    v.store.begin().unwrap();
    v.store.rebuild_free_space(&[], false).unwrap();
    let mine = BackRef::Data {
        subvol: FIRST_SUBVOL,
        ino: f.ino,
        offset: 1 << 30,
    };
    // (Not all: only the last ones may come from what is held back.)
    for _ in 0..3500 {
        let (b, _) = v.store.alloc_data(1, None, mine).unwrap();
        assert!(held.first_overlap(b, b + 1).is_none(), "{b} is held");
    }
    v.store.abort();
}
