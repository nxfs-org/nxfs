// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair of items that exist but do not decode, and of volumes where little
//! is left to go by: nothing it does not understand may be deleted or freed.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::repair_lost_tests::Cut;
use super::store::{BackRef, ExtentItem};
use super::tests::UUID;
use crate::error::NxfsError;
use crate::format::items::subvol::{SubvolMut, SubvolRef};
use crate::format::node::NODE_MAGIC;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// Change trees by hand, in one commit.
fn edit<T>(v: &mut Vol, f: impl FnOnce(&mut Vol) -> T) -> T {
    v.store.begin().unwrap();
    let r = f(v);
    v.store.commit((1, 0)).unwrap();
    r
}

fn put(v: &mut Vol, tree: u64, k: Key, val: &[u8]) {
    edit(v, |v| v.store.insert(tree, k, val).unwrap());
}

fn items(v: &mut Vol, tree: u64) -> Vec<(Key, Vec<u8>)> {
    v.store.range(tree, Key::MIN, Key::MAX, usize::MAX).unwrap()
}

/// Mounted so that nothing but `repair` reclaims.
fn remount(v: Vol) -> Vol {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(v.into_dev(), false, (5, 0), &opts).unwrap()
}

struct Sample {
    v: Vol,
    d: InodeRef,
    f: InodeRef,
    sub: InodeRef,
    link: InodeRef,
}

/// `/d/f` (data, a big attribute, the second name `/hard`), `/d/sub/x`, and a
/// symlink `/d/link`.
fn sample() -> Sample {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![3u8; 30_000]).unwrap();
    v.set_xattr(f, b"user.big", &vec![1u8; 9000], 0).unwrap();
    v.link(f, root, b"hard").unwrap();
    let sub = v.mkdir(d, b"sub", 0o755).unwrap();
    let x = v.create(sub, b"x", 0o644).unwrap();
    v.write_at(x, 0, &[8u8; 5000]).unwrap();
    let link = v.symlink(d, b"link", b"sub/x").unwrap();
    clean(&mut v);
    Sample { v, d, f, sub, link }
}

fn assert_sample(v: &mut Vol) {
    let root = v.root().unwrap();
    let d = v.lookup(root, b"d").unwrap();
    let f = v.lookup(d, b"f").unwrap();
    assert_eq!(v.lookup(root, b"hard").unwrap(), f);
    let mut b = vec![0u8; 30_000];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 30_000);
    assert!(b.iter().all(|&x| x == 3));
    assert_eq!(v.get_xattr(f, b"user.big").unwrap(), vec![1u8; 9000]);
    let sub = v.lookup(d, b"sub").unwrap();
    let x = v.lookup(sub, b"x").unwrap();
    let mut b = vec![0u8; 5000];
    assert_eq!(v.read_at(x, 0, &mut b).unwrap(), 5000);
    assert!(b.iter().all(|&y| y == 8));
    let l = v.lookup(d, b"link").unwrap();
    assert_eq!(v.readlink(l).unwrap(), b"sub/x");
}

/// An inode item that does not decode is not a missing inode: its data, its
/// items, and the names of a directory's children stay. Once the item is right
/// again, the volume is as it was. A salvage gives the inode up, and says so.
#[test]
fn repair_leaves_an_inode_with_an_unreadable_item_alone() {
    for opts in [RepairOptions::default(), SALVAGE] {
        for (which, moved) in (0..10).map(|i| (i / 2, i % 2 == 1)) {
            let mut s = sample();
            let (what, ino) = [
                ("file", s.f.ino),
                ("directory", s.d.ino),
                ("inner directory", s.sub.ino),
                ("symlink", s.link.ino),
                ("root", ROOT_INO),
            ][which];
            let ctx = alloc::format!("{what}, moved {moved}, salvage {}", opts.salvage);
            let k = Key::new(ino, T_INODE, 0);
            let good = s.v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
            // Under a key that no inode item has, or cut off.
            let away = Key::new(ino, T_INODE, 7);
            edit(&mut s.v, |v| {
                let mut bad = good.clone();
                if moved {
                    v.store.delete(FIRST_SUBVOL, &k).unwrap();
                    v.store.insert(FIRST_SUBVOL, away, &good).unwrap();
                } else {
                    bad.truncate(159);
                    v.store.insert(FIRST_SUBVOL, k, &bad).unwrap();
                }
            });
            let before = items(&mut s.v, FIRST_SUBVOL);
            assert!(!s.v.check().ok(), "{ctx}");
            let log = s.v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            if opts.salvage {
                let named = match ino {
                    ROOT_INO => "the inode of the root directory could not be read".into(),
                    _ => alloc::format!("inode {ino} could not be read"),
                };
                assert_salvaged(&mut s, &log, &named, &ctx);
                let gone = |i: InodeRef| (i.ino == ino).then_some(NxfsError::Stale);
                for i in [s.d, s.f, s.sub, s.link] {
                    assert_eq!(s.v.getattr(i).err(), gone(i), "{ctx}: {log:#?}");
                }
                if ino != s.f.ino {
                    let mut b = vec![0u8; 30_000];
                    assert_eq!(s.v.read_at(s.f, 0, &mut b).unwrap(), 30_000, "{ctx}");
                    assert!(b.iter().all(|&x| x == 3), "{ctx}");
                }
                continue;
            }
            let named = alloc::format!("the item of inode {ino} cannot be read");
            assert!(
                log.refused.iter().any(|r| r.contains(&named)),
                "{ctx}: {log:#?}"
            );
            assert!(!log.after.ok(), "{ctx}");
            assert_eq!(items(&mut s.v, FIRST_SUBVOL), before, "{ctx}");
            assert!(s.v.in_use_but_free().unwrap().is_empty(), "{ctx}");
            edit(&mut s.v, |v| {
                v.store.delete(FIRST_SUBVOL, &away).unwrap();
                v.store.insert(FIRST_SUBVOL, k, &good).unwrap();
            });
            clean(&mut s.v);
            assert_sample(&mut s.v);
        }
    }
}

/// After a salvage the volume is in order, one of the losses is `named`, and there is
/// nothing left to do.
fn assert_salvaged(s: &mut Sample, log: &RepairLog, named: &str, ctx: &str) {
    assert_only_lost(&log.after, ctx);
    assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
    assert!(
        log.lost.iter().any(|l| l.contains(named)),
        "{ctx}: {named}: {log:#?}"
    );
    assert!(s.v.in_use_but_free().unwrap().is_empty(), "{ctx}");
    let mut again = s.v.repair(SALVAGE).unwrap();
    assert_only_lost(&again.after, ctx);
    again.after.problems.clear();
    assert_idle(&again, ctx);
}

/// Nothing is wrong but the blocks that stand for lost data.
fn assert_only_lost(r: &super::fsck::Report, ctx: &str) {
    let lost = |p: &alloc::string::String| p.contains(": lost data, bytes ");
    assert!(r.problems.iter().all(lost), "{ctx}: {:#?}", r.problems);
}

/// An unreadable item that a snapshot has as well: both are salvaged, each for
/// itself, and the leaf that only one has lost costs the other one nothing.
#[test]
fn a_salvage_leaves_an_unreadable_item_out_of_every_subvolume() {
    let mut s = sample();
    let root = s.v.root().unwrap();
    for i in 0..60 {
        let f =
            s.v.create(root, alloc::format!("z{i:02}").as_bytes(), 0o644)
                .unwrap();
        s.v.write_at(f, 0, &[i; 100]).unwrap();
    }
    let k = Key::new(s.f.ino, T_INODE, 0);
    let mut bad = s.v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    bad.truncate(159);
    put(&mut s.v, FIRST_SUBVOL, k, &bad);
    let snap = s.v.snapshot(b"snap", true).unwrap();
    let z = s.v.lookup(root, b"z59").unwrap();
    s.v.setattr(z, Some(0o600), None, None, None, None).unwrap();
    let mut last = 0;
    s.v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if n.is_leaf() && n.high.is_none() {
                last = b;
            }
            Ok(())
        })
        .unwrap();
    let mut dev = s.v.into_dev();
    dev.write_block(last, &[0; BLOCK]).unwrap();
    s.v = Volume::mount(dev, false, (3, 0)).unwrap();
    let log = s.v.repair(SALVAGE).unwrap();
    for id in [FIRST_SUBVOL, snap] {
        let told = alloc::format!("rebuilt subvolume {id}");
        assert!(log.actions.iter().any(|a| a.contains(&told)), "{log:#?}");
        let gone = alloc::format!("subvolume {id}): gone: inode {} could not", s.f.ino);
        assert!(log.lost.iter().any(|l| l.contains(&gone)), "{log:#?}");
    }
    assert_salvaged(&mut s, &log, "could not be read", "");
    let sroot = s.v.root_in(snap).unwrap();
    let z = s.v.lookup_in(snap, sroot, b"z59").unwrap();
    let mut b = [0; 100];
    assert_eq!(s.v.read_at_in(snap, z, 0, &mut b).unwrap(), 100);
    assert_eq!(b, [59; 100]);
}

fn first_of(v: &mut Vol, ino: u64, ty: u8) -> (Key, Vec<u8>) {
    let mut all = items(v, FIRST_SUBVOL).into_iter();
    all.find(|(k, _)| k.objectid == ino && k.ty == ty).unwrap()
}

/// The same for the other items of a subvolume.
#[test]
fn repair_keeps_what_an_unreadable_item_may_say() {
    for opts in [RepairOptions::default(), SALVAGE] {
        for (what, ty) in [
            ("extent", T_EXTENT_DATA),
            ("attribute", T_XATTR),
            ("symlink target", T_EXTENT_DATA),
            ("index", T_DIR_INDEX),
            ("hash", T_DIR_HASH),
            ("ref", T_INODE_REF),
        ] {
            let ctx = alloc::format!("{what}, salvage {}", opts.salvage);
            let mut s = sample();
            let ino = match ty {
                T_DIR_INDEX | T_DIR_HASH => s.d.ino,
                _ if what == "symlink target" => s.link.ino,
                _ => s.f.ino,
            };
            let (k, good) = first_of(&mut s.v, ino, ty);
            put(&mut s.v, FIRST_SUBVOL, k, &[0xff; 3]);
            let before = items(&mut s.v, FIRST_SUBVOL);
            assert!(!s.v.check().ok(), "{ctx}");
            let used = s.v.statfs().1;
            let log = s.v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            if opts.salvage && matches!(ty, T_EXTENT_DATA | T_XATTR) {
                assert_salvaged(&mut s, &log, "1 items that cannot be used", &ctx);
                match what {
                    "extent" => {
                        let mut b = [0; BLOCK];
                        let r = s.v.read_at(s.f, 0, &mut b);
                        assert_eq!(r, Err(NxfsError::Io), "{ctx}");
                        assert!(
                            log.lost
                                .iter()
                                .any(|l| l.contains("reading them now fails"))
                        );
                    }
                    "attribute" => {
                        let r = s.v.get_xattr(s.f, b"user.big");
                        assert_eq!(r, Err(NxfsError::NoData), "{ctx}");
                        assert!(
                            log.lost.iter().any(|l| l.contains("1 extended attributes")),
                            "{log:#?}"
                        );
                    }
                    _ => {
                        assert_eq!(s.v.getattr(s.link).err(), Some(NxfsError::Stale));
                        assert!(
                            log.lost.iter().any(|l| l.contains("symbolic link")),
                            "{log:#?}"
                        );
                    }
                }
                continue;
            }
            if opts.salvage {
                // Rebuilt from the items that say the same.
                assert!(log.after.ok(), "{ctx}: {log:#?}");
            } else {
                assert!(
                    log.refused.iter().any(|r| r.contains("cannot be read")),
                    "{ctx}: {log:#?}"
                );
                assert_eq!(items(&mut s.v, FIRST_SUBVOL), before, "{ctx}");
                assert_eq!(s.v.statfs().1, used, "{ctx}: something was freed");
                put(&mut s.v, FIRST_SUBVOL, k, &good);
            }
            clean(&mut s.v);
            assert_sample(&mut s.v);
        }
    }
}

