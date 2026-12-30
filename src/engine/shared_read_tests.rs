// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Shared (`&self`) B-tree reads return exactly what the `&mut` reads
//! return: committed state, and the transaction view of an open batch
//! (shared-reads design, step 1).

use alloc::format;
use alloc::vec::Vec;

use super::format::{FIRST_SUBVOL, Key, ROOT_TREE};
use super::fs::{Durability, Volume};
use super::store::CUR_SUBVOL;
use crate::storage::MemoryDisk;

const UUID: [u8; 16] = [0x51; 16];
const HKEY: [u8; 16] = [0x52; 16];

/// Every key in `tree`, plus probes just below and above each one.
fn probes(v: &mut Volume<MemoryDisk>, tree: u64) -> Vec<Key> {
    let all = v.store.range(tree, Key::MIN, Key::MAX, usize::MAX).unwrap();
    // The subvolume trees span many leaves; the root tree is small.
    assert!(
        tree == ROOT_TREE || all.len() > 1000,
        "tree {tree}: {}",
        all.len()
    );
    let mut out = Vec::new();
    for (k, _) in all {
        out.push(k);
        out.push(Key::new(k.objectid, k.ty, k.offset.wrapping_add(1)));
        out.push(Key::new(k.objectid, k.ty, k.offset.wrapping_sub(1)));
    }
    out.push(Key::MIN);
    out.push(Key::MAX);
    out
}

fn assert_same(v: &mut Volume<MemoryDisk>, tree: u64) {
    let keys = probes(v, tree);
    for k in &keys {
        let a = v.store.get(tree, k).unwrap();
        assert_eq!(a, v.store.get_shared(tree, k).unwrap(), "get {k:?}");
        let a = v.store.seek_ge(tree, k).unwrap();
        assert_eq!(a, v.store.seek_ge_shared(tree, k).unwrap(), "seek_ge {k:?}");
        let a = v.store.seek_le(tree, k).unwrap();
        assert_eq!(a, v.store.seek_le_shared(tree, k).unwrap(), "seek_le {k:?}");
    }
    for w in keys.windows(2).step_by(7) {
        let (lo, hi) = if w[0] <= w[1] {
            (w[0], w[1])
        } else {
            (w[1], w[0])
        };
        for limit in [1, 3, 1000] {
            let a = v.store.range(tree, lo, hi, limit).unwrap();
            assert_eq!(a, v.store.range_shared(tree, lo, hi, limit).unwrap());
            let mut via = Vec::new();
            v.store
                .range_visit(tree, lo, hi, limit, |k, d| {
                    via.push((*k, d.to_vec()));
                    Ok(true)
                })
                .unwrap();
            let mut shared = Vec::new();
            v.store
                .range_visit_shared(tree, lo, hi, limit, |k, d| {
                    shared.push((*k, d.to_vec()));
                    Ok(true)
                })
                .unwrap();
            assert_eq!(via, a);
            assert_eq!(shared, a);
        }
    }
}

#[test]
fn shared_reads_match_exclusive_reads_committed_and_in_a_batch() {
    let mut v = Volume::format(MemoryDisk::new(65_536), UUID, HKEY, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    for i in 0..400 {
        let d = v.mkdir(root, format!("d{i:04}").as_bytes(), 0o755).unwrap();
        v.create(d, b"f", 0o644).unwrap();
    }
    v.sync().unwrap();
    // A small cache makes the shared path read from the device too.
    v.store.set_cache_limit(8);
    for tree in [ROOT_TREE, CUR_SUBVOL, FIRST_SUBVOL] {
        assert_same(&mut v, tree);
    }
    assert!(v.store.cache_accounting_ok());

    // An open batch: reads must see the uncommitted (dirty) view.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1_000_000,
    })
    .unwrap();
    for i in 0..300 {
        v.create(root, format!("batch-{i:04}").as_bytes(), 0o644)
            .unwrap();
    }
    for i in (0..400).step_by(3) {
        let d = v.lookup(root, format!("d{i:04}").as_bytes()).unwrap();
        v.unlink(d, b"f").unwrap();
    }
    for tree in [ROOT_TREE, CUR_SUBVOL] {
        assert_same(&mut v, tree);
    }
    v.store.set_cache_limit(0);
    assert_same(&mut v, CUR_SUBVOL);
    assert!(v.store.cache_accounting_ok());
}

