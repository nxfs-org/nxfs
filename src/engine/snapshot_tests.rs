// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Reference counts, subvolumes, snapshots, clones.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::ExtentItem;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const B: u64 = BLOCK as u64;

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    super::audit5_remount(v)
}

/// Visible state of the selected subvolume: path -> (content, xattrs).
/// path -> (content, sorted xattrs)
type TreeState = BTreeMap<Vec<u8>, (Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>)>;

fn tree_state(v: &mut Volume<MemoryDisk>) -> TreeState {
    let mut out = BTreeMap::new();
    let root = v.root().unwrap();
    let mut dirs = vec![(Vec::new(), root)];
    while let Some((pre, d)) = dirs.pop() {
        for e in v.readdir(d, 0, 10_000).unwrap() {
            let r = v.lookup(d, &e.name).unwrap();
            let a = v.getattr(r).unwrap();
            let mut path = pre.clone();
            path.push(b'/');
            path.extend_from_slice(&e.name);
            let mut xs: Vec<(Vec<u8>, Vec<u8>)> = v
                .list_xattr(r)
                .unwrap()
                .into_iter()
                .map(|n| {
                    let val = v.get_xattr(r, &n).unwrap();
                    (n, val)
                })
                .collect();
            xs.sort();
            if a.is_dir() {
                dirs.push((path.clone(), r));
                out.insert(path, (Vec::new(), xs));
            } else {
                let mut b = vec![0u8; a.size as usize];
                v.read_at(r, 0, &mut b).unwrap();
                out.insert(path, (b, xs));
            }
        }
    }
    out
}

fn populate(v: &mut Volume<MemoryDisk>) {
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"dir", 0o755).unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    v.write_at(a, 0, &vec![1u8; 50_000]).unwrap();
    v.set_xattr(a, b"user.x", &vec![9u8; 6000], 0).unwrap();
    let b = v.create(d, b"b", 0o644).unwrap();
    v.write_at(b, 0, &vec![2u8; 9000]).unwrap();
    v.fallocate(b, 0, 9000, 40 * B).unwrap();
    for i in 0..300 {
        v.create(
            d,
            alloc::format!("entry-with-a-long-name-{i:04}").as_bytes(),
            0o644,
        )
        .unwrap();
    }
}

#[test]
fn snapshot_isolation_both_ways() {
    let mut v = vol(8192, 2048);
    populate(&mut v);
    let before = tree_state(&mut v);
    let t = v.snapshot(b"snap", false).unwrap();
    clean(&mut v);
    // Modify the origin heavily.
    let root = v.root().unwrap();
    let a = v.lookup(root, b"a").unwrap();
    v.write_at(a, 100, &vec![7u8; 30_000]).unwrap();
    v.truncate(a, 20_000).unwrap();
    v.set_xattr(a, b"user.x", b"small", XATTR_REPLACE).unwrap();
    let d = v.lookup(root, b"dir").unwrap();
    for i in 0..300 {
        if i % 3 == 0 {
            v.unlink(
                d,
                alloc::format!("entry-with-a-long-name-{i:04}").as_bytes(),
            )
            .unwrap();
        }
    }
    let b = v.lookup(d, b"b").unwrap();
    v.write_at(b, 20_000, &vec![3u8; 8000]).unwrap(); // converts preallocation
    v.rename(d, b"b", root, b"b-moved", 0).unwrap();
    clean(&mut v);
    let origin_after = tree_state(&mut v);
    // The clone still shows the snapshot-time state.
    v.select_subvol(t).unwrap();
    assert_eq!(tree_state(&mut v), before, "clone changed by origin writes");
    // Modify the clone; the origin must not change.
    let root = v.root().unwrap();
    let a = v.lookup(root, b"a").unwrap();
    v.write_at(a, 0, &vec![5u8; 4096]).unwrap();
    v.unlink(root, b"a").unwrap();
    v.create(root, b"only-in-clone", 0o644).unwrap();
    clean(&mut v);
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert_eq!(
        tree_state(&mut v),
        origin_after,
        "origin changed by clone writes"
    );
    let mut v = remount(v);
    assert_eq!(tree_state(&mut v), origin_after);
    clean(&mut v);
}

#[test]
fn read_only_snapshots_refuse_writes() {
    let mut v = vol(4096, 1024);
    populate(&mut v);
    let s = v.snapshot(b"ro", true).unwrap();
    v.select_subvol(s).unwrap();
    let root = v.root().unwrap();
    let a = v.lookup(root, b"a").unwrap();
    assert_eq!(v.write_at(a, 0, b"x"), Err(NxfsError::ReadOnly));
    assert_eq!(v.create(root, b"n", 0o644), Err(NxfsError::ReadOnly));
    assert_eq!(v.unlink(root, b"a"), Err(NxfsError::ReadOnly));
    assert_eq!(v.set_xattr(a, b"user.y", b"1", 0), Err(NxfsError::ReadOnly));
    let mut buf = [0u8; 4];
    v.read_at(a, 0, &mut buf).unwrap();
    assert_eq!(buf, [1u8; 4]);
    // A snapshot of a read-only snapshot is allowed.
    v.snapshot(b"ro2", false).unwrap();
    let names: Vec<Vec<u8>> = v
        .list_subvols()
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert!(names.contains(&b"ro".to_vec()) && names.contains(&b"ro2".to_vec()));
    v.select_subvol(FIRST_SUBVOL).unwrap();
    clean(&mut v);
}