/// With an extent item of a file unreadable, blocks that nothing else explains
/// stay allocated: here the extent of its data is lost as well. (A salvage gives the
/// item up: nobody can ask for these blocks any more.)
#[test]
fn repair_frees_no_block_that_an_unreadable_item_may_map() {
    for opts in [RepairOptions::default(), SALVAGE] {
        for no_inode in [false, true] {
            let mut s = sample();
            let (k, good) = first_of(&mut s.v, s.f.ino, T_EXTENT_DATA);
            let e = FileExtent::decode(&good).unwrap();
            let (ek, ev) = s.v.store.extent_containing(e.disk_start).unwrap();
            let ik = Key::new(s.f.ino, T_INODE, 0);
            edit(&mut s.v, |v| {
                v.store.insert(FIRST_SUBVOL, k, &[1; 5]).unwrap();
                v.store.delete(EXTENT_TREE, &ek).unwrap();
                if no_inode {
                    v.store.delete(FIRST_SUBVOL, &ik).unwrap();
                }
            });
            let ctx = alloc::format!("no inode {no_inode}, salvage {}", opts.salvage);
            let log = s.v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            if opts.salvage {
                let named = match no_inode {
                    true => "could not be read",
                    false => "reading them now fails",
                };
                assert_salvaged(&mut s, &log, named, &ctx);
                continue;
            }
            assert!(
                log.refused.iter().any(|r| r.contains("kept allocated")),
                "{ctx}: {log:#?}"
            );
            // New data goes elsewhere.
            let root = s.v.root().unwrap();
            let g = s.v.create(root, b"filler", 0o644).unwrap();
            let mut at = 0;
            while s.v.write_at(g, at, &vec![0xee; 16 * BLOCK]).is_ok() {
                at += 16 * BLOCK as u64;
            }
            for b in e.disk_start..e.disk_start + e.disk_len {
                assert_eq!(s.v.store.read_data(b).unwrap()[0], 3, "{ctx}: block {b}");
            }
            if no_inode {
                assert!(s.v.store.get(FIRST_SUBVOL, &k).unwrap().is_some(), "{ctx}");
                continue;
            }
            edit(&mut s.v, |v| {
                v.store.insert(FIRST_SUBVOL, k, &good).unwrap();
                v.store.insert(EXTENT_TREE, ek, &ev).unwrap();
            });
            s.v.unlink(root, b"filler").unwrap();
            assert_sample(&mut s.v);
        }
    }
}

/// A directory entry whose child is gone, with its hash item unreadable: the
/// entry stays, the rest of the volume is repaired.
#[test]
fn repair_goes_on_after_an_entry_it_cannot_remove() {
    let mut s = sample();
    let (hk, _) = first_of(&mut s.v, s.sub.ino, T_DIR_HASH);
    let (_, idx) = first_of(&mut s.v, s.sub.ino, T_DIR_INDEX);
    let x = decode_index(&idx).unwrap().0;
    let mut i = s.v.getattr(s.f).unwrap();
    i.nlink = 7;
    edit(&mut s.v, |v| {
        v.store.insert(FIRST_SUBVOL, hk, &[0xff; 3]).unwrap();
        let k = Key::new(s.f.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
    });
    remove_inode(&mut s.v, x, true);
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.refused.iter().any(|r| r.contains("not removed")),
        "{log:#?}"
    );
    // (The item that cannot be read can have names of it, so that stays.)
    assert_eq!(s.v.getattr(s.f).unwrap().nlink, 7);
    s.v.set_xattr(s.f, b"user.small", b"1", 0).unwrap();
}

/// Orphans whose counters are wrong stopped the whole repair. One that says it has
/// a link is not deleted: its name is lost.
#[test]
fn repair_corrects_the_counters_of_a_pending_orphan() {
    for (what, nlink, blocks) in [("nlink", 1, None), ("blocks", 0, Some(0))] {
        let mut s = sample();
        let root = s.v.root().unwrap();
        s.v = remount(s.v);
        s.v.open(s.f).unwrap();
        s.v.unlink(s.d, b"f").unwrap();
        s.v.unlink(root, b"hard").unwrap();
        let mut i = s.v.getattr(s.f).unwrap();
        assert_eq!(i.nlink, 0);
        i.nlink = nlink;
        i.blocks = blocks.unwrap_or(i.blocks);
        s.v.forget_handle(s.f.ino);
        let k = Key::new(s.f.ino, T_INODE, 0);
        put(&mut s.v, FIRST_SUBVOL, k, &i.encode());
        let used = s.v.statfs().1;
        let log =
            s.v.repair(RepairOptions::default())
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
        assert!(log.after.ok(), "{what}: {log:#?}");
        assert!(log.after.pending.is_empty(), "{what}: {log:#?}");
        assert_eq!(s.v.statfs().1 < used, nlink == 0, "{what}: {log:#?}");
        let left = s.v.getattr(s.f).map(|i| i.nlink);
        let want = if nlink == 0 {
            Err(NxfsError::Stale)
        } else {
            Ok(1)
        };
        assert_eq!(left, want, "{what}: {log:#?}");
    }
}

/// An orphan whose inode item is unreadable is not reclaimed, and does not
/// stop the repair of the rest.
#[test]
fn repair_leaves_an_orphan_it_cannot_read() {
    let mut s = sample();
    s.v = remount(s.v);
    s.v.unlink(s.d, b"f").unwrap();
    let root = s.v.root().unwrap();
    s.v.unlink(root, b"hard").unwrap();
    let k = Key::new(s.f.ino, T_INODE, 0);
    put(&mut s.v, FIRST_SUBVOL, k, &[9; 20]);
    let mut i = s.v.getattr(s.d).unwrap();
    i.nlink = 9;
    let dk = Key::new(s.d.ino, T_INODE, 0);
    put(&mut s.v, FIRST_SUBVOL, dk, &i.encode());
    let used = s.v.statfs().1;
    let log = s.v.repair(RepairOptions::default()).unwrap();
    let told = |r: &alloc::string::String| r.contains("nothing deleted was reclaimed");
    assert!(log.refused.iter().any(told), "{log:#?}");
    assert_eq!(s.v.getattr(s.d).unwrap().nlink, 3);
    assert_eq!(s.v.statfs().1, used);
}

/// `--salvage` of a subvolume of which nothing can be read (its only node is
/// lost) leaves an empty one, and rebuilds the others. If only its top node is
/// lost, that is built again, and nothing is missing.
#[test]
fn salvage_of_a_subvolume_without_a_readable_item_leaves_it_empty() {
    for (small, interrupted) in [(true, false), (false, false), (false, true)] {
        let ctx = alloc::format!("small {small}, interrupted {interrupted}");
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let count = if small { 3 } else { 80u8 };
        let name = |i: u8| alloc::format!("file-{i:03}").into_bytes();
        for i in 0..count {
            let f = v.create(root, &name(i), 0o644).unwrap();
            v.write_at(f, 0, &vec![i + 1; 6000]).unwrap();
        }
        let snap = v.snapshot(b"snap", true).unwrap();
        clean(&mut v);
        let top = v.store.root_of(snap).unwrap();
        assert_eq!(top.level == 0, small);
        // A leaf of the live tree as well, not shared with the snapshot.
        let mut leaf = None;
        if !small {
            let f = v.lookup(root, &name(70)).unwrap();
            v.setattr(f, Some(0o600), None, None, None, None).unwrap();
            let k = Key::new(f.ino, T_INODE, 0);
            v.store
                .walk(FIRST_SUBVOL, &mut |b, n| {
                    if n.is_leaf() && n.low <= k && n.high.is_none_or(|h| k < h) {
                        leaf = Some(b);
                    }
                    Ok(())
                })
                .unwrap();
        }
        let mut dev = v.into_dev();
        for b in leaf.into_iter().chain([top.block]) {
            dev.write_block(b, &[0; BLOCK]).unwrap();
        }
        let mut v = Volume::mount(dev, false, (3, 0)).unwrap();
        assert!(!v.check().ok(), "{ctx}");
        if interrupted {
            // An older version stopped here: one tree done, no copy of the
            // other one begun.
            v.test_salvage_one(FIRST_SUBVOL).unwrap();
            v = Volume::mount(v.into_dev(), false, (4, 0)).unwrap();
        }
        let log = v.repair(SALVAGE).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        // (One file can have its inode in the leaf before, and its data in the lost one.)
        let only_lost = |r: &super::fsck::Report| {
            let lost = |p: &alloc::string::String| p.contains(": lost data, bytes ");
            r.problems.iter().all(lost)
        };
        assert!(only_lost(&log.after), "{ctx}: {log:#?}");
        let mut v = Volume::mount(v.unmount().unwrap(), false, (5, 0)).unwrap();
        assert!(only_lost(&v.check()), "{ctx}");
        let sroot = v.root_in(snap).unwrap();
        let there = v.readdir_in(snap, sroot, 0, 1000).unwrap().len();
        assert_eq!(there, if small { 0 } else { usize::from(count) }, "{ctx}");
        let root = v.root().unwrap();
        let mut readable = 0u32;
        for i in 0..count {
            let Ok(f) = v.lookup(root, &name(i)) else {
                continue;
            };
            let mut b = vec![0u8; 6000];
            if v.read_at(f, 0, &mut b) == Ok(6000) && b == vec![i + 1; 6000] {
                readable += 1;
            }
        }
        assert!(
            readable * 4 >= u32::from(count) * 3,
            "{ctx}: {readable} files"
        );
    }
}

/// Take the entry for `child` out of `dir`, with its hash entry and ref.
fn take_name(v: &mut Vol, dir: u64, child: u64) {
    let all = items(v, FIRST_SUBVOL);
    edit(v, |v| {
        for (k, val) in &all {
            let hit = match k.ty {
                T_DIR_INDEX => k.objectid == dir && decode_index(val).unwrap().0 == child,
                T_DIR_HASH => {
                    k.objectid == dir && decode_hash(val).unwrap().1.iter().any(|e| e.ino == child)
                }
                T_INODE_REF => k.objectid == child && k.offset == dir,
                _ => false,
            };
            if hit {
                v.store.delete(FIRST_SUBVOL, k).unwrap();
            }
        }
    });
}

/// An unreachable directory with entries is not a deleted one, whatever its
/// link count says.
#[test]
fn repair_links_a_filled_directory_with_nlink_zero() {
    for opts in [RepairOptions::default(), SALVAGE] {
        let mut s = sample();
        take_name(&mut s.v, ROOT_INO, s.d.ino);
        let mut i = s.v.getattr(s.d).unwrap();
        i.nlink = 0;
        let k = Key::new(s.d.ino, T_INODE, 0);
        put(&mut s.v, FIRST_SUBVOL, k, &i.encode());
        let log = s.v.repair(opts).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        let root = s.v.root().unwrap();
        let lf = s.v.lookup(root, b"lost+found").unwrap();
        let name = alloc::format!("{}", s.d.ino);
        let d = s.v.lookup(lf, name.as_bytes()).unwrap();
        assert_eq!(d, s.d);
        assert_eq!(s.v.lookup(d, b"f").unwrap(), s.f);
        assert_eq!(s.v.lookup(d, b"sub").unwrap(), s.sub);
        // An empty one is a deleted one.
        let e = s.v.mkdir(root, b"e", 0o755).unwrap();
        take_name(&mut s.v, ROOT_INO, e.ino);
        let mut i = s.v.getattr(e).unwrap();
        i.nlink = 0;
        let k = Key::new(e.ino, T_INODE, 0);
        put(&mut s.v, FIRST_SUBVOL, k, &i.encode());
        let log = s.v.repair(opts).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert_eq!(s.v.getattr(e), Err(NxfsError::Stale));
    }
}