/// Volume-level shared reads equal their `&mut` twins: attributes, name
/// lookups (found, missing, stale), symlinks (inline and block), file data
/// (inline, sparse, compressed, multi-run) and directory listings.
#[test]
fn volume_shared_reads_match_exclusive_reads() {
    use super::format::{WITH_INLINE, WITH_LZ4};
    use super::fs::{InodeRef, MAX_INLINE};
    use crate::error::NxfsError;

    let features = WITH_LZ4 | WITH_INLINE;
    let mut v = Volume::format_features(
        MemoryDisk::new(65_536),
        UUID,
        HKEY,
        (1000, 0),
        256,
        features,
    )
    .unwrap();
    let root = v.root().unwrap();
    let dir = v.mkdir(root, b"dir", 0o755).unwrap();
    for i in 0..300 {
        v.create(dir, format!("e{i:03}").as_bytes(), 0o644).unwrap();
    }
    let mut files = Vec::new();
    let inline = v.create(root, b"inline", 0o644).unwrap();
    v.write_at(inline, 0, &[0x31; 700]).unwrap();
    files.push(inline);
    let sparse = v.create(root, b"sparse", 0o644).unwrap();
    v.write_at(sparse, 3 * 4096 + 5, &[0x42; 9000]).unwrap();
    v.truncate(sparse, 20 * 4096 + 7).unwrap();
    files.push(sparse);
    let squashy = v.create(root, b"squashy", 0o644).unwrap();
    let text: Vec<u8> = (0..200_000u32).map(|i| (i / 97) as u8).collect();
    v.write_at(squashy, 0, &text).unwrap();
    files.push(squashy);
    let big = v.create(root, b"big", 0o644).unwrap();
    let noise: Vec<u8> = (0..600_000u64)
        .map(|i| (i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8)
        .collect();
    v.write_at(big, 0, &noise).unwrap();
    files.push(big);
    let short = v.symlink(root, b"short", b"target").unwrap();
    let long_target = alloc::vec![b'x'; MAX_INLINE + 40];
    let long = v.symlink(root, b"long", &long_target).unwrap();
    v.sync().unwrap();
    v.store.set_cache_limit(16);

    for r in [root, dir, inline, sparse, squashy, big, short, long] {
        assert_eq!(v.getattr(r), v.getattr_shared(r));
        assert_eq!(v.getattr_ino(r.ino), v.getattr_ino_shared(r.ino));
    }
    let stale = InodeRef {
        ino: big.ino,
        generation: big.generation + 1,
    };
    assert_eq!(v.getattr_shared(stale), Err(NxfsError::Stale));
    for name in [&b"inline"[..], b"big", b"dir", b"short", b"missing"] {
        assert_eq!(v.lookup(root, name), v.lookup_shared(root, name));
    }
    assert_eq!(v.lookup_shared(stale, b"x"), Err(NxfsError::Stale));
    assert_eq!(v.lookup_shared(big, b"x"), Err(NxfsError::NotDir));
    for r in [short, long, big] {
        assert_eq!(v.readlink(r), v.readlink_shared(r));
    }
    for &f in &files {
        let size = v.getattr(f).unwrap().size;
        for (off, len) in [
            (0, 1),
            (0, 4096),
            (100, 70_000),
            (4095, 2),
            (size / 2, 300_000),
        ] {
            let mut a = alloc::vec![0u8; len];
            let mut b = alloc::vec![0u8; len];
            let n = v.read_at(f, off, &mut a).unwrap();
            assert_eq!(v.read_at_shared(f, off, &mut b, (1000, 0)), Ok((n, false)));
            assert_eq!(a[..n], b[..n], "file {} off {off}", f.ino);
        }
    }
    for cookie in [0, 2, 150, 10_000] {
        for limit in [1, 7, 1000] {
            let mut a = Vec::new();
            v.readdir_visit(dir, cookie, limit, |e| {
                a.push((e.name.to_vec(), e.ino, e.ty, e.next));
                Ok(true)
            })
            .unwrap();
            let mut b = Vec::new();
            let due = v
                .readdir_visit_shared(dir, cookie, limit, (1000, 0), |e| {
                    b.push((e.name.to_vec(), e.ino, e.ty, e.next));
                    Ok(true)
                })
                .unwrap();
            assert_eq!(a, b);
            assert!(!due, "NoAtime is never due");
        }
    }
    assert!(v.store.cache_accounting_ok());
}

/// Under relatime a shared read reports atime as due exactly when the
/// exclusive read would write it; after the write it is no longer due.
#[test]
fn shared_reads_report_due_atime_once() {
    use super::fs::{AtimeMode, MountOptions};
    let mut v = Volume::format(MemoryDisk::new(16_384), UUID, HKEY, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, b"hello").unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    v.sync().unwrap();
    let opts = MountOptions {
        atime: AtimeMode::Relatime,
        ..MountOptions::default()
    };
    // Two days later: relatime updates an atime older than one day.
    let mut v = Volume::mount_with(v.into_dev(), false, (1000 + 2 * 86_400, 0), &opts).unwrap();
    let mut buf = [0u8; 5];
    assert_eq!(
        v.read_at_shared(f, 0, &mut buf, (1000 + 2 * 86_400, 0)),
        Ok((5, true))
    );
    assert!(
        v.readdir_visit_shared(d, 0, 10, (1000 + 2 * 86_400, 0), |_| Ok(true))
            .unwrap()
    );
    // Not from the middle of a listing.
    assert!(
        !v.readdir_visit_shared(d, 5, 10, (1000 + 2 * 86_400, 0), |_| Ok(true))
            .unwrap()
    );
    assert_eq!(v.read_at(f, 0, &mut buf), Ok(5));
    v.readdir_visit(d, 0, 10, |_| Ok(true)).unwrap();
    assert_eq!(
        v.read_at_shared(f, 0, &mut buf, (1000 + 2 * 86_400, 0)),
        Ok((5, false))
    );
    assert!(
        !v.readdir_visit_shared(d, 0, 10, (1000 + 2 * 86_400, 0), |_| Ok(true))
            .unwrap()
    );
    assert_eq!(v.getattr_shared(f).unwrap().atime, (1000 + 2 * 86_400, 0));
}

/// Shared readers judge atime by the caller's clock, not the volume's
/// (which only exclusive calls refresh): a volume idle since mount still
/// reports atime due once the caller's clock has moved on.
#[test]
fn shared_atime_uses_the_callers_clock() {
    use super::fs::{AtimeMode, MountOptions};
    let mut v = Volume::format(MemoryDisk::new(16_384), UUID, HKEY, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, b"hi").unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    v.create(d, b"x", 0o644).unwrap();
    v.sync().unwrap();
    let opts = MountOptions {
        atime: AtimeMode::Relatime,
        ..MountOptions::default()
    };
    // Volume clock: one hour after the writes. A first (exclusive) read
    // sets atime past mtime, so relatime is due again only a day later.
    let mut v = Volume::mount_with(v.into_dev(), false, (1000 + 3600, 0), &opts).unwrap();
    let mut buf = [0u8; 2];
    assert_eq!(v.read_at(f, 0, &mut buf), Ok(2));
    v.readdir(d, 0, 10).unwrap();
    let early = (1000 + 7200, 0);
    let late = (1000 + 3 * 86_400, 0);
    assert_eq!(v.read_at_shared(f, 0, &mut buf, early), Ok((2, false)));
    assert_eq!(v.read_at_shared(f, 0, &mut buf, late), Ok((2, true)));
    let (a, due) = v.readdir_shared(d, 0, 10, late).unwrap();
    assert!(due);
    let (b, due) = v.readdir_shared(d, 0, 10, early).unwrap();
    assert!(!due);
    assert_eq!(a.len(), 1);
    assert_eq!(a.len(), b.len());
}

/// Shared (`&self`) xattr reads (`get_xattr_shared`, `list_xattr_shared`)
/// match their `&mut` twins on inline, extent-backed, large, and
/// hash-colliding xattrs, directories, error cases, committed state and open
/// batches.
#[test]
fn shared_xattr_reads_match_exclusive_reads() {
    use super::fs::{InodeRef, XATTR_INLINE_MAX};
    use crate::error::NxfsError;

    let mut v = Volume::format(MemoryDisk::new(65_536), UUID, HKEY, (1000, 0)).unwrap();
    // Set before any item exists: a changed mask hides older items.
    v.set_hash_mask_for_tests(0x3);
    let root = v.root().unwrap();
    let empty_f = v.create(root, b"empty", 0o644).unwrap();
    let mixed_f = v.create(root, b"mixed", 0o644).unwrap();
    let coll_f = v.create(root, b"coll", 0o644).unwrap();
    let dir = v.mkdir(root, b"dir", 0o755).unwrap();

    let inline_max = alloc::vec![0x41u8; XATTR_INLINE_MAX];
    let extent_min = alloc::vec![0x42u8; XATTR_INLINE_MAX + 1];
    let extent_multi: Vec<u8> = (0..(12 * 4096 + 137)).map(|i| (i * 7 + 3) as u8).collect();
    let large_val: Vec<u8> = (0..(256 * 1024 + 31))
        .map(|i| ((i as u64).wrapping_mul(0x9e37_79b9) >> 24) as u8)
        .collect();

    v.set_xattr(mixed_f, b"user.empty", b"", 0).unwrap();
    v.set_xattr(mixed_f, b"user.small", b"hello", 0).unwrap();
    v.set_xattr(mixed_f, b"user.inline_max", &inline_max, 0)
        .unwrap();
    v.set_xattr(mixed_f, b"user.extent_min", &extent_min, 0)
        .unwrap();
    v.set_xattr(mixed_f, b"user.extent_multi", &extent_multi, 0)
        .unwrap();
    v.set_xattr(mixed_f, b"user.large", &large_val, 0).unwrap();
    v.set_xattr(dir, b"user.dir", b"dirval", 0).unwrap();
    v.set_xattr(dir, b"system.posix_acl_default", &[2, 0, 0, 0], 0)
        .unwrap();

    // Hash collisions and continuation chains (coll_f below).
    for i in 0..30u32 {
        let name = format!("user.c{i:02}");
        let val = if i % 5 == 0 {
            alloc::vec![(i as u8) ^ 0x55; XATTR_INLINE_MAX + 300]
        } else {
            alloc::vec![i as u8; 180]
        };
        v.set_xattr(coll_f, name.as_bytes(), &val, 0).unwrap();
    }
    v.remove_xattr(coll_f, b"user.c10").unwrap();
    v.sync().unwrap();

    let stale = InodeRef {
        ino: mixed_f.ino,
        generation: mixed_f.generation + 1,
    };
    let too_long = alloc::vec![b'a'; 256];
    let probe_names: Vec<Vec<u8>> = {
        let mut names = alloc::vec![
            b"".to_vec(),
            b"user.bad\0name".to_vec(),
            too_long,
            b"user.missing".to_vec(),
            b"security.capability".to_vec(),
            b"user.empty".to_vec(),
            b"user.small".to_vec(),
            b"user.inline_max".to_vec(),
            b"user.extent_min".to_vec(),
            b"user.extent_multi".to_vec(),
            b"user.large".to_vec(),
            b"user.dir".to_vec(),
            b"system.posix_acl_default".to_vec(),
            b"user.c00".to_vec(),
            b"user.c10".to_vec(),
            b"user.c29".to_vec(),
            b"user.batched".to_vec(),
        ];
        for i in 0..30u32 {
            names.push(format!("user.c{i:02}").into_bytes());
        }
        names
    };

    let check_all = |v: &mut Volume<MemoryDisk>| {
        for r in [empty_f, mixed_f, coll_f, dir, stale] {
            assert_eq!(v.list_xattr(r), v.list_xattr_shared(r), "list {r:?}");
            for name in &probe_names {
                assert_eq!(
                    v.get_xattr(r, name),
                    v.get_xattr_shared(r, name),
                    "get {r:?} {name:?}"
                );
            }
        }
        assert_eq!(
            v.get_xattr_shared(empty_f, b"user.x"),
            Err(NxfsError::NoData)
        );
        assert_eq!(v.list_xattr_shared(empty_f), Ok(Vec::new()));
        assert_eq!(v.get_xattr_shared(mixed_f, b""), Err(NxfsError::Invalid));
        assert_eq!(
            v.get_xattr_shared(mixed_f, b"user.bad\0name"),
            Err(NxfsError::Invalid)
        );
        assert_eq!(
            v.get_xattr_shared(mixed_f, &alloc::vec![b'a'; 256]),
            Err(NxfsError::ArgTooBig)
        );
        assert_eq!(
            v.get_xattr_shared(stale, b"user.small"),
            Err(NxfsError::Stale)
        );
        assert_eq!(v.list_xattr_shared(stale), Err(NxfsError::Stale));
        assert_eq!(
            v.get_xattr_shared(mixed_f, b"user.large").as_deref(),
            Ok(large_val.as_slice())
        );
    };

    v.store.set_cache_limit(8);
    check_all(&mut v);
    assert!(v.store.cache_accounting_ok());

    // Open batched transaction: uncommitted xattr mutations must agree too.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1_000_000,
    })
    .unwrap();
    v.set_xattr(mixed_f, b"user.batched", &[0x99; 5000], 0)
        .unwrap();
    v.set_xattr(mixed_f, b"user.small", b"updated", 0).unwrap();
    v.remove_xattr(mixed_f, b"user.inline_max").unwrap();
    check_all(&mut v);
    v.store.set_cache_limit(0);
    check_all(&mut v);
    assert!(v.store.cache_accounting_ok());
}