#[test]
fn space_is_shared_and_returned() {
    let mut v = vol(8192, 2048);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"big", 0o644).unwrap();
    v.write_at(f, 0, &vec![4u8; (200 * B) as usize]).unwrap();
    let with_file = v.statfs().1;
    let s = v.snapshot(b"s", true).unwrap();
    assert!(
        v.statfs().1 - with_file < 16,
        "a snapshot costs metadata only"
    );
    // Overwriting in the origin allocates new blocks (CoW of shared data).
    v.write_at(f, 0, &vec![5u8; (200 * B) as usize]).unwrap();
    assert!(v.statfs().1 >= with_file + 200);
    clean(&mut v);
    v.delete_subvol(s).unwrap();
    clean(&mut v);
    v.unlink(root, b"big").unwrap();
    clean(&mut v);
    assert_eq!(
        v.statfs().1,
        base,
        "all space returned once nothing is shared"
    );
}

#[test]
fn default_subvolume_and_delete_rules() {
    let mut v = vol(4096, 1024);
    populate(&mut v);
    let t = v.snapshot(b"t", false).unwrap();
    assert_eq!(
        v.delete_subvol(FIRST_SUBVOL),
        Err(NxfsError::Invalid),
        "selected"
    );
    v.set_default_subvol(t).unwrap();
    let mut v = remount(v);
    assert_eq!(v.selected_subvol(), t);
    assert_eq!(v.delete_subvol(t), Err(NxfsError::Invalid), "default");
    v.set_default_subvol(FIRST_SUBVOL).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.delete_subvol(t).unwrap();
    assert!(v.list_subvols().unwrap().iter().all(|s| s.id != t));
    assert_eq!(v.select_subvol(t), Err(NxfsError::NotFound));
    clean(&mut v);
}

