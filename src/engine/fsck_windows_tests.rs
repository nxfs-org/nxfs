// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The windows of a check follow the extents, and what it finds does not depend on them.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::format::{BLOCK, EXTENT_TREE, Key};
use super::fs::Volume;
use super::fs_tests::vol;
use super::fsck::{
    CheckOptions, DEFAULT_WINDOW_BLOCKS, Report, TEST_NO_MORE_RUNS, Window, check_with, windows,
};
use super::fsck_windows::TEST_LEAVES;
use super::review4_tests::Sparse;
use super::tests::{HKEY, UUID};
use crate::storage::{BlockDevice, MemoryDisk};

const AUTO: CheckOptions = CheckOptions { window_blocks: 0 };

fn online<D: BlockDevice>(v: &mut Volume<D>, budget: usize) -> Report {
    let mut cur = v.check_online_begin(&AUTO).unwrap();
    while !v.check_online_step(&mut cur, budget).unwrap() {}
    v.check_online_end(cur)
}

/// Files whose blocks are not next to each other, in most groups of the volume.
fn many_extents() -> Volume<MemoryDisk> {
    let mut v = vol(16_384, 1024);
    let root = v.root().unwrap();
    let files: Vec<_> = (0..4)
        .map(|i| v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap())
        .collect();
    for at in 0..600u64 {
        for (i, f) in files.iter().enumerate() {
            let data = vec![i as u8 + 1; 4 * BLOCK];
            v.write_at(*f, at * 8 * BLOCK as u64, &data).unwrap();
        }
    }
    v.snapshot(b"s", true).unwrap();
    v.sync().unwrap();
    v
}

/// They cover the volume without a gap, begin with a group, and each has its keys.
fn assert_whole(w: &[Window], group: u64, end: u64) {
    assert_eq!((w[0].start, w[0].lo, w[0].first), (0, Key::MIN, true));
    let last = w.last().unwrap();
    assert_eq!((last.end, last.hi, last.last), (end, Key::MAX, true));
    for two in w.windows(2) {
        assert!(!two[0].last && !two[1].first);
        assert_eq!(two[0].end, two[1].start);
        assert!(two[1].start.is_multiple_of(group) && two[0].start < two[1].start);
        assert_eq!(two[0].hi, Key::new(two[1].start, 0, 0));
        assert_eq!(two[1].lo, two[0].hi);
    }
}

#[test]
fn findings_do_not_depend_on_the_windows() {
    let mut v = many_extents();
    let (group, end) = (v.store.group_size(), v.store.alloc_end());
    let numbers = |r: &Report| (r.trees, r.nodes, r.extents, r.free_runs, r.problems.clone());
    let want = check_with(&mut v.store, &AUTO);
    assert!(want.ok() && want.extents > 500, "{:#?}", want.problems);
    let mut seen = Vec::new();
    for leaves in [1, 5, 20, 1000] {
        TEST_LEAVES.set(Some(leaves));
        let w = windows(&v.store, &AUTO).unwrap();
        assert_whole(&w, group, end);
        seen.push(w.len());
        assert_eq!(numbers(&check_with(&mut v.store, &AUTO)), numbers(&want));
        for budget in [1, 7, 1000] {
            assert_eq!(numbers(&online(&mut v, budget)), numbers(&want));
        }
        let r = v.check();
        assert!(r.ok(), "{:#?}", r.problems);
    }
    assert!(seen[0] > seen[2] && seen[2] > 1, "{seen:?}");
    assert_eq!(seen[3], 1);
    TEST_LEAVES.set(None);
    let fixed = CheckOptions {
        window_blocks: group,
    };
    let w = windows(&v.store, &fixed).unwrap();
    assert_whole(&w, group, end);
    assert_eq!(w.len() as u64, end.div_ceil(group));
    assert_eq!(numbers(&check_with(&mut v.store, &fixed)), numbers(&want));
}

#[test]
fn a_large_volume_with_few_files_is_one_window() {
    let blocks = 64 * DEFAULT_WINDOW_BLOCKS;
    let disk = Sparse::new(blocks);
    let mut v = Volume::format_with(disk, UUID, HKEY, (1, 0), 32_768).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![7; 64 * BLOCK]).unwrap();
    v.sync().unwrap();
    let w = windows(&v.store, &AUTO).unwrap();
    assert_whole(&w, 32_768, v.store.alloc_end());
    assert_eq!(w.len(), 1);
    let r = online(&mut v, 16);
    assert!(r.ok(), "{:#?}", r.problems);
}

/// Then the windows have a fixed size, and the damage is found.
#[test]
fn a_damaged_inner_node_of_the_extent_tree_is_found() {
    let v = many_extents();
    TEST_LEAVES.set(Some(1));
    let root = v.store.root_ptr_shared(EXTENT_TREE).unwrap();
    assert!(root.level > 0);
    let mut dev = v.unmount().unwrap();
    let good = dev.clone();
    dev.write_block(root.block, &[0x5a; BLOCK]).unwrap();
    // (Mounted before the node is damaged: a mount would take an older commit.)
    let mut v = Volume::mount(good, false, (5000, 0)).unwrap();
    v.store.dev = dev;
    v.store.shrink_cache(usize::MAX);
    let w = windows(&v.store, &AUTO).unwrap();
    assert_eq!(w.len(), 1, "16,384 blocks are less than one of 4 GiB");
    for r in [check_with(&mut v.store, &AUTO), online(&mut v, 3)] {
        assert!(
            r.problems.iter().any(|p| p.contains("extent tree")),
            "{:#?}",
            r.problems
        );
    }
}

/// Between two free runs is a block in use, so a good volume is always below the limit.
/// A bitmap with a right checksum and far more of them is one finding, not a list that
/// fills the memory.
#[test]
fn a_bitmap_with_too_many_free_runs_is_one_finding() {
    let mut v = many_extents();
    TEST_NO_MORE_RUNS.set(true);
    for leaves in [None, Some(1)] {
        TEST_LEAVES.set(leaves);
        let (a, b) = (v.check(), online(&mut v, 3));
        assert!(a.ok() && b.ok(), "{:#?} {:#?}", a.problems, b.problems);
        assert_eq!(a.free_runs, b.free_runs);
    }
    let mut v = vol(16_384, 1024);
    let run = v.store.free_runs().unwrap();
    let run = run.into_iter().max_by_key(|r| r.1).unwrap();
    assert!(run.1 > 600, "{run:?}");
    let every_other: Vec<_> = (run.0..run.0 + run.1).step_by(2).map(|b| (b, 1)).collect();
    v.store.test_mark(&every_other, true).unwrap();
    let many = |r: &Report| {
        let of = |what: &str| r.problems.iter().filter(|p| p.contains(what)).count();
        (of("far more free runs"), of("space map: "))
    };
    // As many as they are: each is a leak.
    TEST_NO_MORE_RUNS.set(false);
    let (a, b) = (v.check(), online(&mut v, 3));
    assert_eq!((many(&a).0, many(&b).0), (0, 0));
    assert!(many(&a).1 > 0 && many(&b).1 > 0);
    // One finding: the space is not compared where it is.
    TEST_NO_MORE_RUNS.set(true);
    TEST_LEAVES.set(None);
    let (a, b) = (v.check(), online(&mut v, 3));
    assert_eq!((many(&a), many(&b)), ((1, 0), (1, 0)), "{:#?}", a.problems);
    TEST_NO_MORE_RUNS.set(false);
}
