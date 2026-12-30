// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Reproduction of the NexOS reclaim(1) heap fixture.

use alloc::vec;
use alloc::vec::Vec;

use super::fs::*;
use super::fs_tests::vol;
use super::store::ReclaimHeapState;
use super::windows_tests::peak_of;
use crate::engine::format::{Key, T_INODE};
use crate::storage::MemoryDisk;

const FILES: usize = 1500;
const FILE_BYTES: usize = 5000;
const FRAG_EXTENTS: u64 = 3000;
const CACHE_NODES: usize = 64;
const CACHE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct Step {
    number: usize,
    peak: usize,
    kind: &'static str,
    before: ReclaimHeapState,
    after: ReclaimHeapState,
}

fn opts(n: usize, defer: bool) -> MountOptions {
    opts_loc(n, defer, true)
}

fn opts_loc(n: usize, defer: bool, locality: bool) -> MountOptions {
    MountOptions {
        cache_limit: CACHE_NODES,
        cache_bytes: Some(CACHE_BYTES),
        defer_reclaim: defer,
        reclaim_on_request: true,
        reclaim_items_per_txn: n,
        locality,
        ..MountOptions::default()
    }
}

fn populate_sibling() -> Volume<MemoryDisk> {
    let mut v = vol(32_768, 4096);
    let root = v.root().unwrap();
    let data = vec![0x39; FILE_BYTES];
    for i in 0..FILES {
        let f = v
            .create(root, alloc::format!("f{i:05}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &data).unwrap();
    }
    v
}

fn read_sibling(v: &mut Volume<MemoryDisk>) {
    let root = v.root().unwrap();
    let mut data = vec![0; FILE_BYTES];
    for i in 0..FILES {
        let f = v
            .lookup(root, alloc::format!("f{i:05}").as_bytes())
            .unwrap();
        assert_eq!(v.read_at(f, 0, &mut data).unwrap(), FILE_BYTES);
    }
}

fn build_image(n: usize, locality: bool) -> MemoryDisk {
    let mut v = vol(32_768, 4096);
    v.store.set_locality(locality);
    let root = v.root().unwrap();
    let file_data = vec![0x11; FILE_BYTES];
    for i in 0..FILES {
        let f = v
            .create(root, alloc::format!("f{i:05}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &file_data).unwrap();
    }

    let big = v.create(root, b"big", 0o644).unwrap();
    v.write_at(big, 0, &vec![0x22; 8 << 20]).unwrap();
    let frag = v.create(root, b"frag", 0o644).unwrap();
    let other = v.create(root, b"other", 0o644).unwrap();
    let block = [0x33; 4096];
    for i in 0..FRAG_EXTENTS {
        let off = i * 8192;
        v.write_at(frag, off, &block).unwrap();
        v.write_at(other, off, &block).unwrap();
    }

    // Reopen with the same caps and request-only reclamation. This also
    // makes the first crash boundary explicit: no clean-unmount marker is
    // written for the image handed to the next mount.
    let mut v =
        Volume::mount_with(v.into_dev(), false, (5000, 0), &opts_loc(n, true, locality)).unwrap();
    let root = v.root().unwrap();
    v.unlink(root, b"other").unwrap();
    while v.reclaim_pending().unwrap() {
        v.reclaim(1).unwrap();
    }
    let snapshot = v.snapshot(b"before", true).unwrap();
    let mut v =
        Volume::mount_with(v.into_dev(), false, (5000, 0), &opts_loc(n, true, locality)).unwrap();

    let rewritten = vec![0x44; FILE_BYTES];
    let root = v.root().unwrap();
    for i in 0..FILES {
        let f = v
            .lookup(root, alloc::format!("f{i:05}").as_bytes())
            .unwrap();
        v.write_at(f, 0, &rewritten).unwrap();
    }
    v.delete_subvol(snapshot).unwrap();
    let big = v.lookup(root, b"big").unwrap();
    v.open(big).unwrap();
    v.unlink(root, b"big").unwrap();
    let frag = v.lookup(root, b"frag").unwrap();
    v.truncate(frag, 0).unwrap();
    let selected = v.selected_subvol();
    assert!(v.store.mark_has(selected, big.ino).unwrap());
    assert!(v.store.mark_has(selected, frag.ino).unwrap());

    // Dropping the handle map is the crash; the orphan is closed when the
    // deferred mount reconstructs the Volume.
    v.into_dev()
}

fn classify(
    before: &ReclaimHeapState,
    after: &ReclaimHeapState,
    big_before: Option<InodeItem>,
    big_after: Option<InodeItem>,
    frag_before: Option<InodeItem>,
    frag_after: Option<InodeItem>,
    drop_before: bool,
) -> &'static str {
    if big_before.map(|i| i.blocks) != big_after.map(|i| i.blocks) {
        "orphan big"
    } else if frag_before.map(|i| i.blocks) != frag_after.map(|i| i.blocks) {
        "truncate tail frag"
    } else if drop_before {
        "snapshot drop item range"
    } else if before.deferred_all_ranges != after.deferred_all_ranges
        || before.undiscarded_ranges != after.undiscarded_ranges
        || before.deferred_ranges != after.deferred_ranges
    {
        "deferred release"
    } else {
        "metadata / deferred release"
    }
}

fn inode(v: &mut Volume<MemoryDisk>, r: InodeRef) -> Option<InodeItem> {
    v.getattr(r).ok()
}

fn inode_by_ino(v: &mut Volume<MemoryDisk>, ino: u64) -> Option<InodeItem> {
    v.store
        .get(SV, &Key::new(ino, T_INODE, 0))
        .unwrap()
        .and_then(|value| InodeItem::decode(&value).ok())
}

fn pending_orphan_ino(v: &mut Volume<MemoryDisk>, selected: u64) -> u64 {
    let marks = v.store.marks(selected);
    let mut deleted = marks
        .into_iter()
        .filter(|&ino| inode_by_ino(v, ino).is_some_and(|i| i.nlink == 0));
    deleted.next().unwrap_or(u64::MAX)
}

fn measure(
    n: usize,
    siblings: &mut [Volume<MemoryDisk>],
    build_locality: bool,
    drain_locality: bool,
) -> Vec<Step> {
    let image = build_image(n, build_locality);
    let mut v =
        Volume::mount_with(image, false, (6000, 0), &opts_loc(n, true, drain_locality)).unwrap();
    let root = v.root().unwrap();
    let frag = v.lookup(root, b"frag").unwrap();
    let snapshot = v
        .list_subvols()
        .unwrap()
        .into_iter()
        .find(|s| s.name == b"before")
        .map(|s| s.id)
        .unwrap_or(u64::MAX);
    let selected = v.selected_subvol();
    let big_ino = pending_orphan_ino(&mut v, selected);
    assert_ne!(big_ino, u64::MAX);
    assert!(v.store.mark_has(selected, big_ino).unwrap());
    assert!(v.store.mark_has(selected, frag.ino).unwrap());
    assert!(v.subvol_item(snapshot).is_ok());
    let mut steps = Vec::new();
    let mut number = 0;
    while v.reclaim_pending().unwrap() {
        let big_before = inode_by_ino(&mut v, big_ino);
        let frag_before = inode(&mut v, frag);
        let drop_before = v.subvol_item(snapshot).is_ok();
        // These lookups warm the same cache that the reclaim call sees; take
        // the state snapshot only after them, immediately before the call.
        let before = v.store.reclaim_heap_state();
        let (_, peak) = peak_of(|| v.reclaim(1).unwrap());
        let after = v.store.reclaim_heap_state();
        let big_after = inode_by_ino(&mut v, big_ino);
        let frag_after = inode(&mut v, frag);
        let kind = classify(
            &before,
            &after,
            big_before,
            big_after,
            frag_before,
            frag_after,
            drop_before,
        );
        steps.push(Step {
            number,
            peak,
            kind,
            before,
            after,
        });
        number += 1;
        assert!(number < 2000, "reclaim did not drain at n={n}");
    }

    steps.sort_by_key(|s| core::cmp::Reverse(s.peak));
    let mut kinds = [0usize; 4];
    for s in &steps {
        kinds[match s.kind {
            "orphan big" => 0,
            "truncate tail frag" => 1,
            "snapshot drop item range" => 2,
            _ => 3,
        }] += 1;
    }
    std::println!(
        "RECLAIM_HEAP n={n} steps={number} worst={} B ({:.1} KiB)",
        steps.first().map_or(0, |s| s.peak),
        steps.first().map_or(0.0, |s| s.peak as f64 / 1024.0)
    );
    std::println!(
        "work steps: orphan={} truncate={} snapshot_drop={} deferred={}",
        kinds[0],
        kinds[1],
        kinds[2],
        kinds[3]
    );
    std::println!(
        "step | peak | reclaimed | cache before->after (nodes/B) | dirty | deferred | deferred_all | undiscarded | older_freed | txn Vec/Map"
    );
    for s in steps.iter().take(5) {
        let b = s.before;
        let a = s.after;
        std::println!(
            "{} | {} | {} | {}/{} -> {}/{} | {} -> {} | {}/{} -> {}/{} | {}/{} -> {}/{} | {}/{} -> {}/{} | {}/{} -> {}/{} | {}/{}/{} -> {}/{}/{}",
            s.number,
            s.peak,
            s.kind,
            b.cache_nodes,
            b.cache_bytes,
            a.cache_nodes,
            a.cache_bytes,
            b.dirty_nodes,
            a.dirty_nodes,
            b.deferred_ranges,
            b.deferred_blocks,
            a.deferred_ranges,
            a.deferred_blocks,
            b.deferred_all_ranges,
            b.deferred_all_blocks,
            a.deferred_all_ranges,
            a.deferred_all_blocks,
            b.undiscarded_ranges,
            b.undiscarded_blocks,
            a.undiscarded_ranges,
            a.undiscarded_blocks,
            b.older_freed_ranges,
            b.older_freed_blocks,
            a.older_freed_ranges,
            a.older_freed_blocks,
            b.pending_alloc + b.pending_free,
            b.txn_allocated_ranges + b.txn_pinned_ranges + b.txn_ref_delta,
            b.txn_ref_delta,
            a.pending_alloc + a.pending_free,
            a.txn_allocated_ranges + a.txn_pinned_ranges + a.txn_ref_delta,
            a.txn_ref_delta,
        );
    }
    assert!(!v.reclaim_pending().unwrap());
    let report = v.check();
    assert!(report.ok(), "fsck after drain: {:#?}", report.problems);
    for sibling in siblings {
        assert!(sibling.cache_bytes() <= CACHE_BYTES);
    }
    steps
}

#[test]
fn heap_repro() {
    let mut siblings = vec![
        Volume::mount_with(
            populate_sibling().into_dev(),
            false,
            (5000, 0),
            &opts(16, true),
        )
        .unwrap(),
        Volume::mount_with(
            populate_sibling().into_dev(),
            false,
            (5000, 0),
            &opts(16, true),
        )
        .unwrap(),
    ];
    for sibling in &mut siblings {
        read_sibling(sibling);
    }
    let sixteen = measure(16, &mut siblings, true, true);
    let sixty_four = measure(64, &mut siblings, true, true);
    assert!(!sixteen.is_empty() && !sixty_four.is_empty());
    assert!(sixteen.iter().map(|s| s.peak).max().unwrap() <= 321_223);
    assert!(sixty_four.iter().map(|s| s.peak).max().unwrap() <= 321_223);
}

/// An image written with the policy off mounts and drains
/// with the policy on: fsck clean and no worse a worst step than policy off.
#[test]
fn old_layout_image_drains_with_locality_on() {
    let worst = |steps: &[Step]| steps.iter().map(|s| s.peak).max().unwrap();
    let off = worst(&measure(16, &mut [], false, false));
    let on = worst(&measure(16, &mut [], false, true));
    std::println!("OLD_LAYOUT worst reclaim(1) step: policy off {off} B, policy on {on} B");
    // Placement differs between the two drains, so the peaks differ by a few
    // percent either way; the bound is "no worse" within 5%.
    assert!(on * 100 <= off * 105, "on={on} off={off}");
}
