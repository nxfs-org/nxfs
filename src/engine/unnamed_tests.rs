// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Files without a name (`O_TMPFILE`), and the whiteouts of overlayfs.

use alloc::vec;
use alloc::vec::Vec;

use super::crash_tests::CrashDisk;
use super::format::BLOCK;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const B: u64 = BLOCK as u64;

const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 100_000,
};

/// An open file without a name that holds `len` bytes of `7`.
fn unnamed<D: BlockDevice>(v: &mut Volume<D>, len: u64) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create_unnamed(root, 0o600).unwrap();
    v.open(f).unwrap();
    v.write_at(f, 0, &vec![7; len as usize]).unwrap();
    f
}

fn names<D: BlockDevice>(v: &mut Volume<D>, dir: InodeRef) -> Vec<Vec<u8>> {
    let all = v.readdir(dir, 0, 100).unwrap();
    all.into_iter().map(|e| e.name).collect()
}

#[test]
fn a_file_without_a_name_goes_with_its_last_release() {
    for batched in [false, true] {
        let mut v = vol(4096, 1024);
        if batched {
            v.set_durability(BATCHED).unwrap();
        }
        let root = v.root().unwrap();
        let before = (v.getattr(root).unwrap(), v.statfs());
        let f = unnamed(&mut v, 20 * B);
        let i = v.getattr(f).unwrap();
        assert_eq!((i.nlink, i.mode, i.size), (0, S_IFREG | 0o600, 20 * B));
        assert_eq!(names(&mut v, root), Vec::<Vec<u8>>::new());
        assert_eq!(v.getattr(root).unwrap().mtime, before.0.mtime);
        v.sync().unwrap();
        clean(&mut v);
        assert!(v.statfs().1 > before.1.1);
        // An ordinary link does not bring it back.
        assert_eq!(v.link(f, root, b"no"), Err(NxfsError::NotFound));
        v.release(f).unwrap();
        v.sync().unwrap();
        v.reclaim(u64::MAX).unwrap();
        assert!(v.getattr(f).is_err());
        assert_eq!(v.statfs().1, before.1.1);
        clean(&mut v);
    }
}

#[test]
fn a_file_without_a_name_gets_one() {
    for batched in [false, true] {
        let mut v = vol(4096, 1024);
        if batched {
            v.set_durability(BATCHED).unwrap();
        }
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        let f = unnamed(&mut v, 5 * B + 9);
        v.link_unnamed(f, d, b"name").unwrap();
        assert_eq!(v.getattr(f).unwrap().nlink, 1);
        v.link(f, root, b"second").unwrap();
        v.release(f).unwrap();
        v.sync().unwrap();
        assert_eq!(v.reclaim(u64::MAX), Ok(0), "no mark is left");
        clean(&mut v);
        let mut v = super::audit5_remount(v);
        assert_eq!(v.lookup(d, b"name").unwrap(), f);
        let mut got = vec![0; 6 * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut got), Ok(5 * BLOCK + 9));
        assert!(got[..5 * BLOCK + 9].iter().all(|&x| x == 7));
        v.unlink(d, b"name").unwrap();
        v.unlink(root, b"second").unwrap();
        v.sync().unwrap();
        assert!(v.getattr(f).is_err());
        clean(&mut v);

        // Only an open one: nobody else can say what it was.
        let f = unnamed(&mut v, B);
        v.sync().unwrap();
        v.forget_handle(f.ino);
        assert_eq!(v.link_unnamed(f, d, b"late"), Err(NxfsError::NotFound));
        // It is like any other file for the rest.
        let g = v.create(root, b"g", 0o644).unwrap();
        v.link_unnamed(g, d, b"g").unwrap();
        assert_eq!(v.getattr(g).unwrap().nlink, 2);
        assert_eq!(v.link_unnamed(g, d, b"g"), Err(NxfsError::Exist));
        clean(&mut v);
    }
}

/// What is preallocated behind the end stays with the file when it gets a name.
#[test]
fn a_new_name_keeps_what_fallocate_has_reserved() {
    for batched in [false, true] {
        for tail in [false, true] {
            let mut v = vol(16_384, 2048);
            if batched {
                v.set_durability(BATCHED).unwrap();
            }
            let root = v.root().unwrap();
            let f = unnamed(&mut v, 3 * B);
            if tail {
                // Extents that a truncate leaves there, more than one step frees.
                for fb in 0..1200 {
                    v.write_at(f, (100 + 2 * fb) * B, &[9; BLOCK]).unwrap();
                }
                v.sync().unwrap();
                v.truncate(f, 3 * B).unwrap();
            }
            v.fallocate(f, FALLOC_KEEP_SIZE, 10 * B, 8 * B).unwrap();
            v.link_unnamed(f, root, b"f").unwrap();
            v.release(f).unwrap();
            for _ in 0..2 {
                v.sync().unwrap();
                v.reclaim(u64::MAX).unwrap();
                clean(&mut v);
                let mut at = 10 * B;
                while let Some(run) = v.next_run(f, at.max(3 * B)).unwrap() {
                    assert!(run.start == at && run.unwritten, "{run:?}");
                    at += run.len;
                }
                assert_eq!(at, 18 * B, "the space is gone");
                // Growing over it does not take it either.
                v.truncate(f, 12 * B).unwrap();
            }
            let mut got = vec![1; 9 * BLOCK];
            assert_eq!(v.read_at(f, 3 * B, &mut got), Ok(9 * BLOCK));
            assert!(got.iter().all(|&x| x == 0));
        }
    }
}