/// The children of a lost directory, and directories that only name each
/// other, are not lost by a repair, and the check after it reports them.
#[test]
fn repair_reports_what_it_cannot_reach() {
    let mut s = sample();
    let k = Key::new(s.sub.ino, T_INODE, 0);
    edit(&mut s.v, |v| v.store.delete(FIRST_SUBVOL, &k).unwrap());
    let (_, idx) = first_of(&mut s.v, s.sub.ino, T_DIR_INDEX);
    let x = s.v.inode_ref(decode_index(&idx).unwrap().0).unwrap();
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(!log.after.ok());
    let mut b = vec![0u8; 5000];
    assert_eq!(s.v.read_at(x, 0, &mut b).unwrap(), 5000);
    assert!(b.iter().all(|&y| y == 8));
    // With --salvage it gets a new name.
    let log = s.v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{log:#?}");

    // /d/sub, with /d moved into /d/sub.
    let mut s = sample();
    take_name(&mut s.v, ROOT_INO, s.d.ino);
    let mut i = s.v.getattr(s.sub).unwrap();
    let index = i.next_index;
    i.next_index += 1;
    i.nlink += 1;
    edit(&mut s.v, |v| {
        v.store.select_for_read(FIRST_SUBVOL);
        let k = Key::new(s.sub.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
        let name = b"back".to_vec();
        let k = Key::new(s.sub.ino, T_DIR_INDEX, index);
        let ty = file_type(S_IFDIR);
        v.store
            .insert(FIRST_SUBVOL, k, &encode_index(s.d.ino, ty, &name))
            .unwrap();
        v.add_ref(s.d.ino, s.sub.ino, index, &name).unwrap();
        let (ino, name) = (s.d.ino, name.clone());
        let e = HashEntry {
            ino,
            ty,
            index,
            name,
        };
        v.insert_hash_entry(s.sub.ino, e).unwrap();
    });
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    let circle = |l: &alloc::string::String| l.contains("in a circle") && l.contains("back");
    assert!(log.actions.iter().any(circle), "{log:#?}");
    let root = s.v.root().unwrap();
    let lf = s.v.lookup(root, b"lost+found").unwrap();
    let d = alloc::format!("{}", s.d.ino);
    assert_eq!(s.v.lookup(lf, d.as_bytes()), Ok(s.d));
    assert_eq!(s.v.lookup(s.d, b"sub"), Ok(s.sub));
    let mut b = vec![0u8; 30_000];
    assert_eq!(s.v.read_at(s.f, 0, &mut b).unwrap(), 30_000);
    assert!(b.iter().all(|&x| x == 3));
}

/// A name that only a hash item has and that leads to a missing inode goes, like
/// one with an index item. It stayed, and every later check reported it.
#[test]
fn repair_removes_a_dangling_name_without_an_index_item() {
    for opts in [RepairOptions::default(), SALVAGE] {
        let mut s = sample();
        let x = halve(&mut s.v, s.sub, b"x", Half::Index);
        // (With one item left it would stay, but for `--salvage`.)
        remove_inode(&mut s.v, x, !opts.salvage);
        let log = s.v.repair(opts).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert_eq!(s.v.lookup(s.sub, b"x"), Err(NxfsError::NotFound));
        // The name can be used again.
        s.v.create(s.sub, b"x", 0o644).unwrap();
        clean(&mut s.v);
        assert_idle(&s.v.repair(opts).unwrap(), "second");
    }
}

/// `/d` and `/d/sub`, each only in a hash item of the other one: repair must not
/// put back both index items and so build a circle that nothing leads to.
#[test]
fn repair_builds_no_circle_of_directories() {
    let mut s = sample();
    take_name(&mut s.v, ROOT_INO, s.d.ino);
    let mut i = s.v.getattr(s.sub).unwrap();
    let index = i.next_index;
    i.next_index += 1;
    i.nlink += 1;
    edit(&mut s.v, |v| {
        v.store.select_for_read(FIRST_SUBVOL);
        let k = Key::new(s.sub.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
        v.add_ref(s.d.ino, s.sub.ino, index, b"back").unwrap();
        let e = HashEntry {
            ino: s.d.ino,
            ty: file_type(S_IFDIR),
            index,
            name: b"back".to_vec(),
        };
        v.insert_hash_entry(s.sub.ino, e).unwrap();
    });
    halve(&mut s.v, s.d, b"sub", Half::Index);
    let log = s.v.repair(RepairOptions::default()).unwrap();
    let all = items(&mut s.v, FIRST_SUBVOL);
    let circle = [(s.d.ino, s.sub.ino), (s.sub.ino, s.d.ino)].map(|(dir, child)| {
        all.iter().any(|(k, v)| {
            (k.objectid, k.ty) == (dir, T_DIR_INDEX) && decode_index(v).unwrap().0 == child
        })
    });
    assert_ne!(circle, [true, true], "{log:#?}");
    let log = s.v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_eq!(s.v.lookup(s.d, b"f"), Ok(s.f));
    assert_eq!(s.v.lookup(s.d, b"sub"), Ok(s.sub));
}

/// As before, but `/d/sub` has a second index item, in a directory with a higher
/// number: that one must not hide that `/d` is above it.
#[test]
fn repair_builds_no_circle_below_a_directory_with_two_names() {
    let mut s = sample();
    let top = s.v.root().unwrap();
    let other = s.v.mkdir(top, b"other", 0o755).unwrap();
    take_name(&mut s.v, ROOT_INO, s.d.ino);
    let ty = file_type(S_IFDIR);
    let mut i = s.v.getattr(s.sub).unwrap();
    let index = i.next_index;
    i.next_index += 1;
    i.nlink += 1;
    edit(&mut s.v, |v| {
        v.store.select_for_read(FIRST_SUBVOL);
        let k = Key::new(s.sub.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
        v.add_ref(s.d.ino, s.sub.ino, index, b"back").unwrap();
        let e = HashEntry {
            ino: s.d.ino,
            ty,
            index,
            name: b"back".to_vec(),
        };
        v.insert_hash_entry(s.sub.ino, e).unwrap();
        let k = Key::new(other.ino, T_DIR_INDEX, 50);
        let val = encode_index(s.sub.ino, ty, b"two");
        v.store.insert(FIRST_SUBVOL, k, &val).unwrap();
    });
    let log = s.v.repair(RepairOptions::default()).unwrap();
    let all = items(&mut s.v, FIRST_SUBVOL);
    let has = |dir: u64, child: u64| {
        all.iter().any(|(k, v)| {
            (k.objectid, k.ty) == (dir, T_DIR_INDEX) && decode_index(v).unwrap().0 == child
        })
    };
    assert!(has(s.d.ino, s.sub.ino), "{log:#?}");
    assert!(!has(s.sub.ino, s.d.ino), "{log:#?}");
}

/// A hash entry of a missing inode has the name of a file whose own hash entry
/// is missing: one repair puts both right.
#[test]
fn repair_restores_a_name_that_a_dangling_entry_had() {
    let mut s = sample();
    halve(&mut s.v, s.d, b"f", Half::Hash);
    edit(&mut s.v, |v| {
        v.store.select_for_read(FIRST_SUBVOL);
        v.insert_hash_entry(s.d.ino, ghost(99, b"f")).unwrap();
    });
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_eq!(s.v.lookup(s.d, b"f"), Ok(s.f));
    assert_idle(&s.v.repair(RepairOptions::default()).unwrap(), "second");
}

/// A dangling entry that is left where it is, is not reported as gone.
#[test]
fn a_dangling_entry_goes_without_the_one_at_its_index() {
    let mut s = sample();
    let index = items(&mut s.v, FIRST_SUBVOL)
        .iter()
        .find(|(k, v)| {
            (k.objectid, k.ty) == (s.d.ino, T_DIR_INDEX) && decode_index(v).unwrap().0 == s.f.ino
        })
        .map(|(k, _)| k.offset)
        .unwrap();
    edit(&mut s.v, |v| {
        v.store.select_for_read(FIRST_SUBVOL);
        v.insert_hash_entry(s.d.ino, ghost(index, b"ghost"))
            .unwrap();
    });
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_eq!(log.lost.len(), 1, "{log:#?}");
    assert!(log.lost[0].contains("ghost"), "{log:#?}");
    assert_sample(&mut s.v);
}

/// The hash entry of a file that does not exist.
fn ghost(index: u64, name: &[u8]) -> HashEntry {
    HashEntry {
        ino: 9_999,
        ty: file_type(S_IFREG),
        index,
        name: name.to_vec(),
    }
}

/// Two hash entries for one name hide that another name has none.
#[test]
fn fsck_finds_duplicate_hash_entries_and_refs() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    v.create(root, b"b", 0o644).unwrap();
    clean(&mut v);
    let base = v.into_dev();
    let mut v = Volume::mount(base.clone(), false, (2, 0)).unwrap();
    let hashes: Vec<_> = items(&mut v, FIRST_SUBVOL)
        .into_iter()
        .filter(|(k, _)| k.ty == T_DIR_HASH)
        .collect();
    edit(&mut v, |v| {
        for (k, val) in &hashes {
            let (cont, mut list) = decode_hash(val).unwrap();
            if list[0].name == b"b" {
                v.store.delete(FIRST_SUBVOL, k).unwrap();
            } else {
                list.push(list[0].clone());
                let val = encode_hash(cont, &list);
                v.store.insert(FIRST_SUBVOL, *k, &val).unwrap();
            }
        }
    });
    assert_eq!(v.lookup(root, b"b"), Err(NxfsError::NotFound));
    let r = v.check();
    assert!(
        r.problems
            .iter()
            .any(|p| p.contains("duplicate hash entry")),
        "{:#?}",
        r.problems
    );
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    v.lookup(root, b"b").unwrap();

    // One ref twice in an item, or in the item for the overflow as well.
    for ext in [false, true] {
        let mut v = Volume::mount(base.clone(), false, (2, 0)).unwrap();
        let (k, val) = first_of(&mut v, a.ino, T_INODE_REF);
        let mut list = decode_refs(&val).unwrap();
        let (index, name) = list[0].clone();
        if ext {
            let k = Key::new(
                a.ino,
                T_INODE_EXTREF,
                v.extref_hash(ROOT_INO, &name).unwrap(),
            );
            put(
                &mut v,
                FIRST_SUBVOL,
                k,
                &encode_extrefs(&[(ROOT_INO, index, name)]),
            );
        } else {
            list.push((index, name));
            put(&mut v, FIRST_SUBVOL, k, &encode_refs(&list));
        }
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains("is there twice")),
            "ext {ext}: {:#?}",
            r.problems
        );
        assert!(v.repair(SALVAGE).unwrap().after.ok(), "ext {ext}");
    }
}

/// `last_snapshot` says what a write may change in place. If it is too low,
/// a write into preallocated blocks changed them for the snapshot as well,
/// and nothing had warned.
#[test]
fn fsck_checks_the_last_snapshot_generation() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, 4096).unwrap();
    let snap = v.snapshot(b"snap", false).unwrap();
    v.create(root, b"later", 0o644).unwrap();
    clean(&mut v);
    let newer = v.store.generation() + 100;
    for (id, value) in [
        (FIRST_SUBVOL, 0),
        (FIRST_SUBVOL, newer),
        (snap, 0),
        (snap, newer),
    ] {
        let k = Key::new(id, T_SUBVOL, 0);
        let good = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
        edit(&mut v, |v| {
            v.edit_subvol(id, |sv| sv.last_snapshot = value).unwrap()
        });
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains("last snapshot")),
            "{id} {value}: {:#?}",
            r.problems
        );
        put(&mut v, ROOT_TREE, k, &good);
        clean(&mut v);
    }
    // Without its snapshot any value from the past is right.
    v.delete_subvol(snap).unwrap();
    clean(&mut v);
}

