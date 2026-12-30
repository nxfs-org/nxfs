// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A deletion without the key in which items have to stay, with the power cut
//! at each write (REPAIR 6, test 12).

use alloc::format;
use alloc::vec::Vec;

use super::crypt_repair_tests::{Fixture, assert_ok, fixture};
use super::crypt_store_tests::{assert_clean, data_refs, tamper};
use super::format::*;
use super::fs::{MountOptions, RepairOptions, SUBVOL_DELETING, Volume};
use super::repair_lost_tests::Cut;
use crate::storage::{BlockDevice, MemoryDisk};

fn on_request() -> MountOptions {
    MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    }
}

/// Mount, and go on with the deletion until `left` writes are done. The disk, and
/// whether nothing more can be done.
fn go_on(disk: MemoryDisk, left: u64) -> (MemoryDisk, bool, u64) {
    let dev = Cut {
        inner: disk,
        left: u64::MAX,
    };
    let mut v = Volume::mount_with(dev, false, (6000, 0), &on_request()).unwrap();
    v.reclaim_items_per_txn = 4;
    v.store.dev.left = left;
    let mut done = false;
    while !done {
        match v.reclaim(1) {
            Ok(_) => done = !v.reclaim_pending().unwrap_or(true),
            Err(_) => break,
        }
        // (An error of the deletion itself is only counted.)
        if v.store.dev.left == 0 {
            break;
        }
    }
    let used = left - v.store.dev.left;
    (v.into_dev().inner, done, used)
}

/// The items of `bad` are there, their blocks are in use, and so is the deletion.
fn assert_they_stay(f: &mut Fixture, bad: &[u64], ctx: &str) {
    let sv = f.v.subvol_item(f.enc).expect(ctx);
    assert_ne!(sv.flags & SUBVOL_DELETING, 0, "{ctx}");
    assert!(sv.root.is_none(), "{ctx}");
    let nodes = f.enc_nodes();
    let free = f.v.store.free_runs().unwrap();
    for b in bad {
        assert!(nodes.contains(b), "{ctx}: the item of {b} is gone");
        let is_free = free.iter().any(|r| (r.0..r.0 + r.1).contains(b));
        assert!(!is_free, "{ctx}: {b} is free");
    }
}

#[test]
fn a_cut_deletion_forgets_no_item_that_had_to_stay() {
    let mut f = fixture(0xb1);
    let enc = f.enc;
    f.v.reclaim_on_request = true;
    f.v.delete_subvol(enc).unwrap();
    let nodes = f.enc_nodes();
    let n = nodes.len();
    assert!(n > 3, "{n}");
    let empty = || super::fs_tests::vol(1024, 512);
    let start = core::mem::replace(&mut f.v, empty()).into_dev();
    let sets: [Vec<u64>; 4] = [
        [nodes[0]].into(),
        [nodes[n / 2]].into(),
        [nodes[n - 1]].into(),
        [nodes[0], nodes[n / 2], nodes[n - 1]].into(),
    ];
    for (which, bad) in sets.iter().enumerate() {
        let mut disk = start.clone();
        for &b in bad {
            disk.write_block(b, &[0x77; BLOCK]).unwrap();
        }
        let (_, done, writes) = go_on(disk.clone(), 1 << 40);
        assert!(done && writes > 20, "{writes}");
        let step = (writes / 40).max(1);
        for cut in (0..writes).step_by(step as usize) {
            let ctx = format!("set {which}, cut after {cut} of {writes} writes");
            let (d, ..) = go_on(disk.clone(), cut);
            let open = |f: &mut Fixture, d: MemoryDisk| {
                f.v = Volume::mount_with(d, false, (7000, 0), &on_request()).expect(&ctx);
            };
            open(&mut f, d.clone());
            assert_they_stay(&mut f, bad, &ctx);
            if cut / step % 2 == 0 {
                // Some work, another cut, and then to the end.
                f.write_more(2);
                let d = core::mem::replace(&mut f.v, empty()).into_dev();
                let (d, ..) = go_on(d, cut / 2 + 3);
                let (d, done, _) = go_on(d, 1 << 40);
                assert!(done, "{ctx}");
                open(&mut f, d);
                assert_they_stay(&mut f, bad, &ctx);
                assert_eq!(f.enc_nodes(), *bad, "{ctx}");
                assert!(data_refs(&mut f.v, enc).is_empty(), "{ctx}");
                let first = f.v.subvol_item(enc).unwrap().cursor.key.offset;
                assert_eq!(first, bad[0], "{ctx}");
            }
            if cut / step % 4 < 2 {
                // Something hides: a repair must leave them, too.
                let k = Key::new(200, T_ROOT_ITEM, 0);
                tamper(&mut f.v, |v| v.store.insert(ROOT_TREE, k, b"junk").unwrap());
                let log = f.v.repair(RepairOptions::default()).unwrap();
                assert!(!log.after.ok(), "{ctx}");
                assert_they_stay(&mut f, bad, &ctx);
                tamper(&mut f.v, |v| {
                    assert!(v.store.delete(ROOT_TREE, &k).unwrap());
                });
            }
            assert_ok(&f.v.repair(RepairOptions::default()).unwrap());
            assert!(f.v.subvol_item(enc).is_err(), "{ctx}");
            assert!(f.enc_nodes().is_empty(), "{ctx}");
            assert!(data_refs(&mut f.v, enc).is_empty(), "{ctx}");
            assert_clean(&mut f.v);
        }
    }
}

