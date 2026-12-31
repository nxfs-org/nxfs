// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Mounting another subvolume than the default one: by name and by number.

use super::*;
use nxfs::engine::format::FIRST_SUBVOL;

const ENOENT: i32 = 2;
/// More than `Volume::subvol_by_name` reads at a time.
const SNAPSHOTS: u64 = 70;

fn named(name: &[u8]) -> NxfsKSubvol {
    NxfsKSubvol {
        name: name.as_ptr(),
        name_len: name.len(),
        id: 0,
    }
}

fn numbered(id: u64) -> NxfsKSubvol {
    NxfsKSubvol {
        id,
        ..NxfsKSubvol::default()
    }
}

/// Snapshots `s0`, `s1`, ... of which each has one more file `f0`, `f1`, ...; every
/// second one is read-only. Then their numbers.
fn volume_with_snapshots() -> (Box<TestImage>, Vec<u64>) {
    let mut v = Volume::mount(formatted_disk(16_384), false, (2000, 0)).unwrap();
    let root = v.root().unwrap();
    let mut ids = Vec::new();
    for i in 0..SNAPSHOTS {
        let name = alloc::format!("f{i}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
        let name = alloc::format!("s{i}");
        ids.push(v.snapshot(name.as_bytes(), i % 2 == 1).unwrap());
    }
    let disk = Mutex::new(v.unmount().unwrap());
    (Box::new(TestImage { disk }), ids)
}

fn try_mount(
    img: &mut TestImage,
    flags: u32,
    subvol: *const NxfsKSubvol,
) -> Result<*mut NxfsK, i32> {
    let nblocks = img.disk.lock().unwrap().total_blocks();
    let mut opts = rw_opts(flags, 3000, 0);
    opts.subvol = subvol;
    let mut fs = ptr::null_mut();
    let dev = (img as *mut TestImage).cast();
    match unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) } {
        0 => Ok(fs),
        rc => {
            assert!(fs.is_null());
            Err(rc)
        }
    }
}

fn exists(fs: *mut NxfsK, name: &str) -> bool {
    let (mut root, mut a) = (NxfsKAttr::default(), NxfsKAttr::default());
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
    let rc = unsafe { nxfs_k_lookup(fs, root.ino, name.as_ptr(), name.len(), &mut a) };
    assert!(rc == 0 || rc == -ENOENT, "{rc}");
    rc == 0
}

fn same(fs: *mut NxfsK, subvol: *const NxfsKSubvol) -> (i32, u64) {
    let mut id = 0;
    let rc = unsafe { nxfs_k_same_subvol(fs, subvol, &mut id) };
    (rc, id)
}

#[test]
fn a_mount_shows_the_subvolume_that_was_asked_for() {
    reset_write_hook();
    let (mut img, ids) = volume_with_snapshots();
    let ro = NXFS_K_MNT_RDONLY;
    for i in [0, 1, 31, 32, 33, SNAPSHOTS - 1] {
        let (name, id) = (alloc::format!("s{i}"), ids[i as usize]);
        for which in [named(name.as_bytes()), numbered(id)] {
            let fs = try_mount(&mut img, ro, &which).unwrap();
            assert!(exists(fs, &alloc::format!("f{i}")));
            assert!(!exists(fs, &alloc::format!("f{}", i + 1)), "{name}");
            for other in [named(name.as_bytes()), numbered(id)] {
                assert_eq!(same(fs, &other), (0, id));
            }
            for other in [named(b"s2"), numbered(FIRST_SUBVOL), numbered(0)] {
                assert_eq!(same(fs, &other), (-EBUSY, id));
            }
            assert_eq!(same(fs, ptr::null()), (-EBUSY, id));
            assert_eq!(same(fs, &named(b"s")), (-ENOENT, id));
            assert_eq!(same(fs, &numbered(1)), (-ENOENT, id));
            unsafe { nxfs_k_umount(fs) };
        }
    }
    // With neither, the default one.
    for which in [ptr::null(), &numbered(0), &numbered(FIRST_SUBVOL)] {
        let fs = try_mount(&mut img, ro, which).unwrap();
        assert!(exists(fs, &alloc::format!("f{}", SNAPSHOTS - 1)));
        assert_eq!(same(fs, ptr::null()), (0, FIRST_SUBVOL));
        unsafe { nxfs_k_umount(fs) };
    }
    let both = NxfsKSubvol {
        id: ids[0],
        ..named(b"s0")
    };
    for (which, errno) in [
        (named(b"s"), ENOENT),
        (named(b"s700"), ENOENT),
        (named(b"S0"), ENOENT),
        (named(b""), EINVAL),
        (both, EINVAL),
        (numbered(1), ENOENT),
        (numbered(1 << 47), EINVAL),
        (numbered(1 << 62 | FIRST_SUBVOL), EINVAL),
        (numbered(ids[SNAPSHOTS as usize - 1] + 1), ENOENT),
    ] {
        assert_eq!(try_mount(&mut img, ro, &which), Err(-errno), "{which:?}");
    }
}