#[test]
fn interrupted_delete_resumes_at_mount() {
    let mut v = vol(8192, 2048);
    populate(&mut v);
    let t = v.snapshot(b"t", false).unwrap();
    // Make the clone diverge so it owns many nodes and extents.
    v.select_subvol(t).unwrap();
    let root = v.root().unwrap();
    for i in 0..200 {
        let f = v
            .create(root, alloc::format!("clone-file-{i:04}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 5000]).unwrap();
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    // Batched mode: the deleting commit happens, the drop waits for sync.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    // delete_subvol commits its marking transaction and then drops in
    // per-call batches; stop after the marking by crashing right away is
    // not possible from the API, so drop only part of it by hand.
    v.set_durability(Durability::PerCall).unwrap();
    v.store.begin().unwrap();
    v.edit_subvol(t, |sv| sv.flags |= SUBVOL_DELETING).unwrap();
    v.store.commit((1, 0)).unwrap();
    clean(&mut v); // a deleting subvolume with all its items is consistent
    // "Crash" and remount: the drop resumes and completes.
    let mut v = remount(v);
    assert!(v.list_subvols().unwrap().iter().all(|s| s.id != t));
    clean(&mut v);
}

#[test]
fn fsck_checks_reference_counts() {
    let mut v = vol(4096, 1024);
    populate(&mut v);
    v.snapshot(b"s", true).unwrap();
    clean(&mut v);
    // Raise a data extent's refcount by one: fsck must notice.
    let r = v.extent_maps();
    let (&start, _) = r.data_extents.iter().next().unwrap();
    v.store.begin().unwrap();
    let (k, val) = v.store.extent_containing(start).unwrap();
    let mut item = ExtentItem::decode(&k, &val).unwrap();
    item.refcount += 1;
    v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    v.store.commit((1, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("mapping items")),
        "{:#?}",
        r.problems
    );
}

/// After a rollback (snapshot made default and
/// selected), deleting the original subvolume 256 must leave a volume
/// that fsck accepts and that mounts read-write at its newest commit, also
/// after the commit ring has wrapped; the boot reader opens the same
/// commit and reads the files written after the delete.
#[test]
fn deleting_subvolume_256_after_rollback_keeps_the_volume_mountable() {
    use super::boot::{BootScratch, BootVolume};
    let mut v = vol(4096, 1024);
    populate(&mut v);
    let s1 = v.snapshot(b"s1", false).unwrap();
    v.set_default_subvol(s1).unwrap();
    v.select_subvol(s1).unwrap();
    v.delete_subvol(FIRST_SUBVOL).unwrap();
    clean(&mut v);
    // More commits than the ring has slots.
    let root = v.root().unwrap();
    for i in 0..6u8 {
        let f = v
            .create(root, alloc::format!("after-{i}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i + 1; 5000]).unwrap();
    }
    clean(&mut v);
    let gen_before = v.store.generation();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (6000, 0)).unwrap();
    assert!(!v.store.is_read_only(), "mounted read-only");
    assert_eq!(
        v.store.generation(),
        gen_before + 1,
        "newest commit (the clean unmount)"
    );
    assert_eq!(v.selected_subvol(), s1);
    let root = v.root().unwrap();
    for i in 0..6u8 {
        let f = v
            .lookup(root, alloc::format!("after-{i}").as_bytes())
            .unwrap();
        let mut b = vec![0u8; 5000];
        v.read_at(f, 0, &mut b).unwrap();
        assert_eq!(b, vec![i + 1; 5000]);
    }
    clean(&mut v);
    let g = v.store.generation();
    let dev = v.into_dev();
    let mut sc = alloc::boxed::Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!(b.generation(), g, "boot reader opens the engine's commit");
    assert_eq!(b.subvolume(), Ok(s1));
    let f = b.lookup(b"/after-5", &mut sc).unwrap();
    let mut buf = vec![0u8; 5000];
    assert_eq!(b.read(&f, 0, &mut buf, &mut sc).unwrap(), 5000);
    assert_eq!(buf, vec![6u8; 5000]);
}

/// Clean subvolumes cost no reclamation budget, and a
/// budget is never exceeded. A closed orphan in the last of six
/// subvolumes is reclaimed by `reclaim(1)`.
#[test]
fn reclaim_budget_is_not_spent_on_clean_subvolumes() {
    let mut v = vol(8192, 1024);
    populate(&mut v);
    let mut last = 0;
    for i in 0..5 {
        last = v
            .snapshot(alloc::format!("s{i}").as_bytes(), false)
            .unwrap();
    }
    v.select_subvol(last).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"orphan", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 9000]).unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"orphan").unwrap();
    v.forget_handle(f.ino);
    // (Selecting another subvolume would sync, and sync reclaims all.)
    let orphans = v.store.marks(last);
    assert_eq!(
        orphans.len(),
        1,
        "one committed orphan, in subvolume {last}"
    );
    let g0 = v.store.generation();
    assert_eq!(v.reclaim(1).unwrap(), 1, "the orphan is reclaimed");
    assert!(
        v.store.generation() - g0 <= 1,
        "budget 1: at most one commit"
    );
    assert_eq!(v.reclaim(1).unwrap(), 0, "nothing left");
    clean(&mut v);
}

/// Read-only access to another subvolume by id. A snapshot is
/// read while the live subvolume stays selected, with a handle open on
/// it and (batched) a running transaction; nothing is committed by the
/// reads. After the snapshot is deleted, its refs give `Stale`, never
/// another file's data.
#[test]
fn read_only_access_to_a_snapshot_by_subvolume_id() {
    for batched in [false, true] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"etc", 0o755).unwrap();
        let f = v.create(d, b"conf", 0o644).unwrap();
        v.write_at(f, 0, b"version 1").unwrap();
        v.symlink(root, b"link", b"etc/conf").unwrap();
        let snap = v.snapshot(b"before", true).unwrap();
        // The live subvolume moves on, with a handle open.
        v.write_at(f, 0, b"version 2").unwrap();
        v.create(d, b"new", 0o644).unwrap();
        v.open(f).unwrap();
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1 << 20,
            })
            .unwrap();
            v.write_at(f, 0, b"version 3").unwrap(); // a running batch
        }
        let gen0 = v.store.generation();
        let sroot = v.root_in(snap).unwrap();
        let sd = v.lookup_in(snap, sroot, b"etc").unwrap();
        let sf = v.lookup_in(snap, sd, b"conf").unwrap();
        let mut b = [0u8; 9];
        assert_eq!(v.read_at_in(snap, sf, 0, &mut b).unwrap(), 9);
        assert_eq!(&b, b"version 1");
        assert_eq!(v.getattr_in(snap, sf).unwrap().size, 9);
        let names: Vec<Vec<u8>> = v
            .readdir_in(snap, sd, 0, 100)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec![b"conf".to_vec()], "the snapshot has no 'new'");
        let sl = v.lookup_in(snap, sroot, b"link").unwrap();
        assert_eq!(v.readlink_in(snap, sl).unwrap(), b"etc/conf");
        assert_eq!(v.lookup_in(snap, sd, b"new"), Err(NxfsError::NotFound));
        // The live side is untouched: same selection, same handle, no commit.
        assert_eq!(v.selected_subvol(), FIRST_SUBVOL);
        assert_eq!(v.store.generation(), gen0, "reads commit nothing");
        let mut l = [0u8; 9];
        v.read_at(f, 0, &mut l).unwrap();
        assert_eq!(&l, if batched { b"version 3" } else { b"version 2" });
        v.release(f).unwrap();
        v.sync().unwrap();
        // Delete the snapshot: its refs are stale, never other data.
        v.delete_subvol(snap).unwrap();
        v.sync().unwrap();
        assert_eq!(v.read_at_in(snap, sf, 0, &mut b), Err(NxfsError::Stale));
        assert_eq!(v.getattr_in(snap, sf).map(|_| ()), Err(NxfsError::Stale));
        assert_eq!(v.lookup_in(snap, sd, b"conf"), Err(NxfsError::Stale));
        assert_eq!(v.root_in(snap).map(|_| ()), Err(NxfsError::Stale));
        clean(&mut v);
    }
}