/// Shared (`&self`) seek reads (`seek_data_shared`, `seek_hole_shared`) match
/// their `&mut` twins across empty, inline, dense, sparse, preallocated,
/// compressed and stale files, at EOF/ENXIO boundaries, committed and in an
/// open batch.
#[test]
fn shared_seek_reads_match_exclusive_reads() {
    use super::format::{WITH_INLINE, WITH_LZ4};
    use super::fs::{FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, InodeRef};
    use crate::error::NxfsError;

    const B: u64 = 4096;
    let features = WITH_LZ4 | WITH_INLINE;
    let mut v = Volume::format_features(
        MemoryDisk::new(65_536),
        UUID,
        HKEY,
        (1000, 0),
        256,
        features,
    )
    .unwrap();
    let root = v.root().unwrap();

    let empty = v.create(root, b"empty", 0o644).unwrap();

    let inline = v.create(root, b"inline", 0o644).unwrap();
    v.write_at(inline, 0, &[0x31; 600]).unwrap();

    let dense = v.create(root, b"dense", 0o644).unwrap();
    v.write_at(dense, 0, &alloc::vec![0x22; (3 * B + 100) as usize])
        .unwrap();

    let sparse = v.create(root, b"sparse", 0o644).unwrap();
    v.write_at(sparse, 3 * B, &alloc::vec![0x44; (2 * B) as usize])
        .unwrap();
    v.fallocate(sparse, FALLOC_KEEP_SIZE, 8 * B, 3 * B).unwrap();
    v.write_at(sparse, 11 * B, &alloc::vec![0x55; (2 * B + 500) as usize])
        .unwrap();
    v.truncate(sparse, 16 * B + 123).unwrap();
    v.fallocate(sparse, FALLOC_KEEP_SIZE, 16 * B, 4 * B)
        .unwrap();

    let prealloc_only = v.create(root, b"prealloc_only", 0o644).unwrap();
    v.fallocate(prealloc_only, 0, 0, 6 * B).unwrap();

    let holes_only = v.create(root, b"holes_only", 0o644).unwrap();
    v.truncate(holes_only, 5 * B + 77).unwrap();

    let compressed = v.create(root, b"compressed", 0o644).unwrap();
    v.set_compression(compressed, true).unwrap();
    v.write_at(compressed, 0, &alloc::vec![b'A'; (12 * B) as usize])
        .unwrap();
    v.fallocate(
        compressed,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        4 * B,
        3 * B,
    )
    .unwrap();

    v.sync().unwrap();

    let stale = InodeRef {
        ino: sparse.ino,
        generation: sparse.generation + 1,
    };
    let files = [
        empty,
        inline,
        dense,
        sparse,
        prealloc_only,
        holes_only,
        compressed,
    ];

    let check_all = |v: &mut Volume<MemoryDisk>| {
        for &f in &files {
            let size = v.getattr(f).unwrap().size;
            let mut offsets = alloc::vec![
                0,
                1,
                B - 1,
                B,
                B + 1,
                size.saturating_sub(1),
                size,
                size.saturating_add(1),
                size.saturating_add(2 * B),
                u64::MAX,
            ];
            for blk in 1..=20u64 {
                offsets.push(blk * B - 1);
                offsets.push(blk * B);
                offsets.push(blk * B + 1);
            }
            for off in offsets {
                assert_eq!(
                    v.seek_data(f, off),
                    v.seek_data_shared(f, off),
                    "seek_data ino={} off={off}",
                    f.ino
                );
                assert_eq!(
                    v.seek_hole(f, off),
                    v.seek_hole_shared(f, off),
                    "seek_hole ino={} off={off}",
                    f.ino
                );
            }
        }
        assert_eq!(v.seek_data_shared(empty, 0), Err(NxfsError::NoSuchOffset));
        assert_eq!(v.seek_hole_shared(empty, 0), Err(NxfsError::NoSuchOffset));
        assert_eq!(v.seek_data_shared(inline, 0), Ok(0));
        assert_eq!(v.seek_hole_shared(inline, 0), Ok(600));
        assert_eq!(
            v.seek_data_shared(inline, 600),
            Err(NxfsError::NoSuchOffset)
        );
        assert_eq!(
            v.seek_data_shared(prealloc_only, 0),
            Err(NxfsError::NoSuchOffset)
        );
        assert_eq!(v.seek_hole_shared(prealloc_only, 500), Ok(500));
        assert_eq!(
            v.seek_hole_shared(prealloc_only, 6 * B),
            Err(NxfsError::NoSuchOffset)
        );
        assert_eq!(
            v.seek_data_shared(holes_only, 0),
            Err(NxfsError::NoSuchOffset)
        );
        assert_eq!(v.seek_data_shared(stale, 0), Err(NxfsError::Stale));
        assert_eq!(v.seek_hole_shared(stale, 0), Err(NxfsError::Stale));
    };

    v.store.set_cache_limit(8);
    check_all(&mut v);
    assert_eq!(v.seek_data_shared(sparse, 0), Ok(3 * B));
    assert_eq!(v.seek_hole_shared(sparse, 3 * B), Ok(5 * B));
    assert_eq!(v.seek_data_shared(sparse, 5 * B), Ok(11 * B));
    assert_eq!(v.seek_data_shared(sparse, 8 * B), Ok(11 * B));
    assert_eq!(v.seek_hole_shared(sparse, 8 * B), Ok(8 * B));
    assert_eq!(v.seek_hole_shared(sparse, 11 * B), Ok(14 * B));
    assert_eq!(
        v.seek_data_shared(sparse, 14 * B),
        Err(NxfsError::NoSuchOffset)
    );
    assert_eq!(v.seek_hole_shared(sparse, 16 * B), Ok(16 * B));
    assert_eq!(
        v.seek_hole_shared(sparse, 16 * B + 123),
        Err(NxfsError::NoSuchOffset)
    );
    assert!(v.store.cache_accounting_ok());

    // Open batched transaction: uncommitted data/hole changes agree too.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1_000_000,
    })
    .unwrap();
    v.write_at(sparse, 9 * B, &[0x77; 4096]).unwrap();
    v.fallocate(dense, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, B, B)
        .unwrap();
    check_all(&mut v);
    v.store.set_cache_limit(0);
    check_all(&mut v);
    assert!(v.store.cache_accounting_ok());
}
