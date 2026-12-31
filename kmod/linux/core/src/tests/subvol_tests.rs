// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Mounting another subvolume than the default one: by name and by number. Snapshots of the
//! one that is mounted, the list, and deleting.

use super::*;
use nxfs::engine::format::FIRST_SUBVOL;

const ENOENT: i32 = 2;
const EEXIST: i32 = 17;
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

fn take(fs: *mut NxfsK, name: &[u8], read_only: bool, at: i64) -> Result<u64, i32> {
    let mut id = 0;
    match unsafe { nxfs_k_snapshot(fs, name.as_ptr(), name.len(), read_only, at, 7, &mut id) } {
        0 => Ok(id),
        rc => Err(rc),
    }
}

fn list_after(fs: *mut NxfsK, after: u64, room: u32) -> Result<(Vec<NxfsKSubvolInfo>, u64), i32> {
    let (mut count, mut default_id) = (room, 0);
    let mut out: Vec<NxfsKSubvolInfo> = Vec::with_capacity(room as usize);
    let rc = unsafe { nxfs_k_subvols(fs, after, out.as_mut_ptr(), &mut count, &mut default_id) };
    if rc != 0 {
        return Err(rc);
    }
    assert!(count <= room);
    // SAFETY: the call has written `count` entries.
    unsafe { out.set_len(count as usize) };
    Ok((out, default_id))
}

fn make(fs: *mut NxfsK, name: &[u8], at: i64) -> u64 {
    let (mut root, mut a) = (NxfsKAttr::default(), NxfsKAttr::default());
    assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
    let (dir, len) = (root.ino, name.len());
    let rc = unsafe { nxfs_k_create(fs, dir, name.as_ptr(), len, 0o600, 0, 0, at, 0, &mut a) };
    assert_eq!(rc, 0);
    a.ino
}

/// A snapshot has what was there, is on the device when the call returns, and is listed;
/// the mount goes on with its own subvolume.
#[test]
fn a_snapshot_of_the_mounted_subvolume() {
    reset_write_hook();
    let (mut img, ids) = volume_with_snapshots();
    let fs = try_mount(&mut img, NXFS_K_MNT_DEFER_RECLAIM, ptr::null()).unwrap();
    make(fs, b"before", 4000);
    let ro = take(fs, b"mounted-ro", true, 4001).unwrap();
    // Nothing more is needed for it: this is the device at the moment of the return.
    let at_once = img.disk.lock().unwrap().clone();
    make(fs, b"after", 4002);
    let rw = take(fs, b"mounted-rw", false, 4003).unwrap();
    assert!(ro > ids[SNAPSHOTS as usize - 1] && rw > ro);
    assert_eq!(same(fs, ptr::null()), (0, FIRST_SUBVOL));
    for (name, errno) in [
        (&b"mounted-ro"[..], EEXIST),
        (b"s3", EEXIST),
        (b"", EINVAL),
        (b"a/b", EINVAL),
    ] {
        assert_eq!(take(fs, name, true, 4004), Err(-errno), "{name:?}");
    }

    // The whole list, in one step and in many.
    let (all, default_id) = list_after(fs, 0, 1000).unwrap();
    assert_eq!(
        (all.len() as u64, default_id),
        (SNAPSHOTS + 3, FIRST_SUBVOL)
    );
    let mut again = Vec::new();
    loop {
        let after = again.last().map_or(0, |s: &NxfsKSubvolInfo| s.id);
        let (some, _) = list_after(fs, after, 7).unwrap();
        let end = some.len() < 7;
        again.extend(some);
        if end {
            break;
        }
    }
    assert!(again == all);
    assert_eq!(list_after(fs, 0, 0).unwrap().0.len(), 0);
    assert_eq!(list_after(fs, rw, 9).unwrap().0.len(), 0);
    let find = |id| *all.iter().find(|s| s.id == id).unwrap();
    let (a, b) = (find(ro), find(rw));
    assert_eq!(&a.name[..a.name_len as usize], b"mounted-ro");
    assert_eq!((a.flags, b.flags), (SUBVOL_INFO_READ_ONLY, 0));
    assert_eq!(
        (a.parent, a.created_sec, a.created_nsec),
        (FIRST_SUBVOL, 4001, 7)
    );
    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 4005, 0) }, 0);

    for (disk, n) in [(at_once, 1), (img.disk.lock().unwrap().clone(), 2)] {
        let mut v = Volume::mount(disk, false, (4006, 0)).unwrap();
        let rep = v.check();
        assert!(rep.ok(), "{:?}", rep.problems);
        for (id, after) in [(ro, false), (rw, true)].into_iter().take(n) {
            v.select_subvol(id).unwrap();
            let root = v.root().unwrap();
            assert!(v.lookup(root, b"before").is_ok());
            assert_eq!(v.lookup(root, b"after").is_ok(), after);
        }
    }
}