/// Two valid copies of the newest commit slot that differ are damage. One copy
/// that is torn or an older slot is what a power cut leaves.
#[test]
fn fsck_tells_a_damaged_commit_ring_from_a_power_cut() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..2 * RING_SLOTS as u8 {
        v.create(root, &[b'A' + i], 0o644).unwrap();
    }
    let newest = v.store.generation();
    let slot = v.store.committed;
    let dev = v.into_dev();
    let blocks = slot_blocks(dev.total_blocks(), newest % RING_SLOTS);
    let mut other = slot;
    other.flags ^= super::store::SLOT_CLEAN;
    for b in blocks {
        let mut d = dev.clone();
        d.write_block(b, &other.encode(UUID)).unwrap();
        let mut v = Volume::mount(d, false, (3, 0)).unwrap();
        assert!(v.is_read_only());
        let r = v.check();
        assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
        assert!(r.problems[0].contains("copies are valid but differ"));
        assert_eq!(r.count(super::fsck::Severity::Corruption), 1);
        // The slot that was there before, a torn one, and none at all.
        let mut older = slot;
        older.generation -= RING_SLOTS;
        let mut torn = slot.encode(UUID);
        torn[2000..].fill(7);
        for left in [older.encode(UUID), torn, [0; BLOCK]] {
            let mut d = dev.clone();
            d.write_block(b, &left).unwrap();
            let mut v = Volume::mount(d, false, (3, 0)).unwrap();
            assert!(!v.is_read_only());
            assert_eq!(v.store.generation(), newest);
            clean(&mut v);
        }
    }
}

/// After a clean unmount both rings hold the newest commit: one copy alone is damage,
/// and the next mount that may write makes the other again.
#[test]
fn fsck_finds_a_lost_copy_of_the_newest_commit() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..RING_SLOTS as u8 + 3 {
        v.create(root, &[b'A' + i], 0o644).unwrap();
    }
    let good = |d: MemoryDisk| {
        let mut v = Volume::mount(d, true, (3, 0)).unwrap();
        clean(&mut v);
        (v.store.generation(), v.into_dev())
    };
    let (newest, dev) = good(v.unmount().unwrap());
    for b in slot_blocks(dev.total_blocks(), newest % RING_SLOTS) {
        for left in [[0u8; BLOCK], [0x5a; BLOCK]] {
            let mut d = dev.clone();
            d.write_block(b, &left).unwrap();
            let mut v = Volume::mount(d, true, (3, 0)).unwrap();
            assert_eq!(v.store.generation(), newest);
            let r = v.check();
            assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
            assert!(r.problems[0].contains("one of its two copies is lost"));
            let v = Volume::mount(v.into_dev(), false, (4, 0)).unwrap();
            good(v.into_dev());
        }
    }
    // Without the whole first ring no mount writes: that is the one finding.
    let mut d = dev;
    for i in 0..RING_SLOTS {
        d.write_block(RING_A + i, &[0x5a; BLOCK]).unwrap();
    }
    let r = Volume::mount(d, true, (3, 0)).unwrap().check();
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    assert!(!r.problems[0].contains("one of its two copies is lost"));
}

/// A reference count that is higher than the references found stays while an
/// item that may hold the missing one cannot be read.
#[test]
fn repair_does_not_lower_a_count_an_unreadable_item_may_explain() {
    let mut s = sample();
    let root = s.v.root().unwrap();
    let c = s.v.create(root, b"clone", 0o644).unwrap();
    s.v.clone_range(s.f, 0, c, 0, 28_672).unwrap();
    clean(&mut s.v);
    let (k, good) = first_of(&mut s.v, c.ino, T_EXTENT_DATA);
    let start = FileExtent::decode(&good).unwrap().disk_start;
    put(&mut s.v, FIRST_SUBVOL, k, &[1; 5]);
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.refused.iter().any(|r| r.contains("not lowered")),
        "{log:#?}"
    );
    let (ek, ev) = s.v.store.extent_containing(start).unwrap();
    assert_eq!(ExtentItem::decode(&ek, &ev).unwrap().refcount, 2);
    // Deleting the file that can be read frees nothing of the other one.
    s.v.unlink(s.d, b"f").unwrap();
    s.v.unlink(root, b"hard").unwrap();
    put(&mut s.v, FIRST_SUBVOL, k, &good);
    clean(&mut s.v);
    let mut b = vec![0u8; 28_672];
    assert_eq!(s.v.read_at(c, 0, &mut b).unwrap(), 28_672);
    assert!(b.iter().all(|&x| x == 3));
}

/// Take the marks off a sample and compare: `/d` and everything in it is live.
fn assert_unmarked(v: &mut Vol, log: &RepairLog, ctx: &str) {
    assert!(log.after.ok(), "{ctx}: {log:#?}");
    assert!(log.after.pending.is_empty(), "{ctx}: {log:#?}");
    assert!(v.store.marks(FIRST_SUBVOL).is_empty(), "{ctx}");
    assert_sample(v);
    clean(v);
}

/// A mark of pending work on something that is live says nothing about it: the
/// mark goes. Repair trusted it, set the link count of a marked directory to 0
/// and then deleted it with its entries.
#[test]
fn repair_removes_stray_marks_from_live_inodes() {
    for opts in [RepairOptions::default(), SALVAGE] {
        {
            for which in 0..5 {
                for no_links in [false, true] {
                    let mut s = sample();
                    let ino = [ROOT_INO, s.d.ino, s.sub.ino, s.f.ino, s.link.ino][which];
                    let ctx = alloc::format!(
                        "inode {ino}, no links {no_links}, salvage {}",
                        opts.salvage
                    );
                    s.v = remount(s.v);
                    let k = Key::new(ino, T_INODE, 0);
                    let val = s.v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
                    let mut i = InodeItem::decode(&val).unwrap();
                    if no_links {
                        i.nlink = 0;
                    }
                    edit(&mut s.v, |v| {
                        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
                        v.store.mark_set(FIRST_SUBVOL, ino).unwrap();
                    });
                    let log = s.v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                    assert_unmarked(&mut s.v, &log, &ctx);
                    assert!(
                        log.actions.iter().any(|a| a.contains("stray")),
                        "{ctx}: {log:#?}"
                    );
                }
            }
        }
    }
}

/// The name of a marked file is in a directory that cannot be read, or in items
/// that cannot: the file is not deleted.
#[test]
fn repair_keeps_a_marked_file_whose_name_cannot_be_read() {
    for opts in [RepairOptions::default(), SALVAGE] {
        for entry in [false, true] {
            let mut s = sample();
            let ctx = alloc::format!("entry {entry}, salvage {}", opts.salvage);
            let index = first_of(&mut s.v, s.sub.ino, T_DIR_INDEX);
            let hash = first_of(&mut s.v, s.sub.ino, T_DIR_HASH);
            let x = s.v.inode_ref(decode_index(&index.1).unwrap().0).unwrap();
            s.v = remount(s.v);
            let hurt = if entry {
                vec![index, hash]
            } else {
                vec![first_of(&mut s.v, s.sub.ino, T_INODE)]
            };
            let mut i = s.v.getattr(x).unwrap();
            i.nlink = 0;
            edit(&mut s.v, |v| {
                let k = Key::new(x.ino, T_INODE, 0);
                v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
                for (k, _) in &hurt {
                    v.store.insert(FIRST_SUBVOL, *k, &[0xff; 3]).unwrap();
                }
                v.store.mark_set(FIRST_SUBVOL, x.ino).unwrap();
            });
            let log = s.v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            assert!(s.v.getattr(x).is_ok(), "{ctx}: {log:#?}");
            let unsure = log.refused.iter().any(|r| r.contains("may be a mistake"));
            assert_eq!(unsure, entry && !opts.salvage, "{ctx}: {log:#?}");
            if opts.salvage {
                assert!(log.after.ok(), "{ctx}: {log:#?}");
            } else if entry {
                assert_eq!(s.v.store.marks(FIRST_SUBVOL).len(), 1, "{ctx}");
                assert_eq!(s.v.getattr(x).unwrap().nlink, 0, "{ctx}");
            }
            if !opts.salvage {
                edit(&mut s.v, |v| {
                    for (k, good) in &hurt {
                        v.store.insert(FIRST_SUBVOL, *k, good).unwrap();
                    }
                });
            }
            let log = s.v.repair(opts).unwrap();
            if opts.salvage && !entry {
                // Its directory is gone, but it is there.
                let root = s.v.root().unwrap();
                let l = s.v.lookup(root, b"lost+found").unwrap();
                let name = alloc::format!("{}", x.ino);
                assert_eq!(s.v.lookup(l, name.as_bytes()).unwrap(), x, "{ctx}");
                assert_eq!(s.v.getattr(x).unwrap().nlink, 1, "{ctx}");
                clean(&mut s.v);
                continue;
            }
            assert_unmarked(&mut s.v, &log, &ctx);
        }
    }
}

/// A file whose name is lost, with links according to its item, is not a
/// deleted one either, if something says where it was.
#[test]
fn repair_links_a_marked_file_that_has_a_ref() {
    let mut s = sample();
    let (k, idx) = first_of(&mut s.v, s.sub.ino, T_DIR_INDEX);
    let (hk, _) = first_of(&mut s.v, s.sub.ino, T_DIR_HASH);
    let x = s.v.inode_ref(decode_index(&idx).unwrap().0).unwrap();
    s.v = remount(s.v);
    edit(&mut s.v, |v| {
        v.store.delete(FIRST_SUBVOL, &k).unwrap();
        v.store.delete(FIRST_SUBVOL, &hk).unwrap();
        v.store.mark_set(FIRST_SUBVOL, x.ino).unwrap();
    });
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert_eq!(s.v.getattr(x).unwrap().nlink, 1, "{log:#?}");
    let mut b = vec![0u8; 5000];
    assert_eq!(s.v.read_at(x, 0, &mut b).unwrap(), 5000);
    assert!(b.iter().all(|&y| y == 8));
}

/// Also without a repair, reclamation deletes no directory that has entries.
#[test]
fn reclamation_leaves_a_filled_directory() {
    let mut s = sample();
    let mut i = s.v.getattr(s.d).unwrap();
    i.nlink = 0;
    edit(&mut s.v, |v| {
        let k = Key::new(s.d.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
        v.store.mark_set(FIRST_SUBVOL, s.d.ino).unwrap();
    });
    let mut v = Volume::mount(s.v.into_dev(), false, (3, 0)).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert_eq!(v.damaged_pending(), 1);
    assert_sample(&mut v);
    let log = v.repair(RepairOptions::default()).unwrap();
    assert_unmarked(&mut v, &log, "directory");
}

/// A marked directory whose names are left in hash items only: it is not empty.
#[test]
fn salvage_keeps_a_marked_directory_with_only_hash_items() {
    let mut s = sample();
    s.v = remount(s.v);
    take_name(&mut s.v, ROOT_INO, s.d.ino);
    let mut i = s.v.getattr(s.d).unwrap();
    i.nlink = 0;
    let all = items(&mut s.v, FIRST_SUBVOL);
    edit(&mut s.v, |v| {
        for (k, _) in all {
            if k.objectid == s.d.ino && k.ty == T_DIR_INDEX {
                v.store.delete(FIRST_SUBVOL, &k).unwrap();
            }
        }
        let k = Key::new(s.d.ino, T_INODE, 0);
        v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
        v.store.mark_set(FIRST_SUBVOL, s.d.ino).unwrap();
    });
    let log = s.v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_eq!(s.v.lookup(s.d, b"f").unwrap(), s.f, "{log:#?}");
}

/// Which items of a name are lost.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Half {
    Index,
    Hash,
    /// The index item and the back-reference.
    IndexAndRef,
}