/// Neither waits for the other: the deletion for the bitmap, or the bitmap for the
/// deletion (REPAIR 6, test 8).
#[test]
fn a_deletion_ends_in_a_group_without_its_bitmap() {
    for (steps, wrong) in [(0, 0), (0, 1), (1, 0), (1, 1), (3, 0)] {
        for repair_first in [false, true] {
            let ctx = format!("{steps} steps, used + {wrong}, repair first {repair_first}");
            let mut f = fixture(0xb2);
            let enc = f.enc;
            f.v.reclaim_on_request = true;
            f.v.reclaim_items_per_txn = 4;
            f.v.delete_subvol(enc).unwrap();
            for _ in 0..steps {
                f.v.reclaim(1).unwrap();
            }
            let its = data_refs(&mut f.v, enc).last().unwrap().0;
            let groups = f.v.store.block_groups().unwrap();
            let here = groups.iter().find(|g| (g.0..g.0 + g.1).contains(&its));
            let (start, len) = *here.unwrap();
            let counts = f.v.store.test_counts();
            let used = counts.iter().find(|g| g.0 == start).unwrap().2;
            f.v.store.test_count(&[(start, used + wrong)]).unwrap();
            let (bitmap, _) = f.v.store.valid_bitmaps(start, start + len).unwrap()[0];
            let empty = super::fs_tests::vol(1024, 512);
            let mut disk = core::mem::replace(&mut f.v, empty).into_dev();
            disk.write_block(bitmap, &[0x77; BLOCK]).unwrap();
            f.v = Volume::mount_with(disk, false, (7000, 0), &on_request()).unwrap();
            assert_eq!(f.v.store.closed_groups().unwrap(), [(start, len)], "{ctx}");
            if !repair_first {
                while f.v.reclaim(4).unwrap() > 0 || f.v.reclaim_pending().unwrap() {}
                assert!(f.v.subvol_item(enc).is_err(), "{ctx}");
                assert!(data_refs(&mut f.v, enc).is_empty(), "{ctx}");
            }
            assert_ok(&f.v.repair(RepairOptions::default()).unwrap());
            assert!(f.v.subvol_item(enc).is_err(), "{ctx}");
            assert!(f.enc_nodes().is_empty(), "{ctx}");
            assert!(f.v.store.closed_groups().unwrap().is_empty(), "{ctx}");
            assert_clean(&mut f.v);
        }
    }
}