/// Writes go to the snapshot and to nothing else, and a read-only one takes none.
#[test]
fn a_snapshot_is_mounted_writable_unless_it_is_read_only() {
    reset_write_hook();
    let (mut img, ids) = volume_with_snapshots();
    let rw = NXFS_K_MNT_DEFER_RECLAIM;
    let before = img.disk.lock().unwrap().clone();
    assert_eq!(try_mount(&mut img, rw, &named(b"s1")), Err(-EROFS));
    // (A mount that is refused has written nothing.)
    let mut then = Volume::mount(before, true, (3000, 0)).unwrap();
    let mut now = Volume::mount(img.disk.lock().unwrap().clone(), true, (3000, 0)).unwrap();
    assert_eq!(now.store.generation(), then.store.generation());
    assert!(then.check().ok() && now.check().ok());

    let fs = try_mount(&mut img, NXFS_K_MNT_RDONLY, &named(b"s1")).unwrap();
    assert_eq!(unsafe { nxfs_k_remount(fs, &rw_opts(rw, 3001, 0)) }, -EROFS);
    assert!(exists(fs, "f1"));
    unsafe { nxfs_k_umount(fs) };

    let fs = try_mount(&mut img, rw, &named(b"s2")).unwrap();
    let (mut root, mut a) = (NxfsKAttr::default(), NxfsKAttr::default());
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
    let rc = unsafe {
        nxfs_k_create(
            fs,
            root.ino,
            b"new".as_ptr(),
            3,
            0o600,
            0,
            0,
            3002,
            0,
            &mut a,
        )
    };
    assert_eq!(rc, 0);
    let rc = unsafe { nxfs_k_unlink(fs, root.ino, b"f0".as_ptr(), 2, 3003, 0) };
    assert_eq!(rc, 0);
    // A remount keeps the subvolume.
    for flags in [NXFS_K_MNT_RDONLY, rw] {
        assert_eq!(unsafe { nxfs_k_remount(fs, &rw_opts(flags, 3004, 0)) }, 0);
        assert_eq!(same(fs, &named(b"s2")), (0, ids[2]));
        assert!(exists(fs, "new") && !exists(fs, "f0"));
    }
    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 3005, 0) }, 0);

    let mut v = Volume::mount(img.disk.lock().unwrap().clone(), false, (3006, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{:?}", rep.problems);
    for (id, new) in [(FIRST_SUBVOL, false), (ids[2], true), (ids[3], false)] {
        v.select_subvol(id).unwrap();
        let root = v.root().unwrap();
        assert_eq!(v.lookup(root, b"new").is_ok(), new, "{id}");
        assert_eq!(v.lookup(root, b"f0").is_ok(), !new, "{id}");
    }
}

/// The default subvolume can be another one than the first, and one that is being
/// deleted cannot be mounted.
#[test]
fn the_default_can_change_and_a_deleted_snapshot_is_gone() {
    reset_write_hook();
    let (mut img, ids) = volume_with_snapshots();
    {
        let mut disk = img.disk.lock().unwrap();
        let mut v = Volume::mount(disk.clone(), false, (3000, 0)).unwrap();
        v.set_default_subvol(ids[4]).unwrap();
        v.delete_subvol_later(ids[6]).unwrap();
        *disk = v.unmount().unwrap();
    }
    let ro = NXFS_K_MNT_RDONLY;
    let fs = try_mount(&mut img, ro, ptr::null()).unwrap();
    assert!(exists(fs, "f4") && !exists(fs, "f5"));
    assert_eq!(same(fs, &numbered(FIRST_SUBVOL)), (-EBUSY, ids[4]));
    unsafe { nxfs_k_umount(fs) };
    let fs = try_mount(&mut img, ro, &numbered(FIRST_SUBVOL)).unwrap();
    assert!(exists(fs, "f5"));
    assert_eq!(same(fs, ptr::null()), (-EBUSY, FIRST_SUBVOL));
    unsafe { nxfs_k_umount(fs) };
    for which in [named(b"s6"), numbered(ids[6])] {
        let fs = try_mount(&mut img, ro, ptr::null()).unwrap();
        assert_eq!(same(fs, &which), (-ENOENT, ids[4]));
        unsafe { nxfs_k_umount(fs) };
        assert_eq!(try_mount(&mut img, ro, &which), Err(-ENOENT));
    }
}

/// Without memory the mount fails with `ENOMEM`, never with "no such subvolume", and
/// nothing is left behind.
#[test]
fn a_mount_by_name_without_memory_says_so() {
    reset_write_hook();
    let (mut img, _) = volume_with_snapshots();
    let last = alloc::format!("s{}", SNAPSHOTS - 1);
    let which = named(last.as_bytes());
    for fail_at in 0.. {
        let session = fault_alloc::FaultSession::begin();
        session.arm_once(fail_at);
        let r = try_mount(&mut img, NXFS_K_MNT_RDONLY, &which);
        let failed = session.disarm();
        if let Ok(fs) = r {
            unsafe { nxfs_k_umount(fs) };
        }
        let live = session.finish();
        assert_eq!(live, 0, "{live} allocations left at {fail_at} ({r:?})");
        if failed == 0 {
            assert!(r.is_ok(), "{r:?}");
            break;
        }
        assert!(r.is_ok() || r == Err(-ENOMEM), "{r:?} at {fail_at}");
        assert!(fail_at < 2000, "unexpectedly many allocations");
    }
}