/// Take items of the entry `name` in `dir` away.
fn halve(v: &mut Vol, dir: InodeRef, name: &[u8], what: Half) -> u64 {
    let ino = v.lookup(dir, name).unwrap().ino;
    let all = items(v, FIRST_SUBVOL);
    edit(v, |v| {
        for (k, val) in all {
            let hit = match k.ty {
                T_DIR_INDEX if k.objectid == dir.ino && what != Half::Hash => {
                    decode_index(&val).unwrap().2 == name
                }
                T_DIR_HASH if k.objectid == dir.ino && what == Half::Hash => {
                    decode_hash(&val).unwrap().1.iter().any(|e| e.name == name)
                }
                T_INODE_REF if what == Half::IndexAndRef => {
                    (k.objectid, k.offset) == (ino, dir.ino)
                }
                _ => false,
            };
            if hit {
                assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
            }
        }
    });
    ino
}

fn listed(v: &mut Vol, dir: InodeRef) -> Vec<Vec<u8>> {
    let list = v.readdir(dir, 0, 1000).unwrap();
    let mut names: Vec<_> = list.into_iter().map(|e| e.name).collect();
    names.retain(|n| n != b"." && n != b"..");
    names.sort();
    names
}

fn assert_idle(log: &RepairLog, ctx: &str) {
    let idle = |a: &alloc::string::String| a.starts_with("bitmaps and numbers of used blocks");
    assert!(
        log.actions.iter().all(idle) && log.refused.is_empty() && log.after.ok(),
        "{ctx}: {log:#?}"
    );
}

/// Take the item of an inode away, or `all` of its items.
fn remove_inode(v: &mut Vol, ino: u64, all: bool) {
    let of = items(v, FIRST_SUBVOL);
    let of = of.iter().filter(|(k, _)| k.objectid == ino);
    edit(v, |v| {
        for (k, _) in of.filter(|(k, _)| all || k.ty == T_INODE) {
            v.store.delete(FIRST_SUBVOL, k).unwrap();
        }
    });
}

/// A name of which the index or the hash item is lost is put right in place: it
/// is no unreachable file. It got a second name in `/lost+found` and
/// one link, so that removing that name deleted the data.
#[test]
fn repair_restores_the_other_half_of_a_name() {
    for what in [Half::Index, Half::Hash] {
        for (dir, name) in [
            ("d", "f"),
            ("", "hard"),
            ("d", "sub"),
            ("", "d"),
            ("d", "link"),
        ] {
            for opts in [RepairOptions::default(), SALVAGE] {
                let ctx = alloc::format!("{what:?} of {dir}/{name}, salvage {}", opts.salvage);
                let mut s = sample();
                let root = s.v.root().unwrap();
                let parent = if dir.is_empty() { root } else { s.d };
                let before = (listed(&mut s.v, root), listed(&mut s.v, s.d));
                let all = items(&mut s.v, FIRST_SUBVOL);
                let ino = halve(&mut s.v, parent, name.as_bytes(), what);
                let nlink = s.v.getattr_ino(ino).unwrap().nlink;
                let log = s.v.repair(opts).unwrap();
                assert!(log.after.ok(), "{ctx}: {log:#?}");
                assert!(log.lost.is_empty(), "{ctx}: {log:#?}");
                assert_sample(&mut s.v);
                assert_eq!(s.v.getattr_ino(ino).unwrap().nlink, nlink, "{ctx}");
                let after = (listed(&mut s.v, root), listed(&mut s.v, s.d));
                assert_eq!(after, before, "{ctx}: {log:#?}");
                if !opts.salvage {
                    assert_eq!(items(&mut s.v, FIRST_SUBVOL), all, "{ctx}");
                }
                assert_idle(&s.v.repair(opts).unwrap(), &ctx);
            }
        }
    }
}

/// If nothing confirms the hash item, the name stays as it is and counts as a
/// link. Removing the other names keeps the data.
#[test]
fn a_name_in_a_hash_item_only_is_a_link() {
    for other in [false, true] {
        let mut s = sample();
        let root = s.v.root().unwrap();
        if !other {
            s.v.unlink(root, b"hard").unwrap();
        }
        halve(&mut s.v, s.d, b"f", Half::IndexAndRef);
        let links = 1 + u32::from(other);
        for _ in 0..2 {
            let log = s.v.repair(RepairOptions::default()).unwrap();
            assert!(
                log.refused.iter().any(|r| r.contains("no index item")),
                "{log:#?}"
            );
            assert_eq!(s.v.getattr(s.f).unwrap().nlink, links, "{log:#?}");
            assert_eq!(s.v.lookup(root, b"lost+found"), Err(NxfsError::NotFound));
        }
        if other {
            s.v.unlink(root, b"hard").unwrap();
        }
        s.v.sync().unwrap();
        let mut b = vec![0u8; 30_000];
        let f = s.v.lookup(s.d, b"f").unwrap();
        assert_eq!(s.v.read_at(f, 0, &mut b).unwrap(), 30_000);
        assert!(b.iter().all(|&x| x == 3));
        let log = s.v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert_eq!(s.v.lookup(s.d, b"f"), Ok(s.f));
        assert_eq!(s.v.getattr(s.f).unwrap().nlink, 1);
        assert_idle(&s.v.repair(SALVAGE).unwrap(), "second");
    }
}

/// The counter for new inodes is too low: no call writes over an
/// inode, and a repair corrects the counter before it makes `/lost+found`.
#[test]
fn a_low_inode_counter_overwrites_nothing() {
    for (unreachable, opts) in [
        (false, RepairOptions::default()),
        (true, RepairOptions::default()),
        (true, SALVAGE),
    ] {
        let ctx = alloc::format!("unreachable {unreachable}, salvage {}", opts.salvage);
        let mut s = sample();
        let root = s.v.root().unwrap();
        let next = s.v.subvol_item(FIRST_SUBVOL).unwrap().next_ino;
        let low = s.f.ino;
        edit(&mut s.v, |v| {
            v.edit_subvol(FIRST_SUBVOL, |sv| sv.next_ino = low).unwrap()
        });
        for _ in 0..3 {
            let bad = Err(NxfsError::Corrupted);
            assert_eq!(s.v.create(root, b"new", 0o644), bad);
            assert_eq!(s.v.mkdir(root, b"new", 0o755), bad);
            assert_eq!(s.v.symlink(root, b"new", b"x"), bad);
        }
        s.v.sync().unwrap();
        assert_sample(&mut s.v);
        if unreachable {
            let x = first_child(&mut s.v, s.sub);
            take_name(&mut s.v, s.sub.ino, x);
        }
        let log = s.v.repair(opts).unwrap();
        assert!(log.after.ok(), "{ctx}: {log:#?}");
        assert!(
            log.actions
                .iter()
                .any(|a| a.contains("counter for new inodes")),
            "{ctx}"
        );
        let made = u64::from(unreachable);
        let now = s.v.subvol_item(FIRST_SUBVOL).unwrap().next_ino;
        assert_eq!(now, next + made, "{ctx}");
        assert_eq!(
            s.v.lookup(root, b"lost+found").is_ok(),
            unreachable,
            "{ctx}"
        );
        if !unreachable {
            assert_sample(&mut s.v);
        }
        assert_idle(&s.v.repair(opts).unwrap(), &ctx);
        let f = s.v.create(root, b"new", 0o644).unwrap();
        assert_eq!(f.ino, now, "{ctx}");
        clean(&mut s.v);
    }
}

fn first_child(v: &mut Vol, dir: InodeRef) -> u64 {
    let (_, val) = first_of(v, dir.ino, T_DIR_INDEX);
    decode_index(&val).unwrap().0
}

/// A directory whose inode cannot be read is left alone, and a name in it of which
/// only the hash item can be read still counts as a link. A salvage gives it up.
#[test]
fn salvage_counts_a_hash_only_name_in_an_unreadable_directory() {
    for opts in [RepairOptions::default(), SALVAGE] {
        let mut s = sample();
        let (k, _) = items(&mut s.v, FIRST_SUBVOL)
            .into_iter()
            .find(|(k, v)| {
                k.objectid == s.d.ino
                    && k.ty == T_DIR_INDEX
                    && decode_index(v).unwrap().0 == s.f.ino
            })
            .unwrap();
        put(&mut s.v, FIRST_SUBVOL, k, &[0xff; 3]);
        put(
            &mut s.v,
            FIRST_SUBVOL,
            Key::new(s.d.ino, T_INODE, 0),
            &[0xff; 3],
        );
        let log = s.v.repair(opts).unwrap();
        let links = if opts.salvage { 1 } else { 2 };
        assert_eq!(s.v.getattr(s.f).unwrap().nlink, links, "{log:#?}");
    }
}

/// A name of which only the reference back is left, in a folder that cannot be read: it
/// stays, so it counts, and the file gets no second name in `/lost+found`.
#[test]
fn a_reference_to_an_unreadable_directory_stays_and_counts() {
    for (name, links) in [(&b"f"[..], 2), (b"sub", 2), (b"link", 1)] {
        for nlink_0 in [false, true] {
            let mut s = sample();
            let ino = s.v.lookup(s.d, name).unwrap().ino;
            halve(&mut s.v, s.d, name, Half::Index);
            // (Its hash item too: `halve` finds a name only while it has one.)
            let hashes = items(&mut s.v, FIRST_SUBVOL);
            let of_name = |b: &[u8]| decode_hash(b).unwrap().1.iter().any(|e| e.name == name);
            edit(&mut s.v, |v| {
                let of_dir = |k: &Key| k.objectid == s.d.ino && k.ty == T_DIR_HASH;
                for (k, _) in hashes.iter().filter(|(k, b)| of_dir(k) && of_name(b)) {
                    v.store.delete(FIRST_SUBVOL, k).unwrap();
                }
                let k = Key::new(s.d.ino, T_INODE, 0);
                v.store.insert(FIRST_SUBVOL, k, &[0xff; 3]).unwrap();
            });
            let k = Key::new(ino, T_INODE, 0);
            let mut i = s.v.getattr_ino(ino).unwrap();
            assert_eq!(i.nlink, links);
            if nlink_0 {
                i.nlink = 0;
                put(&mut s.v, FIRST_SUBVOL, k, &i.encode());
            }
            let of_child = |v: &mut Vol| {
                let all = items(v, FIRST_SUBVOL).into_iter();
                all.filter(|(k, _)| k.objectid == ino && k.ty == T_INODE_REF)
                    .collect::<Vec<_>>()
            };
            let refs = of_child(&mut s.v);
            let log = s.v.repair(RepairOptions::default()).unwrap();
            let ctx = format!("{:?}, nlink 0: {nlink_0}", String::from_utf8_lossy(name));
            assert_eq!(of_child(&mut s.v), refs, "{ctx}: {log:#?}");
            let root = s.v.root().unwrap();
            assert!(!listed(&mut s.v, root).contains(&b"lost+found".to_vec()));
            let now = s.v.getattr_ino(ino).unwrap().nlink;
            assert_eq!(now, links, "{ctx}: {log:#?}");
            let marks = s.v.store.all_marks(FIRST_SUBVOL).unwrap();
            assert!(!marks.contains(&ino), "{ctx}: {log:#?}");
        }
    }
}