/// What a truncate has left behind the end is still freed, and never read.
#[test]
fn a_new_name_does_not_show_what_a_truncate_has_left() {
    let mut v = vol(16_384, 2048);
    let root = v.root().unwrap();
    let before = v.statfs().1;
    let f = unnamed(&mut v, 3 * B);
    for fb in 0..1200 {
        v.write_at(f, (3 + 2 * fb) * B, &[9; BLOCK]).unwrap();
    }
    v.truncate(f, 3 * B).unwrap();
    v.link_unnamed(f, root, b"f").unwrap();
    v.release(f).unwrap();
    clean(&mut v);
    v.truncate(f, 30 * B).unwrap();
    let mut got = vec![1; 27 * BLOCK];
    assert_eq!(v.read_at(f, 3 * B, &mut got), Ok(27 * BLOCK));
    assert!(got.iter().all(|&x| x == 0));
    v.sync().unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert_eq!(v.reclaim(u64::MAX), Ok(0));
    clean(&mut v);
    v.unlink(root, b"f").unwrap();
    assert_eq!(v.statfs().1, before);
    clean(&mut v);
}

#[test]
fn an_unnamed_file_takes_the_group_of_a_set_group_id_directory() {
    let mut v = vol(2048, 512);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    v.setattr(d, Some(0o2755), None, Some(77), None, None)
        .unwrap();
    v.set_creator(5, 6);
    let (a, b) = (
        v.create_unnamed(root, 0o600).unwrap(),
        v.create_unnamed(d, 0o600).unwrap(),
    );
    let (a, b) = (v.getattr(a).unwrap(), v.getattr(b).unwrap());
    assert_eq!((a.uid, a.gid, b.uid, b.gid), (5, 6, 5, 77));
    let file = v.create(root, b"file", 0o600).unwrap();
    assert_eq!(v.create_unnamed(file, 0o600), Err(NxfsError::NotDir));
}

/// After a power cut there is no trace of it, or the whole file with its name.
#[test]
fn a_power_cut_leaves_no_file_without_a_name() {
    for batched in [false, true] {
        let mut v = Volume::format(CrashDisk::new(2048), UUID, HKEY, (50, 0)).unwrap();
        let empty = v.statfs().1;
        if batched {
            v.set_durability(BATCHED).unwrap();
        }
        let base = v.store.dev.image();
        v.store.dev.clear_log();
        let root = v.root().unwrap();
        let f = unnamed(&mut v, 6 * B);
        v.sync().unwrap();
        v.link_unnamed(f, root, b"f").unwrap();
        v.sync().unwrap();
        v.release(f).unwrap();
        v.sync().unwrap();
        let (mut with, mut without) = (0, 0);
        for (k, img) in v.store.dev.crash_images(&base) {
            let mut v = Volume::mount(CrashDisk::from_image(img), false, (60, 0)).unwrap();
            v.reclaim(u64::MAX).unwrap();
            let r = v.check();
            assert!(r.ok(), "event {k}: {:#?}", r.problems);
            let root = v.root().unwrap();
            match v.lookup(root, b"f") {
                Ok(f) => {
                    let mut got = vec![0; 7 * BLOCK];
                    assert_eq!(v.read_at(f, 0, &mut got), Ok(6 * BLOCK), "event {k}");
                    assert!(got[..6 * BLOCK].iter().all(|&x| x == 7), "event {k}");
                    with += 1;
                }
                Err(e) => {
                    assert_eq!(e, NxfsError::NotFound, "event {k}");
                    assert_eq!(v.statfs().1, empty, "event {k}: space is lost");
                    without += 1;
                }
            }
        }
        assert!(with > 0 && without > 0, "{with} {without}");
    }
}

fn is_whiteout<D: BlockDevice>(v: &mut Volume<D>, r: InodeRef) -> bool {
    let i = v.getattr(r).unwrap();
    i.mode == S_IFCHR && i.rdev == 0 && i.nlink == 1 && i.size == 0
}