/// Data that a file had when the snapshot was taken stays as it was, also in blocks that
/// `fallocate` had reserved, and the check finds every block where it belongs.
#[test]
fn writes_after_a_snapshot_do_not_reach_it() {
    reset_write_hook();
    let (mut img, _) = volume_with_snapshots();
    let fs = try_mount(&mut img, NXFS_K_MNT_DEFER_RECLAIM, ptr::null()).unwrap();
    let f = make(fs, b"data", 4000);
    let page = nxfs::BLOCK_SIZE;
    let write = |off: usize, byte: u8, at| {
        let data = alloc::vec![byte; page];
        let times = NxfsKSetAttr::default();
        let none = ptr::null_mut();
        let (p, len) = (data.as_ptr(), data.len());
        unsafe { nxfs_k_write(fs, f, off as u64, p, len, &times, 0, at, 0, none) }
    };
    let mut a = NxfsKAttr::default();
    let len = 8 * page as u64;
    assert_eq!(
        unsafe { nxfs_k_fallocate(fs, f, 0, 0, len, 4001, 0, &mut a) },
        0
    );
    assert_eq!(write(0, 1, 4002), 0);
    let reserved = |off| unsafe { nxfs_k_write_is_reserved(fs, f, off, page as u64) };
    assert_eq!(reserved(page as u64), 1);
    let snap = take(fs, b"snap", true, 4003).unwrap();
    // They belong to the snapshot, too: a write needs new ones.
    assert_eq!(reserved(page as u64), 0);
    assert_eq!((write(0, 2, 4004), write(page, 3, 4005)), (0, 0));
    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 4006, 0) }, 0);

    let mut v = Volume::mount(img.disk.lock().unwrap().clone(), false, (4007, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{:?}", rep.problems);
    for (id, first, second) in [(FIRST_SUBVOL, 2, 3), (snap, 1, 0)] {
        v.select_subvol(id).unwrap();
        let root = v.root().unwrap();
        let r = v.lookup(root, b"data").unwrap();
        let mut buf = alloc::vec![9; 2 * page];
        assert_eq!(v.read_at(r, 0, &mut buf).unwrap(), 2 * page);
        assert!(buf[..page].iter().all(|&b| b == first), "{id}");
        assert!(buf[page..].iter().all(|&b| b == second), "{id}");
    }
}

/// What is mounted or the default stays; of the others the space comes back with
/// `nxfs_k_reclaim_step`.
#[test]
fn a_subvolume_is_deleted_while_another_is_mounted() {
    reset_write_hook();
    let (mut img, ids) = volume_with_snapshots();
    let which = named(b"s2");
    let fs = try_mount(&mut img, NXFS_K_MNT_DEFER_RECLAIM, &which).unwrap();
    let delete = |id, at| unsafe { nxfs_k_delete_subvol(fs, id, at, 0) };
    assert_eq!(delete(ids[2], 4000), -EBUSY);
    assert_eq!(delete(FIRST_SUBVOL, 4001), -EINVAL);
    assert_eq!(delete(ids[SNAPSHOTS as usize - 1] + 9, 4002), -ENOENT);
    for (i, &id) in ids.iter().enumerate().skip(3) {
        assert_eq!(delete(id, 4003 + i as i64), 0);
        assert_eq!(delete(id, 4003 + i as i64), -ENOENT);
    }
    let (mut more, mut steps) = (1, 0);
    while more != 0 {
        let rc = unsafe { nxfs_k_reclaim_step(fs, 1, 0, 5000, 0, &mut more) };
        assert_eq!(rc, 0);
        steps += 1;
        assert!(steps < 10_000);
    }
    let left: Vec<u64> = list_after(fs, 0, 100)
        .unwrap()
        .0
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(left, [FIRST_SUBVOL, ids[0], ids[1], ids[2]]);
    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 5001, 0) }, 0);

    let ro = try_mount(&mut img, NXFS_K_MNT_RDONLY, ptr::null()).unwrap();
    assert_eq!(take(ro, b"x", true, 5002), Err(-EROFS));
    assert_eq!(unsafe { nxfs_k_delete_subvol(ro, ids[0], 5003, 0) }, -EROFS);
    assert_eq!(list_after(ro, 0, 100).unwrap().0.len(), 4);
    unsafe { nxfs_k_umount(ro) };
    let mut v = Volume::mount(img.disk.lock().unwrap().clone(), false, (5004, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{:?}", rep.problems);
}

/// Without memory each call says so. After that the volume is as before, or, if a commit
/// has failed, over.
#[test]
fn snapshot_calls_without_memory_say_so() {
    reset_write_hook();
    let (img, ids) = volume_with_snapshots();
    let disk = img.disk.lock().unwrap().clone();
    for what in 0..3 {
        for fail_at in 0.. {
            let mut img = TestImage {
                disk: Mutex::new(disk.clone()),
            };
            let fs = try_mount(&mut img, NXFS_K_MNT_DEFER_RECLAIM, ptr::null()).unwrap();
            // (Its own memory is not what the test is about.)
            let mut out: Vec<NxfsKSubvolInfo> = Vec::with_capacity(100);
            let (mut count, mut def, mut id) = (100, 0, 0);
            let session = fault_alloc::FaultSession::begin();
            session.arm_once(fail_at);
            let rc = match what {
                0 => unsafe { nxfs_k_snapshot(fs, b"n".as_ptr(), 1, true, 4000, 0, &mut id) },
                1 => unsafe { nxfs_k_delete_subvol(fs, ids[5], 4000, 0) },
                _ => unsafe { nxfs_k_subvols(fs, 0, out.as_mut_ptr(), &mut count, &mut def) },
            };
            let failed = session.disarm();
            let over = unsafe { nxfs_k_is_aborted(fs) } != 0;
            unsafe { nxfs_k_umount(fs) };
            session.finish();
            let mut v = Volume::mount(img.disk.into_inner().unwrap(), false, (4001, 0)).unwrap();
            let rep = v.check();
            assert!(rep.ok(), "{what} at {fail_at}: {:?}", rep.problems);
            if failed == 0 {
                assert_eq!(rc, 0);
                break;
            }
            assert!(
                rc == 0 || rc == -ENOMEM || over && rc == -EIO,
                "{what}: {rc} at {fail_at}"
            );
            assert!(fail_at < 5000, "unexpectedly many allocations");
        }
    }
}

fn read_stream(fs: *mut NxfsK, send: *mut NxfsKSend, room: usize) -> Result<Vec<u8>, i32> {
    let mut buf = alloc::vec![0; room];
    let len = loop {
        let mut len = room;
        match unsafe { nxfs_k_send_read(fs, send, buf.as_mut_ptr(), &mut len) } {
            0 => break len,
            rc if rc == -EAGAIN => {}
            rc => return Err(rc),
        }
    };
    buf.truncate(len);
    Ok(buf)
}

fn begin(fs: *mut NxfsK, id: u64, parent: u64) -> Result<*mut NxfsKSend, i32> {
    let mut send = ptr::null_mut();
    match unsafe { nxfs_k_send_begin(fs, id, parent, false, &mut send) } {
        0 => Ok(send),
        rc => {
            assert!(send.is_null());
            Err(rc)
        }
    }
}

/// The stream is the one that the engine makes of the volume when nobody uses it, whatever
/// the size of the reads and although the volume changes between them. The snapshots stay
/// until it ends.
#[test]
fn a_snapshot_is_sent_while_the_volume_changes() {
    reset_write_hook();
    let (mut img, ids) = volume_with_snapshots();
    let page = nxfs::BLOCK_SIZE;
    let (first, second) = {
        let mut disk = img.disk.lock().unwrap();
        let mut v = Volume::mount(disk.clone(), false, (3000, 0)).unwrap();
        let root = v.root().unwrap();
        let mut ids = Vec::new();
        for n in 0..2u8 {
            for i in 0..40 {
                let name = alloc::format!("data{n}-{i}");
                let r = v.create(root, name.as_bytes(), 0o644).unwrap();
                let data = alloc::vec![n * 100 + i; (i as usize + 1) * 1999];
                v.write_at(r, 3 * page as u64, &data).unwrap();
            }
            let name = alloc::format!("send{n}");
            ids.push(v.snapshot(name.as_bytes(), true).unwrap());
        }
        *disk = v.unmount().unwrap();
        (ids[0], ids[1])
    };
    let expect = |img: &TestImage, parent| {
        let disk = img.disk.lock().unwrap().clone();
        let mut v = Volume::mount(disk, true, (3001, 0)).unwrap();
        let mut out = Vec::new();
        v.send(second, parent, &SendOptions::new(), &mut out)
            .unwrap();
        out
    };
    let (full, part) = (expect(&img, None), expect(&img, Some(first)));
    assert!(part.len() < full.len());

    let fs = try_mount(&mut img, NXFS_K_MNT_DEFER_RECLAIM, ptr::null()).unwrap();
    let delete = |id| unsafe { nxfs_k_delete_subvol(fs, id, 3500, 0) };
    // (s0 is writable.)
    for (id, parent, errno) in [
        (ids[0], 0, EINVAL),
        (second, ids[0], EINVAL),
        (9999, 0, ENOENT),
        (second, 9999, ENOENT),
    ] {
        assert_eq!(begin(fs, id, parent), Err(-errno), "{id} {parent}");
    }
    let mut n = 0;
    for (parent, want, room) in [(0, &full, 5000), (first, &part, 65_536), (0, &full, 7)] {
        let send = begin(fs, second, parent).unwrap();
        let mut got = Vec::new();
        loop {
            let some = read_stream(fs, send, room).unwrap();
            if some.is_empty() {
                break;
            }
            got.extend(some);
            if n < 200 {
                n += 1;
                make(
                    fs,
                    alloc::format!("while{n}").as_bytes(),
                    4000 + i64::from(n),
                );
                assert_eq!(unsafe { nxfs_k_commit_batch(fs, 4300, 0) }, 0);
            }
            assert_eq!(delete(second), -EBUSY);
            if parent != 0 {
                assert_eq!(delete(parent), -EBUSY);
            }
        }
        assert!(got == *want, "{} bytes, not {}", got.len(), want.len());
        // The end stays the end.
        assert_eq!(read_stream(fs, send, room), Ok(Vec::new()));
        unsafe { nxfs_k_send_end(fs, send) };
    }
    // One that is not read to its end.
    let send = begin(fs, second, first).unwrap();
    assert_eq!(read_stream(fs, send, 100).unwrap(), part[..100]);
    unsafe { nxfs_k_send_end(fs, send) };
    assert_eq!((delete(first), delete(second)), (0, 0));
    assert_eq!(begin(fs, second, 0), Err(-ENOENT));
    assert_eq!(unsafe { nxfs_k_umount_clean(fs, 5000, 0) }, 0);
    let mut v = Volume::mount(img.disk.lock().unwrap().clone(), false, (5001, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{:?}", rep.problems);
}

/// A block that cannot be read ends the stream with the path of its file.
#[test]
fn a_stream_with_a_damaged_file_ends_with_an_error() {
    reset_write_hook();
    let mut v = Volume::mount(formatted_disk(16_384), false, (2000, 0)).unwrap();
    let root = v.root().unwrap();
    let above = v.mkdir(root, &[b'x'; 250], 0o755).unwrap();
    let dir = v.mkdir(above, b"dir", 0o755).unwrap();
    let page = nxfs::BLOCK_SIZE;
    for name in [b"a", b"b", b"c"] {
        let r = v.create(dir, name, 0o644).unwrap();
        v.write_at(r, 0, &alloc::vec![name[0]; 4 * page]).unwrap();
    }
    let id = v.snapshot(b"s", true).unwrap();
    let mut disk = v.unmount().unwrap();
    // The third block of "b" gets wrong bytes.
    let mut hits = 0;
    for block in 0..disk.total_blocks() {
        let mut buf = [0; nxfs::BLOCK_SIZE];
        disk.read_block(block, &mut buf).unwrap();
        if buf.iter().all(|&x| x == b'b') {
            hits += 1;
            if hits == 3 {
                buf[77] ^= 1;
                disk.write_block(block, &buf).unwrap();
            }
        }
    }
    assert_eq!(hits, 4);
    let mut img = Box::new(TestImage {
        disk: Mutex::new(disk),
    });
    let fs = try_mount(&mut img, NXFS_K_MNT_RDONLY, ptr::null()).unwrap();
    let send = begin(fs, id, 0).unwrap();
    let mut buf = alloc::vec![0; 1 << 16];
    let (rc, len) = loop {
        let mut len = buf.len();
        match unsafe { nxfs_k_send_read(fs, send, buf.as_mut_ptr(), &mut len) } {
            0 => assert!(len > 0, "the stream is complete"),
            rc if rc == -EAGAIN => {}
            rc => break (rc, len),
        }
    };
    assert_eq!(rc, linux_errno(NxfsError::Corrupted));
    // (The end of the path: a line of the kernel log has no room for more.)
    assert!(buf[..len].ends_with(b"xx/dir/b"), "{:?}", &buf[..len]);
    assert_eq!(len, 200);
    assert!(read_stream(fs, send, 100).is_err());
    // After an internal error there is nothing in the buffer.
    let mut len = buf.len();
    unsafe { (*fs).dead.store(true, Ordering::Relaxed) };
    assert_eq!(
        unsafe { nxfs_k_send_read(fs, send, buf.as_mut_ptr(), &mut len) },
        -EIO
    );
    assert_eq!(len, 0);
    unsafe { (*fs).dead.store(false, Ordering::Relaxed) };
    unsafe { nxfs_k_send_end(fs, send) };
    unsafe { nxfs_k_umount(fs) };
}
