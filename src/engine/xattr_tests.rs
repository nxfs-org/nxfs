// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Extended attributes.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    super::audit5_remount(v)
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn xattr_set_get_list_remove_semantics() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    assert!(v.list_xattr(f).unwrap().is_empty());
    assert_eq!(v.get_xattr(f, b"user.a"), Err(NxfsError::NoData));
    v.set_xattr(f, b"user.a", b"one", 0).unwrap();
    assert_eq!(v.get_xattr(f, b"user.a").unwrap(), b"one");
    assert_eq!(
        v.set_xattr(f, b"user.a", b"x", XATTR_CREATE),
        Err(NxfsError::Exist)
    );
    assert_eq!(
        v.set_xattr(f, b"user.b", b"x", XATTR_REPLACE),
        Err(NxfsError::NoData)
    );
    v.set_xattr(f, b"user.a", b"two", XATTR_REPLACE).unwrap();
    v.set_xattr(f, b"user.b", b"", XATTR_CREATE).unwrap(); // empty value is valid
    assert_eq!(v.get_xattr(f, b"user.b").unwrap(), b"");
    let mut names = v.list_xattr(f).unwrap();
    names.sort();
    assert_eq!(names, vec![b"user.a".to_vec(), b"user.b".to_vec()]);
    assert_eq!(v.getattr(f).unwrap().xattr_count, 2);
    assert_eq!(v.set_xattr(f, b"", b"x", 0), Err(NxfsError::Invalid));
    assert_eq!(v.set_xattr(f, b"a\0b", b"x", 0), Err(NxfsError::Invalid));
    assert_eq!(
        v.set_xattr(f, &[b'n'; 256], b"x", 0),
        Err(NxfsError::ArgTooBig)
    );
    assert_eq!(
        v.set_xattr(f, b"user.big", &vec![0u8; XATTR_VALUE_MAX + 1], 0),
        Err(NxfsError::ArgTooBig)
    );
    assert_eq!(
        v.set_xattr(f, b"user.c", b"x", XATTR_CREATE | XATTR_REPLACE),
        Err(NxfsError::Invalid)
    );
    // Directories and symlinks carry xattrs too.
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let s = v.symlink(root, b"s", b"f").unwrap();
    v.set_xattr(d, b"trusted.d", b"dir", 0).unwrap();
    v.set_xattr(s, b"security.s", b"lnk", 0).unwrap();
    v.remove_xattr(f, b"user.a").unwrap();
    assert_eq!(v.remove_xattr(f, b"user.a"), Err(NxfsError::NoData));
    clean(&mut v);
    let mut v = remount(v);
    assert_eq!(v.get_xattr(f, b"user.b").unwrap(), b"");
    assert_eq!(v.get_xattr(d, b"trusted.d").unwrap(), b"dir");
    assert_eq!(v.get_xattr(s, b"security.s").unwrap(), b"lnk");
    assert_eq!(v.getattr(f).unwrap().xattr_count, 1);
    // A stale handle is Stale, not NoData.
    let stale = InodeRef {
        ino: f.ino,
        generation: f.generation + 1,
    };
    assert_eq!(v.list_xattr(stale), Err(NxfsError::Stale));
    assert_eq!(v.get_xattr(stale, b"user.b"), Err(NxfsError::Stale));
    clean(&mut v);
}

#[test]
fn xattr_large_values_round_trip_and_free_their_blocks() {
    let mut v = vol(8192, 2048);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let base = v.statfs().1;
    for (name, len) in [
        (&b"user.edge"[..], XATTR_INLINE_MAX),
        (b"user.small-extent", XATTR_INLINE_MAX + 1),
        (b"user.100k", 100 * 1024),
        (b"user.max", XATTR_VALUE_MAX),
    ] {
        v.set_xattr(f, name, &pattern(len, len as u8), 0).unwrap();
    }
    assert!(v.statfs().1 > base + 256, "extent values allocate blocks");
    clean(&mut v);
    let mut v = remount(v);
    for (name, len) in [
        (&b"user.edge"[..], XATTR_INLINE_MAX),
        (b"user.small-extent", XATTR_INLINE_MAX + 1),
        (b"user.100k", 100 * 1024),
        (b"user.max", XATTR_VALUE_MAX),
    ] {
        assert_eq!(
            v.get_xattr(f, name).unwrap(),
            pattern(len, len as u8),
            "{name:?}"
        );
    }
    // Replace large by small, then remove: every block comes back.
    v.set_xattr(f, b"user.max", b"tiny", XATTR_REPLACE).unwrap();
    v.remove_xattr(f, b"user.100k").unwrap();
    v.remove_xattr(f, b"user.small-extent").unwrap();
    v.remove_xattr(f, b"user.edge").unwrap();
    v.remove_xattr(f, b"user.max").unwrap();
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

#[test]
fn xattr_value_corruption_is_detected() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_xattr(f, b"user.v", &pattern(20_000, 3), 0).unwrap();
    clean(&mut v);
    // Find a value block through the extent tree back-references.
    let r = v.extent_maps();
    let (&b, _) = r
        .data_extents
        .iter()
        .find(|(_, (_, br))| matches!(br, super::store::BackRef::Data { offset, .. } if *offset == XATTR_BACKREF_T))
        .unwrap();
    let mut blk = [0u8; BLOCK];
    v.store.dev.read_block(b, &mut blk).unwrap();
    blk[10] ^= 0xff;
    v.store.dev.write_block(b, &blk).unwrap();
    assert_eq!(v.get_xattr(f, b"user.v"), Err(NxfsError::Corrupted));
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("checksum mismatch")),
        "{:#?}",
        r.problems
    );
}