/// A reference back to something that is no folder is nonsense: it goes.
#[test]
fn a_reference_to_a_file_as_a_directory_goes() {
    let mut s = sample();
    let (f, link) = (s.f.ino, s.link.ino);
    edit(&mut s.v, |v| {
        v.store.select_for_read(FIRST_SUBVOL);
        v.add_ref(link, f, 5, b"odd").unwrap();
    });
    assert!(!s.v.check().ok());
    let log = s.v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_sample(&mut s.v);
}

/// An extent item for `ino` that leads to block `b`.
fn mapping(v: &mut Vol, ino: u64, b: u64) -> (Key, Vec<u8>) {
    let e = FileExtent::written(b, 1, v.store.generation());
    (Key::new(ino, T_EXTENT_DATA, 0), e.encode())
}

/// A damaged mapping leads to a node of a snapshot: in an inode that is missing,
/// in a deleted file, and in a deleted subvolume. Nothing frees the node, neither
/// a repair nor the normal reclamation.
#[test]
fn a_mapping_to_a_node_never_frees_it() {
    for case in 0..3 {
        for repair in [true, false] {
            let ctx = alloc::format!("case {case}, repair {repair}");
            let mut v = sample().v;
            let root = v.root().unwrap();
            let victim = v.create(root, b"victim", 0o644).unwrap();
            let snap = v.snapshot(b"snap", true).unwrap();
            // The live tree gets nodes of its own: that of the snapshot stays
            // where it is.
            v.create(root, b"later", 0o644).unwrap();
            v.sync().unwrap();
            let node = v.store.root_of(snap).unwrap().block;
            assert_ne!(node, v.store.root_of(FIRST_SUBVOL).unwrap().block);
            let mut v = remount(v);
            let mut sv = FIRST_SUBVOL;
            if case == 2 {
                sv = v.snapshot(b"other", false).unwrap();
            }
            let ino = if case == 0 { 9000 } else { victim.ino };
            let (k, val) = mapping(&mut v, ino, node);
            put(&mut v, sv, k, &val);
            if case != 0 {
                let k = Key::new(ino, T_INODE, 0);
                let mut i = InodeItem::decode(&v.store.get(sv, &k).unwrap().unwrap()).unwrap();
                i.blocks = 1;
                put(&mut v, sv, k, &i.encode());
            }
            match case {
                1 => v.unlink(root, b"victim").unwrap(),
                2 => v.delete_subvol(sv).unwrap(),
                _ => {}
            }
            for _ in 0..2 {
                if repair {
                    v.repair(RepairOptions::default()).unwrap();
                } else {
                    let _ = v.reclaim(u64::MAX);
                }
                let lost = v.in_use_but_free().unwrap();
                assert!(lost.is_empty(), "{ctx}: {lost:?}");
            }
            // New data does not land there.
            let f = v.create(root, b"new", 0o644).unwrap();
            v.write_at(f, 0, &vec![1; 9_000_000]).unwrap();
            v.sync().unwrap();
            let there = v.lookup_in(snap, root, b"victim");
            assert_eq!(there.unwrap().ino, victim.ino, "{ctx}");
        }
    }
}

/// Set the counter for new entries of `dir`.
fn set_next_index(v: &mut Vol, dir: InodeRef, n: u64) {
    let k = Key::new(dir.ino, T_INODE, 0);
    let val = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let mut i = InodeItem::decode(&val).unwrap();
    i.next_index = n;
    put(v, FIRST_SUBVOL, k, &i.encode());
}

/// The counter for new entries of a directory is too low, and repair has to make
/// one there (`/lost+found` in the root, a file in `/lost+found`): no other entry
/// is overwritten.
#[test]
fn a_low_directory_counter_overwrites_nothing() {
    for in_root in [true, false] {
        for opts in [RepairOptions::default(), SALVAGE] {
            let ctx = alloc::format!("root {in_root}, {opts:?}");
            let mut s = sample();
            let root = s.v.root().unwrap();
            let mut dir = root;
            if !in_root {
                dir = s.v.mkdir(root, b"lost+found", 0o700).unwrap();
            }
            let keep = s.v.create(dir, b"keep", 0o644).unwrap();
            s.v.write_at(keep, 0, b"kept").unwrap();
            let lonely = s.v.create(root, b"lonely", 0o644).unwrap();
            take_name(&mut s.v, ROOT_INO, lonely.ino);
            let k = first_of(&mut s.v, keep.ino, T_INODE_REF);
            let index = decode_refs(&k.1).unwrap()[0].0;
            set_next_index(&mut s.v, dir, index);
            let before = listed(&mut s.v, dir);
            let mut v = remount(s.v);
            let said = v.check().problems;
            let counter = "the counter for new entries is";
            assert!(said.iter().any(|p| p.contains(counter)), "{ctx}: {said:?}");
            let log = v.repair(opts).unwrap();
            assert_eq!(v.getattr(keep).unwrap().nlink, 1, "{ctx}: {log:#?}");
            assert_eq!(v.lookup(dir, b"keep").unwrap().ino, keep.ino, "{ctx}");
            let after = listed(&mut v, dir);
            assert!(before.iter().all(|n| after.contains(n)), "{ctx}: {log:#?}");
            assert_eq!(v.getattr(lonely).unwrap().nlink, 1, "{ctx}");
            clean(&mut v);
            assert_idle(&v.repair(opts).unwrap(), &ctx);
        }
    }
}

/// The same without a repair: the new entry is refused, and nothing changes.
#[test]
fn a_new_entry_never_overwrites_an_old_one() {
    let mut s = sample();
    let (k, val) = first_of(&mut s.v, s.d.ino, T_DIR_INDEX);
    set_next_index(&mut s.v, s.d, k.offset);
    let mut v = Volume::mount(s.v.into_dev(), false, (5, 0)).unwrap();
    let e = NxfsError::Corrupted;
    assert_eq!(v.create(s.d, b"new", 0o644).err(), Some(e));
    assert_eq!(v.mkdir(s.d, b"new", 0o755).err(), Some(e));
    assert_eq!(v.link(s.link, s.d, b"new").err(), Some(e));
    let root = v.root().unwrap();
    assert_eq!(v.rename(root, b"hard", s.d, b"new", 0).err(), Some(e));
    // A new name in the same directory keeps the index: that is no new entry.
    v.rename(s.d, b"link", s.d, b"link2", 0).unwrap();
    v.rename(s.d, b"link2", s.d, b"link", 0).unwrap();
    v.sync().unwrap();
    assert_eq!(first_of(&mut v, s.d.ino, T_DIR_INDEX), (k, val));
    // A check says what is wrong, once for the directory.
    let said = v.check().problems;
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("the counter for new entries is"),
        "{said:?}"
    );
    assert_eq!(v.lookup(s.d, b"new").err(), Some(NxfsError::NotFound));
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_sample(&mut v);
    v.create(s.d, b"new", 0o644).unwrap();
}

/// The key of an extent item is damaged: it starts inside a block. The block is
/// not a hole, and nothing frees the data while the item stays. A check finds
/// it, repair leaves it alone, and the file can be deleted.
#[test]
fn an_extent_item_inside_a_block_is_refused() {
    let kinds = [EXT_REGULAR, EXT_PREALLOC];
    for (n, shift) in [1u64, 512, 4095, BLOCK as u64 + 1].iter().enumerate() {
        let kind = kinds[n % 2];
        let ctx = alloc::format!("shift {shift}, kind {kind}");
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let bs = BLOCK as u64;
        if kind == EXT_REGULAR {
            v.write_at(f, 0, &[5; BLOCK]).unwrap();
        } else {
            v.fallocate(f, 0, 0, bs).unwrap();
        }
        let (k, val) = first_of(&mut v, f.ino, T_EXTENT_DATA);
        let ik = Key::new(f.ino, T_INODE, 0);
        let mut i = v.getattr(f).unwrap();
        i.size = 3 * bs;
        edit(&mut v, |v| {
            v.store.delete(FIRST_SUBVOL, &k).unwrap();
            let k = Key::new(f.ino, T_EXTENT_DATA, *shift);
            v.store.insert(FIRST_SUBVOL, k, &val).unwrap();
            v.store.insert(FIRST_SUBVOL, ik, &i.encode()).unwrap();
        });
        // The leaf is shared: freeing the data would take it from the snapshot.
        let snap = v.snapshot(b"snap", true).unwrap();
        let mut v = remount(v);
        let start = FileExtent::decode(&val).unwrap().disk_start;
        let e = Some(NxfsError::Corrupted);
        let at = shift / bs * bs;
        let mut buf = [0; 100];
        assert_eq!(v.read_at(f, at, &mut buf).err(), e, "{ctx}: read");
        let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
        assert_eq!(v.fallocate(f, punch, 0, 3 * bs).err(), e, "{ctx}: punch");
        let zero = v.fallocate(f, FALLOC_ZERO_RANGE, 0, 3 * bs);
        assert_eq!(zero.err(), e, "{ctx}: zero");
        assert_eq!(v.write_at(f, at, &[6; BLOCK]).err(), e, "{ctx}: write");
        assert_eq!(v.truncate(f, 0).err(), e, "{ctx}: truncate");
        let said = |v: &mut Vol| {
            let r = v.check();
            r.problems.iter().any(|p| p.contains("not in whole blocks"))
        };
        assert!(said(&mut v), "{ctx}");
        for opts in [RepairOptions::default(), SALVAGE, SALVAGE] {
            let log = v.repair(opts).unwrap();
            assert!(v.in_use_but_free().unwrap().is_empty(), "{ctx}");
            if opts.salvage {
                // The first one leaves the item out, in both of them.
                assert_only_lost(&log.after, &ctx);
                continue;
            }
            assert!(
                !log.after.ok() && !log.refused.is_empty(),
                "{ctx}: {log:#?}"
            );
            let (at, val) = v
                .store
                .seek_le(EXTENT_TREE, &Key::new(start, T_EXTENT, u64::MAX))
                .unwrap()
                .unwrap();
            assert_eq!((at.objectid, at.ty), (start, T_EXTENT), "{ctx}: {log:#?}");
            assert!(ExtentItem::decode(&at, &val).is_ok());
        }
        v.unlink(root, b"f").unwrap();
        v.reclaim(u64::MAX).unwrap();
        v.delete_subvol(snap).unwrap();
        v.reclaim(u64::MAX).unwrap();
        clean(&mut v);
    }
}