#[test]
fn rename_leaves_a_whiteout_at_the_old_name() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let (d, other) = (
        v.mkdir(root, b"d", 0o755).unwrap(),
        v.mkdir(root, b"other", 0o755).unwrap(),
    );
    v.set_creator(8, 9);
    for name in [&b"1"[..], b"2", b"3"] {
        v.create(d, name, 0o644).unwrap();
    }
    let list = |v: &mut Volume<MemoryDisk>, dir| names(v, dir).join(&b' ');
    // In one directory, to another, and over a file that exists.
    for (to, name, d_after, other_after) in [
        (d, &b"4"[..], &b"1 2 3 4"[..], &b""[..]),
        (other, b"5", b"1 2 3 4", b"5"),
        (other, b"5", b"1 2 3 4", b"5"),
        (d, b"3", b"1 2 3 4", b"5"),
    ] {
        let f = match v.lookup(d, b"2") {
            Ok(old) if is_whiteout(&mut v, old) => {
                v.unlink(d, b"2").unwrap();
                v.create(d, b"2", 0o644).unwrap()
            }
            r => r.unwrap(),
        };
        let place = |v: &mut Volume<MemoryDisk>| {
            let all = v.readdir(d, 0, 100).unwrap();
            all.into_iter().find(|e| e.name == b"2").unwrap().next
        };
        let before = place(&mut v);
        let made = v.rename_made(d, b"2", to, name, RENAME_WHITEOUT).unwrap();
        let made = made.unwrap();
        assert_eq!(v.lookup(d, b"2").unwrap(), made);
        assert!(is_whiteout(&mut v, made));
        let i = v.getattr(made).unwrap();
        assert_eq!((i.uid, i.gid), (8, 9));
        assert_eq!(v.lookup(to, name).unwrap(), f);
        assert_eq!(place(&mut v), before, "the name keeps its place");
        let mut sorted = v.readdir(d, 0, 100).unwrap();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let sorted: Vec<_> = sorted.into_iter().map(|e| e.name).collect();
        assert_eq!(sorted.join(&b' '), d_after);
        assert_eq!(list(&mut v, other), other_after);
        clean(&mut v);
    }
    // A directory is moved in the same way.
    v.mkdir(d, b"sub", 0o755).unwrap();
    let links = v.getattr(d).unwrap().nlink;
    let made = v.rename_made(d, b"sub", other, b"sub", RENAME_WHITEOUT);
    assert!(is_whiteout(&mut v, made.unwrap().unwrap()));
    assert_eq!(v.getattr(d).unwrap().nlink, links - 1);
    clean(&mut v);

    let both = RENAME_WHITEOUT | RENAME_NOREPLACE;
    assert_eq!(v.rename(d, b"1", d, b"3", both), Err(NxfsError::Exist));
    v.rename(d, b"1", d, b"new", both).unwrap();
    assert_eq!(
        v.rename(d, b"3", d, b"4", RENAME_WHITEOUT | RENAME_EXCHANGE),
        Err(NxfsError::Invalid)
    );
    // The same file, and the same name: nothing happens.
    let f = v.lookup(d, b"3").unwrap();
    v.link(f, d, b"hard").unwrap();
    assert_eq!(
        v.rename_made(d, b"3", d, b"hard", RENAME_WHITEOUT),
        Ok(None)
    );
    assert_eq!(v.rename_made(d, b"3", d, b"3", RENAME_WHITEOUT), Ok(None));
    assert_eq!(v.lookup(d, b"3").unwrap(), f);
    let mut v = super::audit5_remount(v);
    clean(&mut v);
}

#[test]
fn a_power_cut_leaves_the_old_name_or_the_whiteout() {
    let mut v = Volume::format(CrashDisk::new(2048), UUID, HKEY, (50, 0)).unwrap();
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.create(d, b"g", 0o644).unwrap();
    let base = v.store.dev.image();
    v.store.dev.clear_log();
    v.rename(root, b"f", d, b"g", RENAME_WHITEOUT).unwrap();
    let (mut old, mut new) = (0, 0);
    for (k, img) in v.store.dev.crash_images(&base) {
        let mut v = Volume::mount(CrashDisk::from_image(img), false, (60, 0)).unwrap();
        let r = v.check();
        assert!(r.ok(), "event {k}: {:#?}", r.problems);
        let (at, to) = (v.lookup(root, b"f").unwrap(), v.lookup(d, b"g").unwrap());
        if at == f {
            assert_ne!(to, f, "event {k}");
            old += 1;
        } else {
            assert!(is_whiteout(&mut v, at) && to == f, "event {k}");
            new += 1;
        }
    }
    assert!(old > 0 && new > 0, "{old} {new}");
}