const XATTR_BACKREF_T: u64 = 1 << 63;

#[test]
fn xattr_many_and_colliding_names() {
    let mut v = vol(8192, 2048);
    v.set_hash_mask_for_tests(0); // all xattr names collide
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    for i in 0..300u32 {
        let name = alloc::format!("user.attr-{i:04}");
        v.set_xattr(f, name.as_bytes(), &pattern(i as usize % 700, i as u8), 0)
            .unwrap();
    }
    assert_eq!(v.list_xattr(f).unwrap().len(), 300);
    for i in (0..300u32).step_by(2) {
        v.remove_xattr(f, alloc::format!("user.attr-{i:04}").as_bytes())
            .unwrap();
    }
    for i in 0..300u32 {
        let r = v.get_xattr(f, alloc::format!("user.attr-{i:04}").as_bytes());
        if i % 2 == 0 {
            assert_eq!(r, Err(NxfsError::NoData));
        } else {
            assert_eq!(r.unwrap(), pattern(i as usize % 700, i as u8));
        }
    }
    clean(&mut v);
    let mut v = remount(v);
    v.set_hash_mask_for_tests(0);
    assert_eq!(v.list_xattr(f).unwrap().len(), 150);
    clean(&mut v);
}

#[test]
fn unlinking_a_file_frees_its_xattr_blocks() {
    let mut v = vol(8192, 2048);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 8192]).unwrap();
    for i in 0..5 {
        v.set_xattr(
            f,
            alloc::format!("user.x{i}").as_bytes(),
            &pattern(50_000, i),
            0,
        )
        .unwrap();
    }
    v.unlink(root, b"f").unwrap();
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

#[test]
fn xattr_full_volume_and_batched_semantics() {
    let mut v = vol(1024, 256);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_xattr(f, b"user.keep", &pattern(30_000, 1), 0)
        .unwrap();
    let mut i = 0u64;
    while v.write_at(f, i * 8192, &[1u8; 4096]).is_ok() {
        i += 1;
    }
    let g = v.store.generation();
    assert_eq!(
        v.set_xattr(f, b"user.huge", &pattern(400_000, 2), 0),
        Err(NxfsError::NoSpace)
    );
    assert_eq!(v.store.generation(), g, "refused before any change");
    v.remove_xattr(f, b"user.keep").unwrap(); // deletions use the reserve
    clean(&mut v);
    // Batched: not durable before sync.
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    v.set_xattr(f, b"user.b", &pattern(9000, 4), 0).unwrap();
    let mut v2 = Volume::mount(v.into_dev(), false, (1, 0)).unwrap();
    assert_eq!(v2.get_xattr(f, b"user.b"), Err(NxfsError::NoData));
    clean(&mut v2);
}

#[test]
fn fsck_checks_xattr_invariants() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_xattr(f, b"user.a", b"1", 0).unwrap();
    // Wrong xattr_count.
    let mut i = v.getattr(f).unwrap();
    i.xattr_count = 5;
    v.store.begin().unwrap();
    v.store
        .insert(FIRST_SUBVOL, Key::new(f.ino, T_INODE, 0), &i.encode())
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("xattr_count")),
        "{:#?}",
        r.problems
    );
    // An entry moved off its chain.
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_xattr(f, b"user.a", b"1", 0).unwrap();
    let (k, val) = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(f.ino, T_XATTR, 0))
        .unwrap()
        .unwrap();
    v.store.begin().unwrap();
    v.store.delete(FIRST_SUBVOL, &k).unwrap();
    v.store
        .insert(FIRST_SUBVOL, Key::new(f.ino, T_XATTR, k.offset + 7), &val)
        .unwrap();
    v.store.commit((2, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("collision chain")),
        "{:#?}",
        r.problems
    );
}