/// The counters of used blocks are wrong, in the block groups or in the commit
/// slot, far too low or too high: repair corrects them, also when a damaged tree
/// has to be salvaged first.
#[test]
fn wrong_space_counters_do_not_stop_the_repair() {
    for damaged in [false, true] {
        for low in [true, false] {
            for (groups, slot) in [(true, false), (false, true), (true, true)] {
                let ctx =
                    alloc::format!("damaged {damaged}, low {low}, groups {groups}, slot {slot}");
                let mut s = sample();
                // Free runs in plenty: the rebuild deletes and makes many items.
                let root = s.v.root().unwrap();
                for i in 0..400u32 {
                    let name = alloc::format!("small{i}");
                    let f = s.v.create(root, name.as_bytes(), 0o644).unwrap();
                    s.v.write_at(f, 0, &[1; BLOCK]).unwrap();
                }
                for i in (0..400u32).step_by(2) {
                    let name = alloc::format!("small{i}");
                    s.v.unlink(root, name.as_bytes()).unwrap();
                }
                clean(&mut s.v);
                let mut v = s.v;
                if groups {
                    let all = v.store.block_groups().unwrap();
                    let used = |len| if low { 30 } else { len - 30 };
                    let all: Vec<_> = all.iter().map(|&(s, l)| (s, used(l))).collect();
                    v.store.test_count(&all).unwrap();
                }
                let leaf = {
                    let mut last = 0;
                    let _ = v.store.walk(FIRST_SUBVOL, &mut |b, n| {
                        if n.level == 0 {
                            last = b;
                        }
                        Ok(())
                    });
                    last
                };
                if slot {
                    // (Fewer than the nodes of a tree would make it a bad slot.)
                    let nodes = v.store.committed.counts.nodes.into_iter().max().unwrap();
                    let used = if low { nodes } else { v.store.capacity() };
                    let set = |s: &mut CommitSlot, _: &mut _| {
                        s.total_used_blocks = used;
                        Ok(())
                    };
                    v.store.commit_records((5, 0), set).unwrap();
                }
                let mut dev = v.into_dev();
                if damaged {
                    dev.write_block(leaf, &[0; BLOCK]).unwrap();
                }
                let mut v = Volume::mount(dev, false, (5, 0)).unwrap();
                assert!(!v.check().ok(), "{ctx}");
                let opts = if damaged {
                    SALVAGE
                } else {
                    RepairOptions::default()
                };
                if damaged && groups {
                    // A wrong count can come from a block that lost its bit and its
                    // extent item, and the lost node may have named it: every group
                    // stays closed (REPAIR 3, step 2).
                    assert_eq!(v.repair(opts).unwrap_err(), NxfsError::NoSpace, "{ctx}");
                    continue;
                }
                let log = v.repair(opts).unwrap();
                assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
                for p in &log.after.problems {
                    assert!(
                        damaged && p.contains(": lost data, bytes "),
                        "{ctx}: {log:#?}"
                    );
                }
                let mut v = Volume::mount(v.into_dev(), false, (5, 0)).unwrap();
                let root = v.root().unwrap();
                let f = v.create(root, b"after", 0o644).unwrap();
                v.write_at(f, 0, &[1; 50_000]).unwrap();
                v.sync().unwrap();
            }
        }
    }
}

/// Give the entry for `child` in `dir` another index, in all three items.
fn move_index(v: &mut Vol, dir: u64, child: u64, to: u64) {
    let all = items(v, FIRST_SUBVOL);
    edit(v, |v| {
        for (k, val) in &all {
            match k.ty {
                T_DIR_INDEX if k.objectid == dir && decode_index(val).unwrap().0 == child => {
                    v.store.delete(FIRST_SUBVOL, k).unwrap();
                    let k = Key::new(dir, T_DIR_INDEX, to);
                    v.store.insert(FIRST_SUBVOL, k, val).unwrap();
                }
                T_DIR_HASH if k.objectid == dir => {
                    let (cont, mut list) = decode_hash(val).unwrap();
                    for e in list.iter_mut().filter(|e| e.ino == child) {
                        e.index = to;
                    }
                    let val = encode_hash(cont, &list);
                    v.store.insert(FIRST_SUBVOL, *k, &val).unwrap();
                }
                T_INODE_REF if (k.objectid, k.offset) == (child, dir) => {
                    let mut list = decode_refs(val).unwrap();
                    list[0].0 = to;
                    v.store
                        .insert(FIRST_SUBVOL, *k, &encode_refs(&list))
                        .unwrap();
                }
                _ => {}
            }
        }
    });
}

/// The highest indexes there are. After the last but one there is no room for a
/// new entry, and repair does not fail on it. No counter can be above the last
/// one: a check says that only `--salvage` helps, and that does.
#[test]
fn entries_at_the_end_of_the_index_numbers() {
    for index in [u64::MAX - 1, u64::MAX] {
        let mut s = sample();
        let root = s.v.root().unwrap();
        let high = s.v.create(root, b"high", 0o644).unwrap();
        s.v.write_at(high, 0, b"data").unwrap();
        let lonely = s.v.create(root, b"lonely", 0o644).unwrap();
        take_name(&mut s.v, ROOT_INO, lonely.ino);
        move_index(&mut s.v, ROOT_INO, high.ino, index);
        let mut v = remount(s.v);
        let said = |v: &mut Vol, what: &str| {
            let r = v.check();
            r.problems.iter().any(|p| p.contains(what))
        };
        let last = index == u64::MAX;
        assert_eq!(said(&mut v, "folder: index"), last);
        assert_eq!(said(&mut v, "until a repair raises it"), !last);
        for _ in 0..2 {
            let log = v.repair(RepairOptions::default()).unwrap();
            assert!(!said(&mut v, "until a repair raises it"), "{log:#?}");
            assert_eq!(v.lookup(root, b"high").unwrap().ino, high.ino);
            assert_eq!(v.getattr(high).unwrap().nlink, 1, "{log:#?}");
            assert_eq!(v.getattr(lonely).unwrap().nlink, 1, "{log:#?}");
            assert!(!log.after.ok(), "{log:#?}");
        }
        if last {
            let log = v.repair(SALVAGE).unwrap();
            assert!(log.after.ok(), "{log:#?}");
        } else {
            // The way out: the entry goes, and a new directory takes its place.
            v.mkdir(root, b"x", 0o755).unwrap_err();
        }
        let mut buf = [0; 4];
        v.read_at(high, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"data");
    }
}

std::thread_local! {
    static TOLD: core::cell::RefCell<Vec<String>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// What the repair of names, links and counts gives up is told before the commit after
/// which nothing would tell of it: this repair or the next one says it, wherever the
/// power goes.
#[test]
fn a_cut_loses_no_line_on_files_that_are_gone() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let mut inos = Vec::new();
    // 0: without its inode, 1: without its names as well, 2: a link without its target,
    // 3: with too high a count. (Those of the last kind fill more than one commit.)
    let kind_of = |i: usize| (i % 10).min(3);
    for i in 0..500 {
        let name = format!("n{i}");
        let f = match kind_of(i) {
            2 => v.symlink(root, name.as_bytes(), b"target").unwrap(),
            _ => v.create(root, name.as_bytes(), 0o644).unwrap(),
        };
        if kind_of(i) != 2 {
            // (Each has a leaf of its own.)
            for name in [b"trusted.a", b"trusted.b", b"trusted.c"] {
                v.set_xattr(f, name, &[7; 1000], 0).unwrap();
            }
        }
        if i % 20 < 2 {
            v.write_at(f, 0, &[1; BLOCK]).unwrap();
        }
        inos.push(f.ino);
    }
    v.sync().unwrap();
    let kind = |ino: u64| inos.iter().position(|&i| i == ino).map(kind_of);
    let all = items(&mut v, FIRST_SUBVOL);
    edit(&mut v, |v| {
        for (k, val) in &all {
            let gone = match (kind(k.objectid), k.ty) {
                (Some(0 | 1), T_INODE) | (Some(1), T_INODE_REF) | (Some(2), T_EXTENT_DATA) => true,
                (Some(3), T_INODE) => {
                    let mut i = InodeItem::decode(val).unwrap();
                    i.blocks += 1;
                    v.store.insert(FIRST_SUBVOL, *k, &i.encode()).unwrap();
                    false
                }
                (_, T_DIR_INDEX) => kind(decode_index(val).unwrap().0) == Some(1),
                (_, T_DIR_HASH) => {
                    let list = decode_hash(val).unwrap().1;
                    list.iter().any(|e| kind(e.ino) == Some(1))
                }
                _ => false,
            };
            if gone {
                assert!(v.store.delete(FIRST_SUBVOL, k).unwrap());
            }
        }
    });
    let disk = v.into_dev();
    let run = |left: u64| {
        TOLD.with(core::cell::RefCell::take);
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.set_tell_lost(Some(|l| TOLD.with(|t| t.borrow_mut().push(l.into()))));
        v.store.dev.left = left;
        let log = v.repair(SALVAGE);
        let used = left - v.store.dev.left;
        let told = TOLD.with(core::cell::RefCell::take);
        (v.into_dev().inner, told, used, log)
    };
    // How many lines there are on each inode that lost something.
    let count = |lines: &[String]| {
        let mut n = vec![0; inos.len()];
        for l in lines {
            for word in l.split("inode ").skip(1) {
                let ino = word.split(|c: char| !c.is_ascii_digit()).next().unwrap();
                if let Some(i) = inos.iter().position(|i| i.to_string() == ino) {
                    n[i] += 1;
                }
            }
        }
        n
    };
    let (_, told, writes, log) = run(1 << 40);
    let log = log.unwrap();
    assert_eq!(told[..], log.lost[..log.lost_told]);
    assert!(log.after.ok(), "{:#?}", log.after);
    let once = count(&log.lost);
    assert!(once.iter().all(|&n| n == 1), "{once:?}");
    let mut partly = 0;
    for n in (0..writes).step_by((writes / 40).max(1) as usize) {
        let (d, told, ..) = run(n);
        let mut v = Volume::mount(d, false, (7, 0)).unwrap();
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{n}: {:#?}", log.after);
        let (first, then) = (count(&told), count(&log.lost));
        let untold: Vec<_> = (0..inos.len())
            .filter(|&i| first[i] + then[i] == 0)
            .map(|i| (kind_of(i), inos[i]))
            .collect();
        assert!(untold.is_empty(), "{n} of {writes}: {untold:?}");
        let left = then.iter().filter(|&&n| n > 0).count();
        partly += u64::from(left > 0 && left < inos.len());
    }
    assert!(partly > 0, "one commit did it all");
}

/// What a repair that was cut off left behind is told, whatever else is said about
/// the subvolume.
#[test]
fn data_that_nothing_refers_to_is_told_with_every_mark_of_a_subvolume() {
    for flags in [0, SUBVOL_READ_ONLY, SUBVOL_BASIC] {
        let mut v = vol(4096, 1024);
        let id = v.snapshot(b"sub", false).unwrap();
        edit(&mut v, |v| {
            let backref = BackRef::Data {
                subvol: id,
                ino: 9999,
                offset: 0,
            };
            v.store.alloc_data(1, None, backref).unwrap();
            let key = Key::new(id, T_SUBVOL, 0);
            let mut item = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
            let old = SubvolRef::parse(&item).unwrap().flags();
            SubvolMut::over(&mut item).unwrap().set_flags(old | flags);
            v.store.insert(ROOT_TREE, key, &item).unwrap();
        });
        let log = v.repair(RepairOptions::default()).unwrap();
        let told = |l: &String| l.contains("inode 9999 of subvolume");
        assert!(log.lost.iter().any(told), "{flags:#x}: {log:#?}");
    }
}

/// Files of which all items are gone but the names: `names` for each. The names lie in
/// two folders.
fn only_names(names: &[&[&str]]) -> (MemoryDisk, Vec<u64>) {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let dirs = [root, v.mkdir(root, b"sub", 0o755).unwrap()];
    let mut inos = Vec::new();
    for of in names {
        let f = v.create(root, of[0].as_bytes(), 0o644).unwrap();
        for (i, name) in of.iter().enumerate().skip(1) {
            v.link(f, dirs[i % 2], name.as_bytes()).unwrap();
        }
        inos.push(f.ino);
    }
    for &ino in &inos {
        remove_inode(&mut v, ino, true);
    }
    v.sync().unwrap();
    (v.into_dev(), inos)
}

/// Every name of a file that is gone is told, once, also if commits fall between them.
#[test]
fn each_name_of_a_file_that_is_gone_is_told_once() {
    let names = ["one", "two", "three", "four"];
    let (disk, _) = only_names(&[&names]);
    for each in [false, true] {
        let mut v = Volume::mount(disk.clone(), false, (6, 0)).unwrap();
        Volume::<MemoryDisk>::test_commit_each_step(each);
        let log = v.repair(SALVAGE).unwrap();
        Volume::<MemoryDisk>::test_commit_each_step(false);
        assert!(log.after.ok(), "{log:#?}");
        for name in names {
            let line = format!("{name:?} in directory");
            let n = log.lost.iter().filter(|l| l.starts_with(&line)).count();
            assert_eq!(n, 1, "{name}, {each}: {:#?}", log.lost);
        }
        assert_eq!(log.lost.len(), names.len(), "{each}: {:#?}", log.lost);
    }
}

/// Some reads of nodes fail after so many writes.
struct Fades {
    inner: MemoryDisk,
    left: u64,
    bad_reads: core::cell::Cell<u32>,
}

impl BlockDevice for Fades {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)?;
        if self.left == 0 && self.bad_reads.get() > 0 && buf[..4] == NODE_MAGIC {
            self.bad_reads.update(|n| n - 1);
            return Err(5);
        }
        Ok(())
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        self.left = self.left.saturating_sub(1);
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

/// A repair that stops in the middle reports what it has given up until then, and
/// nothing that is still there.
#[test]
fn a_repair_that_stops_reports_what_is_gone_by_then() {
    let of: Vec<[String; 2]> = (0..30)
        .map(|i| [format!("a{i}"), format!("b{i}")])
        .collect();
    let of: Vec<[&str; 2]> = of.iter().map(|[a, b]| [a.as_str(), b.as_str()]).collect();
    let of: Vec<&[&str]> = of.iter().map(|n| &n[..]).collect();
    let (disk, _) = only_names(&of);
    let mut partly = 0;
    for left in (1..400).step_by(3) {
        let dev = Fades {
            inner: disk.clone(),
            left: u64::MAX,
            // (More would stop what follows as well.)
            bad_reads: (4 + left as u32 % 7).into(),
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.set_cache_limit(1);
        v.store.dev.left = left;
        Volume::<MemoryDisk>::test_commit_each_step(true);
        let log = v.repair(SALVAGE);
        Volume::<MemoryDisk>::test_commit_each_step(false);
        let done = v.store.dev.left > 0;
        let Ok(log) = log else { continue };
        let mut v = Volume::mount(v.into_dev().inner, false, (7, 0)).unwrap();
        let root = v.root().unwrap();
        let sub = v.lookup(root, b"sub").unwrap();
        let mut here = listed(&mut v, root);
        here.extend(listed(&mut v, sub));
        let mut gone = 0;
        for name in of.iter().copied().flatten() {
            let line = format!("{name:?} in directory");
            let n = log.lost.iter().filter(|l| l.starts_with(&line)).count();
            let there = here.contains(&name.as_bytes().to_vec());
            assert_eq!(n, usize::from(!there), "{left}: {name}: {:#?}", log.lost);
            gone += n;
        }
        partly += u64::from(gone > 0 && gone < 60);
        if done {
            break;
        }
    }
    assert!(partly > 0, "it never stopped in the middle");
}

/// One wrong bit in the generation of a mapping, with the rest of it right: the data can
/// be read before and after it, with `--salvage` as well.
#[test]
fn a_mapping_with_an_impossible_generation_is_corrected() {
    for opts in [RepairOptions::default(), SALVAGE] {
        let mut s = sample();
        let sv = s.v.store.selected();
        let all = items(&mut s.v, sv);
        let maps: Vec<_> = all.iter().filter(|(k, _)| k.ty == T_EXTENT_DATA).collect();
        assert!(!maps.is_empty());
        for (k, val) in &maps {
            let mut val = val.clone();
            val[46] ^= 4;
            put(&mut s.v, sv, *k, &val);
        }
        assert_sample(&mut s.v);
        assert!(!s.v.check().ok());
        let log = s.v.repair(opts).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert!(log.lost.is_empty() && log.refused.is_empty(), "{log:#?}");
        let n = log
            .actions
            .iter()
            .filter(|a| a.contains("the generation of its data"));
        assert_eq!(n.count(), maps.len());
        assert_sample(&mut s.v);
        // (The bitmaps are always worked out again.)
        let log = s.v.repair(RepairOptions::default()).unwrap();
        assert_eq!(log.actions.len(), 1, "{log:#?}");
    }
}

/// `--trust-data` says which files it was that nobody can answer for.
#[test]
fn trusted_data_is_named_with_its_file() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for name in ["good", "unsure"] {
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[7; 3 * BLOCK]).unwrap();
    }
    let f = v.lookup(root, b"unsure").unwrap();
    let maps = v.extent_maps();
    let mine = |br: &BackRef| matches!(br, BackRef::Data { ino, .. } if *ino == f.ino);
    let mine = maps.data_extents.iter().find(|(_, (_, br))| mine(br));
    let b = *mine.unwrap().0;
    edit(&mut v, |v| v.store.csum_clear(b, 1).unwrap());
    let opts = RepairOptions {
        trust_data: true,
        ..RepairOptions::default()
    };
    let log = v.repair(opts).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert!(
        log.actions.iter().any(|a| a.starts_with("/unsure (")),
        "{log:#?}"
    );
    assert!(!log.actions.iter().any(|a| a.contains("good")), "{log:#?}");
}