/// An image with reclamation pending at mount: an unlinked 8 MiB file
/// (unlinked while open, then a crash) and, if `drop`, a large snapshot
/// that diverged from the live tree, marked for deletion but not dropped.
fn pending_image(drop: bool) -> crate::storage::MemoryDisk {
    let mut v = vol(32_768, 4096);
    let root = v.root().unwrap();
    let big = v.create(root, b"big", 0o644).unwrap();
    v.write_at(big, 0, &vec![9u8; 8 << 20]).unwrap();
    if drop {
        for i in 0..1500u32 {
            let f = v
                .create(root, alloc::format!("f{i:05}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &[i as u8; 3000]).unwrap();
        }
        let t = v.snapshot(b"old", false).unwrap();
        // Diverge: the live tree rewrites every file, so the snapshot
        // owns its own nodes and extents.
        for i in 0..1500u32 {
            let f = v
                .lookup(root, alloc::format!("f{i:05}").as_bytes())
                .unwrap();
            v.write_at(f, 0, &[!(i as u8); 3000]).unwrap();
        }
        v.store.begin().unwrap();
        v.edit_subvol(t, |sv| sv.flags |= SUBVOL_DELETING).unwrap();
        v.store.commit((1, 0)).unwrap();
    }
    v.open(big).unwrap();
    v.unlink(root, b"big").unwrap();
    v.into_dev() // crash with the handle open: the orphan stays pending
}

/// `mount_with` applies the cache cap from the first
/// node read, including mount-time reclamation, and `defer_reclaim`
/// leaves pending reclamation for bounded `reclaim(budget)` steps later.
/// Peak heap inside mount at cap 64 is bounded; the default mount is not.
#[test]
fn mount_with_caps_the_heap_of_mount_and_can_defer_reclamation() {
    use super::windows_tests::peak_of;
    let opts = |defer| MountOptions {
        cache_limit: 64,
        cache_bytes: None,
        defer_reclaim: defer,
        reclaim_on_request: false,
        ..MountOptions::default()
    };
    // The default mount with a large drop pending: the uncapped cache.
    // A clean volume (nothing pending).
    {
        let mut v = vol(32_768, 4096);
        let root = v.root().unwrap();
        for i in 0..1500u32 {
            let f = v
                .create(root, alloc::format!("f{i:05}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &[i as u8; 3000]).unwrap();
        }
        let d = v.unmount().unwrap();
        let o = opts(false);
        let (v, p) = peak_of(|| Volume::mount_with(d, false, (5000, 0), &o).unwrap());
        std::println!("MOUNT clean volume: peak {} KiB", p / 1024);
        assert!(p < 100 * 1024, "clean mount {} KiB", p / 1024);
        drop(v);
    }
    // (Each device copy is made outside the measured closure: a
    // MemoryDisk clone is the whole 128 MiB image.)
    let img = pending_image(true);
    let d = img.clone();
    let (v, p_default) = peak_of(|| Volume::mount(d, false, (5000, 0)).unwrap());
    drop(v);
    let mut capped = [0usize; 2]; // drop pending: [reclaim at mount, deferred]
    for (drop_pending, label) in [
        (false, "8 MiB orphan"),
        (true, "orphan + large snapshot drop"),
    ] {
        let img = pending_image(drop_pending);
        for defer in [false, true] {
            let d = img.clone();
            let o = opts(defer);
            let (mut v, p) = peak_of(|| Volume::mount_with(d, false, (5000, 0), &o).unwrap());
            std::println!(
                "MOUNT {label}, defer {defer}: peak {} KiB (default mount with drop: {} KiB)",
                p / 1024,
                p_default / 1024
            );
            assert!(p < 700 * 1024, "{label} defer {defer}: {} KiB", p / 1024);
            if drop_pending {
                capped[usize::from(defer)] = p;
            }
            assert_eq!(v.deferred_reclaim_errors, 0, "{label} defer {defer}");
            assert_eq!(v.reclaim_pending().unwrap(), defer, "{label} defer {defer}");
            if defer {
                // Bounded steps under the cap, until nothing is pending.
                let mut steps = 0;
                let mut worst = 0;
                while v.reclaim_pending().unwrap() {
                    let (r, p) = peak_of(|| v.reclaim(8));
                    r.unwrap();
                    worst = worst.max(p);
                    steps += 1;
                    assert!(steps < 10_000);
                }
                std::println!(
                    "RECLAIM(8) {label}: {steps} steps, worst step peak {} KiB",
                    worst / 1024
                );
                assert!(worst < 700 * 1024, "reclaim(8) peak {} KiB", worst / 1024);
            }
            clean(&mut v);
        }
    }
    // The gap the cap closes. (Before freed nodes left the cache,
    // the default mount took about 6.7 MiB here; now about 0.8 MiB.)
    // The allocator-locality policy halved the default mount (about
    // 800 KiB -> 430 KiB), so a ratio to it no longer measures the cap; the
    // deferred mount keeps the bound it had (a tenth of ~800 KiB).
    assert!(
        capped[0] < p_default && capped[1] < 80 * 1024,
        "cap 64 mount {} KiB, deferred {} KiB, default mount {} KiB",
        capped[0] / 1024,
        capped[1] / 1024,
        p_default / 1024
    );
}

/// A subvolume with a multi-level tree (1,500 files plus "big", 8 MiB
/// with an extent-backed xattr), and a snapshot of it.
fn snapshotted_multilevel() -> (Volume<crate::storage::MemoryDisk>, InodeRef, u64) {
    let mut v = vol(32_768, 4096);
    let root = v.root().unwrap();
    let big = v.create(root, b"big", 0o644).unwrap();
    v.write_at(big, 0, &vec![9u8; 8 << 20]).unwrap();
    v.set_xattr(big, b"user.blob", &vec![5u8; 9000], 0).unwrap();
    for i in 0..1500u32 {
        let f = v
            .create(root, alloc::format!("f{i:05}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 3000]).unwrap();
    }
    assert!(
        v.store.root_of(FIRST_SUBVOL).unwrap().level >= 1,
        "the tree has more than one level"
    );
    let s = v.snapshot(b"snap", false).unwrap();
    (v, big, s)
}

/// In a multi-level tree shared with a snapshot, freeing a
/// file's data must not come before deleting the item that maps it (the
/// shared leaf's copy-on-write pushes the snapshot's reference down to the
/// extent first). An unlinked pre-snapshot file is reclaimed, plainly and
/// as a crash orphan, with its xattr value; the snapshot keeps its copy;
/// deleting a snapshot that shares every leaf keeps the live data intact.
#[test]
fn reclaim_in_a_tree_shared_with_a_snapshot_never_frees_shared_data() {
    // Plain unlink, then crash orphan.
    for crash in [false, true] {
        let (mut v, big, snap) = snapshotted_multilevel();
        let root = v.root().unwrap();
        if crash {
            v.open(big).unwrap();
            v.unlink(root, b"big").unwrap();
            let img = v.into_dev();
            v = Volume::mount(img, false, (5000, 0)).unwrap();
        } else {
            v.unlink(root, b"big").unwrap();
        }
        assert_eq!(
            v.deferred_reclaim_errors, 0,
            "crash {crash}: reclamation succeeded"
        );
        assert!(
            !v.reclaim_pending().unwrap(),
            "crash {crash}: nothing pending"
        );
        clean(&mut v);
        // The snapshot still holds the file and its xattr.
        let sroot = v.root_in(snap).unwrap();
        let sb = v.lookup_in(snap, sroot, b"big").unwrap();
        let mut b = vec![0u8; 8 << 20];
        v.read_at_in(snap, sb, 0, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 9), "crash {crash}: snapshot data");
        let mut v = Volume::mount(v.unmount().unwrap(), false, (6000, 0)).unwrap();
        clean(&mut v);
    }
    // Deleting a snapshot that shares every leaf with the live tree.
    let (mut v, big, snap) = snapshotted_multilevel();
    v.delete_subvol(snap).unwrap();
    assert_eq!(v.deferred_reclaim_errors, 0, "the drop succeeded");
    clean(&mut v);
    let root = v.root().unwrap();
    let mut b = vec![0u8; 8 << 20];
    v.read_at(big, 0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 9), "live data after the drop");
    assert_eq!(v.get_xattr(big, b"user.blob").unwrap(), vec![5u8; 9000]);
    let f = v.lookup(root, b"f00777").unwrap();
    let mut s = [0u8; 3000];
    v.read_at(f, 0, &mut s).unwrap();
    assert!(s.iter().all(|&x| x == (777u32 as u8)));
}

/// With `MountOptions::reclaim_on_request`, nothing reclaims
/// implicitly: not mount, unlink, the last release, a shrinking truncate's
/// tail, delete_subvol, sync, fsync, select_subvol, snapshot,
/// set_durability or unmount. Every call stays bounded; all pending work
/// is done by `reclaim(budget)`. A subvolume marked deleting is invisible
/// at once (select and set_default refuse it, the *_in calls give Stale)
/// and its name is reused only after the drop. Peak heap and time of one
/// `reclaim(1)` step at cap 64 are measured.
#[test]
fn reclaim_on_request_makes_reclamation_explicit() {
    use super::windows_tests::peak_of;
    let opts = MountOptions {
        cache_limit: 64,
        cache_bytes: None,
        defer_reclaim: false,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let (v, _big, snap) = snapshotted_multilevel();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount_with(dev, false, (5000, 0), &opts).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    let root = v.root().unwrap();
    // A huge fragmented file: one extent per block (every other block).
    let frag = v.create(root, b"frag", 0o644).unwrap();
    for i in 0..3000u64 {
        v.write_at(frag, i * 8192, &[1u8; 4096]).unwrap();
    }
    let used0 = v.statfs().1;
    // Every path that used to reclaim at once now leaves the work pending.
    v.unlink(root, b"big").unwrap(); // closed file
    let o = v.lookup(root, b"f00001").unwrap();
    v.open(o).unwrap();
    v.unlink(root, b"f00001").unwrap();
    v.release(o).unwrap(); // last release of an unlinked file
    v.truncate(frag, 0).unwrap(); // more than one batch of extents: a tail
    v.delete_subvol(snap).unwrap();
    assert_eq!(v.deferred_reclaim_errors, 0);
    assert!(v.reclaim_pending().unwrap(), "work is pending");
    assert_eq!(v.select_subvol(snap), Err(NxfsError::NotFound));
    assert_eq!(v.set_default_subvol(snap), Err(NxfsError::NotFound));
    assert_eq!(v.root_in(snap).map(|_| ()), Err(NxfsError::Stale));
    assert_eq!(v.snapshot(b"snap", true).map(|_| ()), Err(NxfsError::Exist));
    let s2 = v.snapshot(b"other", true).unwrap();
    v.sync().unwrap();
    let f2 = v.lookup(root, b"f00002").unwrap();
    v.fsync(f2).unwrap();
    v.set_durability(Durability::PerCall).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert!(
        v.reclaim_pending().unwrap(),
        "still pending after the implicit paths"
    );
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
    assert!(r.pending.len() >= 3, "{:?}", r.pending);
    assert!(v.statfs().1 >= used0 - 64, "space held until reclaimed");
    // Unmount and mount do not reclaim either.
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount_with(dev, false, (6000, 0), &opts).unwrap();
    assert!(v.reclaim_pending().unwrap(), "pending across a remount");
    // Explicit steps, measured.
    let (mut steps, mut worst_heap, mut worst_ms) = (0u32, 0usize, 0f64);
    while v.reclaim_pending().unwrap() {
        let t = std::time::Instant::now();
        let (r, p) = peak_of(|| v.reclaim(1));
        r.unwrap();
        worst_ms = worst_ms.max(t.elapsed().as_secs_f64() * 1000.0);
        worst_heap = worst_heap.max(p);
        steps += 1;
        assert!(steps < 100_000);
    }
    std::println!(
        "R7 reclaim(1) at cap {}: {steps} steps, worst step heap {} KiB, worst step {:.1} ms (in-memory disk)",
        opts.cache_limit,
        worst_heap / 1024,
        worst_ms
    );
    assert!(
        worst_heap < 700 * 1024,
        "step heap {} KiB",
        worst_heap / 1024
    );
    clean(&mut v);
    assert!(v.statfs().1 < used0, "the space came back");
    // The name is free after the drop; the other snapshot is intact.
    v.snapshot(b"snap", true).unwrap();
    assert!(v.root_in(s2).is_ok());
}

/// Under `reclaim_on_request`, a file
/// truncated with a tail marker and then unlinked while still open made
/// every `reclaim(1)` spend its step on that marker (a no-op: the open
/// orphan owns the tail), report 1 finished, and never reach later markers,
/// other orphans or subvolume drops. Now, while anything not owned by an
/// open file is pending, every single `reclaim(1)` commits progress:
/// several open orphans with markers in a row, plain open orphans (no
/// marker), work in another subvolume and a pending drop. A step with
/// nothing it may do reports 0, and the files' space comes back after their
/// last release.
#[test]
fn reclaim_steps_are_not_starved_by_an_open_unlinked_truncated_file() {
    let opts = MountOptions {
        cache_limit: 64,
        cache_bytes: None,
        defer_reclaim: false,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = vol(16_384, 4096);
    let root = v.root().unwrap();
    // Fragmented files (more than one batch of extents each). The open
    // ones are created first, so their markers sort before `h`'s.
    let names: [&[u8]; 4] = [b"f1", b"f2", b"f3", b"h"];
    let mut files = Vec::new();
    for n in names {
        files.push(v.create(root, n, 0o644).unwrap());
    }
    for i in 0..100u64 {
        for (j, &f) in files.iter().enumerate() {
            v.write_at(f, i * 8192, &[j as u8 + 1; 4096]).unwrap();
        }
    }
    for n in [b"p1", b"p2", b"c1"] {
        let p = v.create(root, n, 0o644).unwrap();
        v.write_at(p, 0, &[7u8; 20_000]).unwrap();
    }
    let c = v.snapshot(b"c", false).unwrap(); // a writable clone
    let s = v.snapshot(b"s", true).unwrap();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount_with(dev, false, (5000, 0), &opts).unwrap();
    // Work in the clone: a closed file unlinked there.
    v.select_subvol(c).unwrap();
    let croot = v.root().unwrap();
    v.unlink(croot, b"c1").unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let root = v.root().unwrap();
    let mut open = Vec::new();
    for n in [b"f1", b"f2", b"f3"] {
        let f = v.lookup(root, n).unwrap();
        v.open(f).unwrap();
        v.truncate(f, 0).unwrap(); // a tail marker
        v.unlink(root, n).unwrap(); // an orphan, still open
        open.push(f);
    }
    for n in [b"p1", b"p2"] {
        let p = v.lookup(root, n).unwrap();
        v.open(p).unwrap();
        v.unlink(root, n).unwrap(); // a plain open orphan
        open.push(p);
    }
    let h = v.lookup(root, b"h").unwrap();
    v.truncate(h, 0).unwrap(); // a tail marker (live, closed)
    v.delete_subvol(s).unwrap(); // a pending drop
    assert!(v.reclaim_pending().unwrap());
    let open_inos: Vec<u64> = open.iter().map(|r| r.ino).collect();
    let pending_keys = |v: &mut Volume<MemoryDisk>| -> Vec<(u64, u8, u64)> {
        let mut out = Vec::new();
        for (id, flags) in v.subvol_entries().unwrap() {
            if flags & SUBVOL_DELETING != 0 {
                out.push((id, T_SUBVOL, 0));
            } else {
                let marks = v.store.marks(id);
                out.extend(marks.into_iter().map(|ino| (id, T_PENDING, ino)));
            }
        }
        out
    };
    let blocked = |k: &(u64, u8, u64)| k.0 == FIRST_SUBVOL && open_inos.contains(&k.2);
    // Every step commits progress until only the open files' items remain.
    let mut steps = 0;
    loop {
        let left = pending_keys(&mut v);
        if left.iter().all(blocked) {
            break;
        }
        let g = v.statfs().2;
        let n = v.reclaim(1).unwrap();
        assert!(
            v.statfs().2 > g,
            "step {steps}: reclaim(1) returned {n} without progress: {left:?}"
        );
        steps += 1;
        assert!(steps < 200, "{left:?}");
    }
    let left = pending_keys(&mut v);
    assert_eq!(
        left.iter().filter(|k| k.1 == T_PENDING).count(),
        open.len(),
        "{left:?}"
    );
    // Nothing left that may run now: a step reports 0 and writes nothing.
    let g = v.statfs().2;
    assert_eq!(v.reclaim(1).unwrap(), 0, "a no-op step reports progress");
    assert_eq!(v.statfs().2, g, "a no-op step committed");
    assert!(
        v.reclaim_pending().unwrap(),
        "the open files' work is pending"
    );
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
    // Last releases: the orphans (and their tails) can go now.
    for f in open {
        v.release(f).unwrap();
    }
    let mut steps = 0;
    while v.reclaim_pending().unwrap() {
        v.reclaim(1).unwrap();
        steps += 1;
        assert!(steps < 2000, "{:?}", pending_keys(&mut v));
    }
    clean(&mut v);
    let mut v = remount(v);
    clean(&mut v);
}

#[test]
fn select_subvol_now_skips_reclaim_and_tracks_read_only() {
    use super::crypt::{
        KdfParams, MasterKey, NONCE_LEN, NewSlot, derive_keyfile_slot_key, derive_recovery_slot_key,
    };

    let mut v = vol(8192, 2048);
    assert!(!v.is_read_only());
    assert!(!v.is_volume_read_only());
    populate(&mut v);
    let c = v.snapshot(b"clone", false).unwrap();
    let ro = v.snapshot(b"ro", true).unwrap();
    let gone = v.snapshot(b"gone", false).unwrap();

    let master = MasterKey::from_bytes(&[0x11; 32]).unwrap();
    let slots = [
        NewSlot {
            slot_key: derive_keyfile_slot_key(&[0x22; 64]).unwrap(),
            kdf: KdfParams::None,
            nonce: [1u8; NONCE_LEN],
        },
        NewSlot {
            slot_key: derive_recovery_slot_key(&[0x33; 32]).unwrap(),
            kdf: KdfParams::None,
            nonce: [2u8; NONCE_LEN],
        },
    ];
    let vault = v.crypt_create(b"vault", &master, &slots).unwrap();

    // Mark `gone` deleting without dropping its tree.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    v.delete_subvol_later(gone).unwrap();
    v.set_durability(Durability::PerCall).unwrap();
    assert!(v.reclaim_pending().unwrap());

    // Selecting `ro` must not synchronously reclaim `gone`.
    v.select_subvol_now(ro).unwrap();
    assert_eq!(v.selected_subvol(), ro);
    assert!(v.is_read_only());
    assert!(!v.is_volume_read_only());
    assert!(v.reclaim_pending().unwrap());

    // Switching to writable clone updates subvolume read-only flag.
    v.select_subvol_now(c).unwrap();
    assert_eq!(v.selected_subvol(), c);
    assert!(!v.is_read_only());
    assert!(!v.is_volume_read_only());

    // Refused while a handle is open on the current subvolume.
    let root = v.root().unwrap();
    let a = v.lookup(root, b"a").unwrap();
    v.open(a).unwrap();
    assert_eq!(v.select_subvol_now(ro), Err(NxfsError::Invalid));
    v.release(a).unwrap();

    // Deleting, missing, and locked encrypted subvolumes are rejected.
    assert_eq!(v.select_subvol_now(gone), Err(NxfsError::NotFound));
    assert_eq!(v.select_subvol_now(9999), Err(NxfsError::NotFound));
    assert_eq!(v.select_subvol_now(vault), Err(NxfsError::Locked));

    // Read-only volume mount reports both flags true.
    let dev = v.unmount().unwrap();
    let v_ro = Volume::mount(dev, true, (2, 0)).unwrap();
    assert!(v_ro.is_read_only());
    assert!(v_ro.is_volume_read_only());
    let dev = v_ro.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (3, 0)).unwrap();
    clean(&mut v);
}

#[test]
fn read_only_snapshot_refuses_all_modifying_calls() {
    let mut v = vol(4096, 1024);
    populate(&mut v);
    let ro = v.snapshot(b"ro", true).unwrap();
    let before = tree_state(&mut v);
    v.select_subvol_now(ro).unwrap();
    assert!(v.is_read_only() && !v.is_volume_read_only());

    let root = v.root().unwrap();
    let a = v.lookup(root, b"a").unwrap();
    let d = v.lookup(root, b"dir").unwrap();
    let b = v.lookup(d, b"b").unwrap();

    assert_eq!(v.write_at(a, 0, b"x"), Err(NxfsError::ReadOnly));
    assert_eq!(v.clone_range(a, 0, b, 0, 4096), Err(NxfsError::ReadOnly));
    assert_eq!(v.fallocate(a, 0, 0, 4096), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.fallocate(a, FALLOC_KEEP_SIZE, 0, 4096),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(
        v.fallocate(a, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 4096),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(
        v.fallocate(a, FALLOC_ZERO_RANGE, 0, 4096),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.truncate(a, 0), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.truncate_setattr(a, 10, &SetAttr::default()),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(
        v.setattr(a, Some(0o600), None, None, None, None),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(
        v.setattr_with(a, &SetAttr::default()),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.create(root, b"new", 0o644), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.create_open(root, b"new2", 0o644),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.mkdir(root, b"nd", 0o755), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.mknod(root, b"fifo", S_IFIFO | 0o644, 0),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.symlink(root, b"sl", b"a"), Err(NxfsError::ReadOnly));
    assert_eq!(v.link(a, root, b"hl"), Err(NxfsError::ReadOnly));
    assert_eq!(v.unlink(root, b"a"), Err(NxfsError::ReadOnly));
    assert_eq!(v.rmdir(root, b"dir"), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.rename(root, b"a", root, b"a2", 0),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.set_xattr(a, b"user.k", b"v", 0), Err(NxfsError::ReadOnly));
    assert_eq!(v.remove_xattr(a, b"user.x"), Err(NxfsError::ReadOnly));

    // Read operations continue to succeed and leave state intact.
    assert!(v.getattr(a).is_ok());
    assert!(!v.readdir(root, 0, 100).unwrap().is_empty());
    let mut buf = [0u8; 4];
    assert_eq!(v.read_at(a, 0, &mut buf).unwrap(), 4);
    assert_eq!(buf, [1u8; 4]);
    assert!(v.get_xattr(a, b"user.x").is_ok());
    assert!(v.list_xattr(a).is_ok());
    assert_eq!(v.seek_data(a, 0).unwrap(), 0);
    assert!(v.seek_hole(a, 0).is_ok());
    v.open(a).unwrap();
    v.release(a).unwrap();
    assert_eq!(tree_state(&mut v), before);
    clean(&mut v);
}

#[test]
fn read_only_snapshot_after_remount_refuses_mutations_and_allows_sync() {
    use super::tests::{HKEY, UUID};

    let mut v = Volume::format_features(
        MemoryDisk::new(4096),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_LZ4 | WITH_INLINE,
    )
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![7; 5 * BLOCK]).unwrap();
    v.set_xattr(f, b"user.x", b"1", 0).unwrap();
    v.mkdir(root, b"d", 0o755).unwrap();
    let s = v.snapshot(b"s", true).unwrap();
    v.write_at(f, 0, &vec![9; 5 * BLOCK]).unwrap();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (2000, 0)).unwrap();
    v.select_subvol(s).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f").unwrap();
    let d = v.lookup(root, b"d").unwrap();
    assert_eq!(v.write_at(f, 0, b"x"), Err(NxfsError::ReadOnly));
    assert_eq!(v.create(root, b"n", 0o644), Err(NxfsError::ReadOnly));
    assert_eq!(v.mkdir(root, b"n", 0o755), Err(NxfsError::ReadOnly));
    assert_eq!(v.unlink(root, b"f"), Err(NxfsError::ReadOnly));
    assert_eq!(v.rmdir(root, b"d"), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.rename(root, b"f", root, b"g", 0),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.link(f, d, b"l"), Err(NxfsError::ReadOnly));
    assert_eq!(v.symlink(root, b"sl", b"t"), Err(NxfsError::ReadOnly));
    assert_eq!(v.truncate(f, 1), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.setattr(f, Some(0), None, None, None, None),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.set_xattr(f, b"user.x", b"2", 0), Err(NxfsError::ReadOnly));
    assert_eq!(v.set_xattr(f, b"user.x", b"1", 0), Err(NxfsError::ReadOnly));
    assert_eq!(v.remove_xattr(f, b"user.x"), Err(NxfsError::ReadOnly));
    assert_eq!(v.fallocate(f, 0, 0, 9 * B), Err(NxfsError::ReadOnly));
    assert_eq!(
        v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, B),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(
        v.fallocate(f, FALLOC_ZERO_RANGE, 0, B),
        Err(NxfsError::ReadOnly)
    );
    assert_eq!(v.clone_range(f, 0, f, 8 * B, B), Err(NxfsError::ReadOnly));
    assert_eq!(v.set_compression(f, true), Err(NxfsError::ReadOnly));
    let mut buf = vec![0; 5 * BLOCK];
    v.read_at(f, 0, &mut buf).unwrap();
    assert!(buf.iter().all(|&x| x == 7));
    v.fsync(f).unwrap();
    v.sync().unwrap();
    clean(&mut v);
}
