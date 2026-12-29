// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Node cache shrinker entry points (`nxfs_k_cache_nodes`, `nxfs_k_shrink_cache`).

use super::*;

#[test]
fn shrink_cache_evicts_without_allocating_and_preserves_uncommitted_batch() {
    reset_write_hook();
    let disk = formatted_disk(8192);
    let nblocks = disk.total_blocks();
    let mut img = Box::new(TestImage {
        disk: Mutex::new(disk),
    });
    let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 10_000, 0);
    let dev = (&mut *img as *mut TestImage).cast();
    let mut fs = ptr::null_mut();
    assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);

    let mut root = NxfsKAttr::default();
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);

    for i in 0..400u32 {
        let name = alloc::format!("f{i:04}");
        let mut a = NxfsKAttr::default();
        let rc = unsafe {
            nxfs_k_create(
                fs,
                root.ino,
                name.as_ptr(),
                name.len(),
                0o644,
                0,
                0,
                10_001,
                0,
                &mut a,
            )
        };
        assert_eq!(rc, 0);
    }
    assert_eq!(unsafe { nxfs_k_commit_batch(fs, 10_002, 0) }, 0);
    let cached = unsafe { nxfs_k_cache_nodes(fs) };
    assert!(cached > 10, "expected >10 cached nodes, got {cached}");

    // Leave uncommitted changes in the open transaction.
    let mut dirty = NxfsKAttr::default();
    assert_eq!(
        unsafe {
            nxfs_k_create(
                fs,
                root.ino,
                b"dirty".as_ptr(),
                5,
                0o644,
                0,
                0,
                10_003,
                0,
                &mut dirty,
            )
        },
        0
    );
    let payload = alloc::vec![0xabu8; 2 * nxfs::BLOCK_SIZE];
    let rc = unsafe {
        nxfs_k_write(
            fs,
            dirty.ino,
            0,
            payload.as_ptr(),
            payload.len(),
            ptr::null(),
            0,
            10_004,
            0,
            ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0);
    let before = unsafe { nxfs_k_cache_nodes(fs) };
    assert!(before > 4, "expected >4 cached nodes, got {before}");

    // Shrink must not allocate at all.
    let session = fault_alloc::FaultSession::begin();
    session.arm_all();
    let mut left = usize::MAX;
    let freed = unsafe { nxfs_k_shrink_cache(fs, 4, &mut left) };
    assert_eq!(freed, 4);
    assert_eq!(left, before - 4);
    let rest = unsafe { nxfs_k_shrink_cache(fs, usize::MAX, &mut left) };
    assert_eq!(rest, before - 4);
    assert_eq!(left, 0);
    assert_eq!(unsafe { nxfs_k_shrink_cache(fs, 8, &mut left) }, 0);
    assert_eq!(left, 0);
    assert_eq!(session.disarm(), 0);
    let _ = session.finish();
    assert_eq!(unsafe { nxfs_k_cache_nodes(fs) }, 0);

    // Uncommitted file and data must still be present.
    let got_attr = lookup(fs, root.ino, b"dirty");
    assert_eq!(got_attr.ino, dirty.ino);
    let mut got = alloc::vec![0u8; payload.len()];
    let n = unsafe { nxfs_k_read(fs, dirty.ino, 0, got.as_mut_ptr(), got.len()) };
    assert_eq!(n, payload.len() as isize);
    assert_eq!(got, payload);

    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 10_005, 0) }, 0);
    let mut v = Volume::mount(img.disk.lock().unwrap().clone(), false, (20_000, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{:?}", rep.problems);
}

#[test]
fn shrink_cache_handles_null_dead_and_zero_args() {
    let mut left = 123usize;
    assert_eq!(unsafe { nxfs_k_cache_nodes(ptr::null_mut()) }, 0);
    assert_eq!(
        unsafe { nxfs_k_shrink_cache(ptr::null_mut(), 10, &mut left) },
        0
    );
    assert_eq!(left, 0);

    let (mut img, nblocks) = image();
    let fs = unsafe { mount(&mut img, nblocks) };
    let mut root = NxfsKAttr::default();
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
    let before = unsafe { nxfs_k_cache_nodes(fs) };
    assert!(before > 0);

    assert_eq!(unsafe { nxfs_k_shrink_cache(fs, 0, &mut left) }, 0);
    assert_eq!(left, before);
    assert_eq!(unsafe { nxfs_k_shrink_cache(fs, 1, ptr::null_mut()) }, 1);
    assert_eq!(unsafe { nxfs_k_cache_nodes(fs) }, before - 1);

    // Dead handle returns 0 and sets *left = 0 without touching the volume.
    unsafe { (*ptr::addr_of!((*fs).dead)).store(true, Ordering::Relaxed) };
    left = 99;
    assert_eq!(unsafe { nxfs_k_cache_nodes(fs) }, 0);
    assert_eq!(unsafe { nxfs_k_shrink_cache(fs, 10, &mut left) }, 0);
    assert_eq!(left, 0);
    unsafe { (*ptr::addr_of!((*fs).dead)).store(false, Ordering::Relaxed) };

    unsafe { nxfs_k_umount(fs) };
}

#[test]
fn shrink_cache_on_ro_mount() {
    let (mut img, nblocks) = image();
    let fs = unsafe { mount(&mut img, nblocks) };
    let mut root = NxfsKAttr::default();
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
    let ext = lookup(fs, root.ino, b"extents");
    let mut want = alloc::vec![0u8; ext.size as usize];
    assert_eq!(
        unsafe { nxfs_k_read(fs, ext.ino, 0, want.as_mut_ptr(), want.len()) },
        want.len() as isize
    );
    let cached = unsafe { nxfs_k_cache_nodes(fs) };
    assert!(cached > 0);

    let session = fault_alloc::FaultSession::begin();
    session.arm_all();
    let mut left = usize::MAX;
    let freed = unsafe { nxfs_k_shrink_cache(fs, usize::MAX, &mut left) };
    assert_eq!(freed, cached);
    assert_eq!(left, 0);
    assert_eq!(session.disarm(), 0);
    let _ = session.finish();

    let mut got = alloc::vec![0u8; ext.size as usize];
    assert_eq!(
        unsafe { nxfs_k_read(fs, ext.ino, 0, got.as_mut_ptr(), got.len()) },
        got.len() as isize
    );
    assert_eq!(got, want);
    unsafe { nxfs_k_umount(fs) };
}

/// The nodes of an inode can be dropped at any time. To read them again as a part of a
/// change must not fail for lack of memory; a call that only reads may.
#[test]
fn attributes_are_read_after_a_shrink_without_memory() {
    let (mut img, nblocks) = image();
    let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 10_000, 0);
    let dev = (&mut *img as *mut TestImage).cast();
    let mut fs = ptr::null_mut();
    assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);
    let mut root = NxfsKAttr::default();
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
    let ino = lookup(fs, root.ino, b"extents").ino;
    let mut left = usize::MAX;
    let mut out = NxfsKAttr::default();
    unsafe { nxfs_k_shrink_cache(fs, usize::MAX, &mut left) };
    assert_eq!(left, 0);

    let session = fault_alloc::FaultSession::begin();
    session.arm_all();
    assert_eq!(unsafe { nxfs_k_getattr(fs, ino, &mut out) }, -ENOMEM);
    assert_eq!(unsafe { nxfs_k_getattr_changing(fs, ino, &mut out) }, 0);
    session.disarm();
    let _ = session.finish();
    assert_eq!(out.ino, ino);
    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 10_005, 0) }, 0);
}