/// A repair that finds something it does not change leaves a snapshot what it was.
#[test]
fn a_snapshot_that_repair_does_not_change_keeps_its_identity() {
    let mut s = sample();
    let root = s.v.root().unwrap();
    let mut names = Vec::new();
    for i in 0..6 {
        let name = format!("again{i}");
        s.v.create(root, name.as_bytes(), 0o600).unwrap();
        names.push(name);
    }
    let snap = s.v.snapshot(b"frozen", true).unwrap();
    let uuid = |v: &mut Vol| v.subvol_item(snap).unwrap().uuid;
    let before = uuid(&mut s.v);
    let tree = items(&mut s.v, snap);
    // Every item in turn cannot be read; what repair may do then differs.
    let mut kept = 0;
    for (k, val) in &tree {
        let mut bad = val.clone();
        bad.pop();
        put(&mut s.v, snap, *k, &bad);
        s.v.repair(RepairOptions::default()).unwrap();
        let now = items(&mut s.v, snap);
        let mut with = tree.clone();
        with.iter_mut().find(|i| i.0 == *k).unwrap().1 = bad;
        if now == with {
            assert_eq!(uuid(&mut s.v), before, "{k:?}");
            kept += 1;
        }
        // (As it was before.)
        for (k, _) in now {
            edit(&mut s.v, |v| v.store.delete(snap, &k).unwrap());
        }
        for (k, val) in &tree {
            put(&mut s.v, snap, *k, val);
        }
        edit(&mut s.v, |v| {
            v.edit_subvol(snap, |sv| sv.uuid = before).unwrap()
        });
    }
    assert!(kept > 10, "{kept}");
}

/// The item of an extent says too few blocks (at the end or at the beginning), with or
/// without the numbers of free space that go with it. The file maps all of them: they are
/// in use, and all of them come back when it is deleted.
#[test]
fn a_short_extent_item_gets_its_length_back() {
    for (cut_front, free_too, opts) in [
        (false, false, RepairOptions::default()),
        (false, true, RepairOptions::default()),
        (true, false, RepairOptions::default()),
        (true, true, SALVAGE),
    ] {
        let ctx = alloc::format!("front {cut_front}, free {free_too}");
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let before = v.statfs();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[7; 20 * BLOCK]).unwrap();
        v.sync().unwrap();
        // (Another file has the last blocks too, and of the first file a piece is gone.)
        let g = v.create(root, b"g", 0o644).unwrap();
        let len = 3 * BLOCK as u64;
        v.clone_range(f, 17 * BLOCK as u64, g, 0, len).unwrap();
        v.write_at(f, 9 * BLOCK as u64, &[7; 2 * BLOCK]).unwrap();
        v.sync().unwrap();
        let (_, e) = v.extent_at(f.ino, 0).unwrap().unwrap();
        let k = Key::new(e.disk_start, T_EXTENT, 20);
        edit(&mut v, |v| {
            let item = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
            v.store.delete(EXTENT_TREE, &k).unwrap();
            let at = k.objectid + if cut_front { 12 } else { 0 };
            let short = Key::new(at, T_EXTENT, 8);
            v.store.insert(EXTENT_TREE, short, &item).unwrap();
        });
        if free_too {
            let rest = k.objectid + if cut_front { 0 } else { 8 };
            v.store.test_mark(&[(rest, 12)], false).unwrap();
        }
        let log = v.repair(opts).unwrap();
        assert!(log.after.ok(), "{ctx}: {log:#?}");
        let mut b = [0; 20 * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()), "{ctx}: {log:#?}");
        assert!(b.iter().all(|&x| x == 7), "{ctx}");
        v.unlink(root, b"f").unwrap();
        clean(&mut v);
        v.unlink(root, b"g").unwrap();
        clean(&mut v);
        assert_eq!(v.statfs().1, before.1, "{ctx}");
    }
}

/// A file maps more blocks than the extent has that it shares. The item of the extent
/// says just what its own file maps, so it stays as it is, and the rest is only kept.
#[test]
fn a_mapping_that_is_too_long_does_not_change_the_extent_item() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 8 * BLOCK]).unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    v.clone_range(f, 0, g, 0, 8 * BLOCK as u64).unwrap();
    v.sync().unwrap();
    let (k, val) = first_of(&mut v, g.ino, T_EXTENT_DATA);
    let mut e = FileExtent::decode(&val).unwrap();
    let start = e.disk_start;
    e.disk_len += 4;
    e.num_bytes += 4 * BLOCK as u64;
    let item = |v: &mut Vol| {
        let k = Key::new(start, T_EXTENT, 8);
        v.store.get(EXTENT_TREE, &k).unwrap()
    };
    let was = item(&mut v);
    assert!(was.is_some());
    edit(&mut v, |v| {
        v.store.insert(FIRST_SUBVOL, k, &e.encode()).unwrap();
    });
    let log = v.repair(RepairOptions::default()).unwrap();
    assert_eq!(item(&mut v), was, "{log:#?}");
    let kept = |r: &String| r.contains("kept allocated");
    assert!(log.refused.iter().any(kept), "{log:#?}");
    let mut b = [0; 8 * BLOCK];
    assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
    assert!(b.iter().all(|&x| x == 7));
}

/// An image that names a file where the root belongs, or has names that no
/// program could have made, says that it is damaged. Nothing of it is listed.
#[test]
fn damaged_names_and_roots_are_not_given_to_programs() {
    let names: [&[u8]; 5] = [b".", b"..", b"a/b", b"a\0b", b"/"];
    for (ino, name) in names
        .iter()
        .map(|&n| (300, n))
        .chain([(0, &b"n"[..]), (ROOT_INO - 1, b"n")])
    {
        let mut s = sample();
        let index = s.v.getattr(s.d).unwrap().next_index;
        let at = Key::new(s.d.ino, T_DIR_INDEX, index);
        s.v.readdir(s.d, 0, 100).unwrap();
        put(&mut s.v, FIRST_SUBVOL, at, &encode_index(ino, 8, name));
        assert_eq!(
            s.v.readdir(s.d, 0, 100),
            Err(NxfsError::Corrupted),
            "{ino} {name:?}"
        );
    }

    let mut s = sample();
    let k = Key::new(ROOT_INO, T_INODE, 0);
    let val = s.v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let mut i = InodeItem::decode(&val).unwrap();
    i.mode = 0o100_644;
    put(&mut s.v, FIRST_SUBVOL, k, &i.encode());
    assert_eq!(s.v.root(), Err(NxfsError::Corrupted));

    // A link whose target would be longer than one can be.
    let mut s = sample();
    let l = s.v.symlink(s.d, b"long", b"target").unwrap();
    let k = Key::new(l.ino, T_INODE, 0);
    let val = s.v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let mut i = InodeItem::decode(&val).unwrap();
    i.size = 5000;
    put(&mut s.v, FIRST_SUBVOL, k, &i.encode());
    let mut buf = [0; 4096];
    assert_eq!(s.v.readlink_into(l, &mut buf), Err(NxfsError::Corrupted));
}
