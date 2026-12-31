// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair: what is in use, and what a folder, an extent item or a subvolume of which one
//! field is wrong still says.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_repair_tests::fixture;
use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::repair_lost_tests::{leaves, scattered};
use super::send::{ReceiveOptions, SendOptions};
use super::send_tests::{receive_from_slice, send_to_vec};
use super::store::{BackRef, EXT_DATA, ExtentItem, TEST_DATA_PIECES};
use crate::error::NxfsError;
use crate::format::items::inode::InodeRef as InodeBytes;
use crate::format::items::subvol::{Cursor, SubvolMut, SubvolRef};
use crate::format::ptr::Ptr40;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// Mounted so that nothing but `repair` reclaims.
fn remount(v: Vol) -> Vol {
    without(v, &[])
}

/// The same, and these blocks are damaged.
fn without(v: Vol, blocks: &[u64]) -> Vol {
    let mut dev = v.into_dev();
    for &b in blocks {
        dev.write_block(b, &[0; BLOCK]).unwrap();
    }
    Volume::mount_with(dev, false, (5, 0), &late()).unwrap()
}

fn late() -> MountOptions {
    MountOptions {
        defer_reclaim: true,
        reclaim_on_request: true,
        ..MountOptions::default()
    }
}

/// Change one inode item of the first subvolume.
fn edit_inode(v: &mut Vol, ino: u64, f: impl FnOnce(&mut InodeItem)) {
    let mut i = v.inode(ino).unwrap();
    f(&mut i);
    let k = Key::new(ino, T_INODE, 0);
    v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
}

/// A folder with so many entries that they fill several leaves.
fn big_folder(n: usize) -> (Vol, InodeRef, Vec<InodeRef>) {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"folder", 0o755).unwrap();
    let files: Vec<InodeRef> = (0..n)
        .map(|i| {
            let f = v.create(d, format!("{i:0>120}").as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[i as u8 + 1; BLOCK]).unwrap();
            f
        })
        .collect();
    clean(&mut v);
    let of_folder = leaves(&mut v, FIRST_SUBVOL);
    let of_folder = of_folder
        .iter()
        .filter(|l| l.1.objectid <= d.ino && l.2.objectid >= d.ino);
    assert!(of_folder.count() > 3);
    (v, d, files)
}

/// One wrong bit makes a socket out of a file. Its names say what it was, wherever the
/// folder has them, and also if that has a wrong type itself.
#[test]
fn a_large_folder_says_what_its_files_are() {
    for folder_too in [false, true] {
        for opts in [RepairOptions::default(), SALVAGE] {
            let ctx = format!("folder too: {folder_too}, salvage: {}", opts.salvage);
            let (mut v, d, files) = big_folder(100);
            tamper(&mut v, |v| {
                for f in &files {
                    edit_inode(v, f.ino, |i| i.mode ^= 0o040_000);
                }
                if folder_too {
                    edit_inode(v, d.ino, |i| i.mode ^= 0o100_000);
                }
            });
            let mut v = remount(v);
            let log = v.repair(opts).unwrap();
            assert!(log.after.ok(), "{ctx}: {:#?}", log.after.problems);
            assert!(log.lost.is_empty(), "{ctx}: {:#?}", log.lost);
            let root = v.root().unwrap();
            let d = v.lookup(root, b"folder").unwrap();
            for (i, f) in files.iter().enumerate() {
                let g = v.lookup(d, format!("{i:0>120}").as_bytes()).unwrap();
                assert_eq!(g.ino, f.ino, "{ctx}");
                let mut buf = [0; BLOCK];
                assert_eq!(v.read_at(g, 0, &mut buf), Ok(BLOCK), "{ctx}: {i}");
                assert_eq!(buf, [i as u8 + 1; BLOCK], "{ctx}: {i}");
            }
        }
    }
}

/// The type is not put right alone if the size cannot be right either: then the item
/// would look sound, and nothing could read it.
#[test]
fn a_type_is_corrected_only_if_the_rest_is_right() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; BLOCK]).unwrap();
    tamper(&mut v, |v| {
        edit_inode(v, f.ino, |i| {
            // (No type at all.)
            i.mode = i.mode & 0o7777 | 0o150_000;
            i.size = u64::MAX;
        });
    });
    let mut v = remount(v);
    let log = v.repair(RepairOptions::default()).unwrap();
    let k = Key::new(f.ino, T_INODE, 0);
    let raw = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let mode = InodeBytes::over(&raw).unwrap().mode();
    assert_eq!(mode & 0o170_000, 0o150_000, "{log:#?}");
    assert!(!log.after.ok());
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{:#?}", log.after.problems);
}

fn raw_item(v: &mut Vol, id: u64) -> Vec<u8> {
    let k = Key::new(id, T_SUBVOL, 0);
    v.store.get(ROOT_TREE, &k).unwrap().unwrap()
}

/// Nobody can tell what a subvolume is whose fields contradict each other. Its root node
/// can still be found, and stays in use, although its extent item and its bit are lost.
#[test]
fn the_root_node_of_an_undecided_subvolume_stays_in_use() {
    for encrypted in [true, false] {
        for opts in [RepairOptions::default(), SALVAGE] {
            let ctx = format!("encrypted: {encrypted}, salvage: {}", opts.salvage);
            let mut f = fixture(0xe2);
            let v = &mut f.v;
            let id = match encrypted {
                true => {
                    v.crypt_lock(f.enc).unwrap();
                    f.enc
                }
                false => {
                    // (With a root node of its own.)
                    let id = v.snapshot(b"other", false).unwrap();
                    let at = v.selected_subvol();
                    v.select_subvol(id).unwrap();
                    let root = v.root().unwrap();
                    v.create(root, b"new", 0o644).unwrap();
                    v.select_subvol(at).unwrap();
                    id
                }
            };
            let mut raw = raw_item(v, id);
            let top = SubvolRef::parse(&raw).unwrap().tree().0.block;
            tamper(v, |v| {
                let mut m = SubvolMut::over(&mut raw).unwrap();
                let flags = m.as_ref().flags();
                match encrypted {
                    true => {
                        m.set_flags(flags | SUBVOL_DELETING);
                        m.set_state(crate::format::registry::STATE_DELETED);
                    }
                    false => {
                        m.set_flags(flags | SUBVOL_DELETING | SUBVOL_RECEIVING);
                        m.set_state(9);
                    }
                }
                let k = Key::new(id, T_SUBVOL, 0);
                v.store.insert(ROOT_TREE, k, &raw).unwrap();
                v.store.free_leaked_extent(top).unwrap();
            });
            let mut v = remount(f.v);
            let free = |v: &mut Vol| {
                let runs = v.store.free_runs().unwrap();
                runs.iter().any(|&(s, l)| (s..s + l).contains(&top))
            };
            assert!(free(&mut v), "{ctx}");
            let log = v.repair(opts).unwrap();
            assert!(
                log.refused.iter().any(|l| l.contains("contradict")),
                "{ctx}: {log:#?}"
            );
            assert!(!free(&mut v), "{ctx}: {log:#?}");
            let (k, item) = v.store.extent_containing(top).unwrap();
            assert_eq!((k.objectid, k.offset), (top, 1), "{ctx}");
            let owner = ExtentItem::decode(&k, &item).unwrap().backref.owner();
            assert_eq!(owner, id, "{ctx}");
        }
    }
}

/// A receive that was cut off is only there to be deleted. What is damaged in it neither
/// is a finding nor stops anything, and it does not keep other leaks (REPAIR 2, 3).
#[test]
fn a_damaged_node_of_a_receive_that_was_cut_off() {
    for item_too in [false, true] {
        for opts in [RepairOptions::default(), SALVAGE] {
            let ctx = format!("item too: {item_too}, salvage: {}", opts.salvage);
            let mut v = vol(8192, 1024);
            let f = scattered(&mut v, "database", 200);
            let part = v.snapshot(b"part", false).unwrap();
            // Nodes and data of its own.
            let at = v.selected_subvol();
            v.select_subvol(part).unwrap();
            for i in 0..200u64 {
                v.write_at(f, 2 * i * BLOCK as u64, &[0xee; BLOCK]).unwrap();
            }
            v.select_subvol(at).unwrap();
            clean(&mut v);
            let own = leaves(&mut v, part);
            let kept: Vec<u64> = leaves(&mut v, FIRST_SUBVOL).iter().map(|l| l.0).collect();
            assert!(own.len() > 3 && own.iter().all(|l| !kept.contains(&l.0)));
            tamper(&mut v, |v| {
                v.edit_subvol(part, |sv| sv.flags = SUBVOL_RECEIVING)
                    .unwrap();
                if item_too {
                    let k = Key::new(f.ino, T_EXTENT_DATA, 0);
                    v.store.insert(part, k, &[0xff; 5]).unwrap();
                }
            });
            let own = leaves(&mut v, part);
            let mut v = without(v, &[own[own.len() / 2].0]);
            // (The node itself is a leak: the deletion passes it over.)
            assert!(v.subvol_item(part).is_ok());
            let found = v.check().problems;
            let leak = |l: &String| l.contains("no live node") || l.contains("0 parent pointers");
            assert!(found.iter().all(leak), "{ctx}: {found:#?}");
            let log = v.repair(opts).unwrap();
            assert!(log.after.ok(), "{ctx}: {:#?}", log.after.problems);
            // (The free space is worked out in every repair.)
            let again = v.repair(opts).unwrap().actions;
            assert!(
                again.len() == 1 && again[0].starts_with("bitmaps"),
                "{ctx}: {again:#?}"
            );
            assert_eq!(log.refused, Vec::<String>::new(), "{ctx}");
            assert_eq!(v.subvol_item(part), Err(NxfsError::NotFound), "{ctx}");
            for i in 0..200u64 {
                let r = v.read_at(f, 2 * i * BLOCK as u64, &mut [0; BLOCK]);
                assert_eq!(r, Ok(BLOCK), "{ctx}: {i}");
            }
        }
    }
}

/// An extent lies in one block group. An item that says something else is removed, and
/// what files have there gets a right one, without any step in between that fails.
#[test]
fn an_extent_item_across_a_block_group() {
    for opts in [RepairOptions::default(), SALVAGE] {
        let ctx = format!("salvage: {}", opts.salvage);
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let data = vec![5u8; 6 * BLOCK];
        v.write_at(f, 0, &data).unwrap();
        clean(&mut v);
        let map = Key::new(f.ino, T_EXTENT_DATA, 0);
        let e = v.store.get(FIRST_SUBVOL, &map).unwrap().unwrap();
        let s = FileExtent::decode(&e).unwrap().disk_start;
        let (k, item) = v.store.extent_containing(s).unwrap();
        tamper(&mut v, |v| {
            // Of the file: too long.
            assert!(v.store.delete(EXTENT_TREE, &k).unwrap());
            let long = Key::new(k.objectid, T_EXTENT, 2000);
            v.store.insert(EXTENT_TREE, long, &item).unwrap();
            // Of nobody.
            let mut other = ExtentItem::decode(&k, &item).unwrap();
            other.backref = BackRef::Data {
                subvol: FIRST_SUBVOL,
                ino: 9999,
                offset: 0,
            };
            let over = Key::new(6 * 1024 - 3, T_EXTENT, 9);
            v.store.insert(EXTENT_TREE, over, &other.encode()).unwrap();
        });
        let mut v = remount(v);
        assert!(!v.check().ok());
        let log = v.repair(opts).unwrap();
        assert!(log.after.ok(), "{ctx}: {:#?}\n{log:#?}", log.after.problems);
        let mut buf = vec![0; data.len()];
        assert_eq!(v.read_at(f, 0, &mut buf), Ok(data.len()));
        assert_eq!(buf, data);
        // And its space can be given back.
        v.unlink(root, b"f").unwrap();
        v.reclaim(u64::MAX).unwrap();
        clean(&mut v);
    }
}

/// Behind the last group there can be blocks that belong to none.
#[test]
fn an_extent_item_behind_the_last_group() {
    let mut v = vol(8192 + 117, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; BLOCK]).unwrap();
    let (gs, gl) = *v.store.block_groups().unwrap().last().unwrap();
    let at = gs + gl + 10;
    assert!(v.store.run_end(at, 4).is_ok(), "{at}");
    let item = ExtentItem {
        refcount: 1,
        flags: EXT_DATA,
        generation: 1,
        backref: BackRef::Data {
            subvol: FIRST_SUBVOL,
            ino: 9999,
            offset: 0,
        },
        crc: 0,
    };
    tamper(&mut v, |v| {
        let k = Key::new(at, T_EXTENT, 4);
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    let mut v = remount(v);
    assert!(!v.check().ok());
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{:#?}", log.after.problems);
}

/// A repair makes the right item beside the wrong one. From then on only the right one
/// may be found: also when the file is deleted in the same repair, and when the wrong one
/// has to wait because something hides what is in use.
#[test]
fn a_wrong_extent_item_is_gone_before_a_right_one_is_used() {
    for hidden in [false, true] {
        for (inside, len) in [(0u64, 2000), (2, 2000), (0, 1 << 20), (2, 1 << 20)] {
            for opts in [RepairOptions::default(), SALVAGE] {
                let ctx = format!(
                    "hidden: {hidden}, at {inside}, {len} blocks, salvage: {}",
                    opts.salvage
                );
                let mut v = vol(8192, 1024);
                let root = v.root().unwrap();
                let f = v.create(root, b"f", 0o644).unwrap();
                v.write_at(f, 0, &vec![5; 6 * BLOCK]).unwrap();
                let g = v.create(root, b"g", 0o644).unwrap();
                v.write_at(g, 0, &vec![6; 6 * BLOCK]).unwrap();
                v.sync().unwrap();
                let map = Key::new(f.ino, T_EXTENT_DATA, 0);
                let e = v.store.get(FIRST_SUBVOL, &map).unwrap().unwrap();
                let s = FileExtent::decode(&e).unwrap().disk_start;
                let (k, item) = v.store.extent_containing(s).unwrap();
                v.reclaim_on_request = true;
                v.unlink(root, b"f").unwrap();
                tamper(&mut v, |v| {
                    if inside == 0 {
                        assert!(v.store.delete(EXTENT_TREE, &k).unwrap());
                    }
                    // Across a group, or behind the end of the device.
                    let long = Key::new(k.objectid + inside, T_EXTENT, len);
                    v.store.insert(EXTENT_TREE, long, &item).unwrap();
                });
                let mut disk = v.into_dev();
                if hidden {
                    // A locked subvolume.
                    let mut v = Volume::mount_with(disk, false, (5, 0), &late()).unwrap();
                    super::crypt_store_tests::create_enc_root_flags(&mut v, b"vault", 7, 40, 0);
                    disk = v.into_dev();
                }
                let mut v = Volume::mount_with(disk, false, (6, 0), &late()).unwrap();
                let log = v.repair(opts).unwrap();
                assert!(log.after.ok(), "{ctx}: {:#?}\n{log:#?}", log.after.problems);
                let mut buf = vec![0; 6 * BLOCK];
                assert_eq!(v.read_at(g, 0, &mut buf), Ok(buf.len()), "{ctx}");
                assert!(buf.iter().all(|&b| b == 6), "{ctx}");
                v.reclaim(u64::MAX).unwrap();
                clean(&mut v);
            }
        }
    }
}

/// The root node that an undecided subvolume shares with a snapshot has a reference of
/// both: with less, a change of the one would give back the node of the other.
#[test]
fn a_root_node_shared_with_an_undecided_subvolume_counts_twice() {
    for owner_too in [false, true] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 9000]).unwrap();
        v.sync().unwrap();
        let id = v.snapshot(b"other", false).unwrap();
        v.sync().unwrap();
        // (As after a loss of a level: a child that both had is the root of each. The one
        // that made it, and that its extent item names, is the living one or the other.)
        let from = if owner_too { id } else { FIRST_SUBVOL };
        let mut raw = raw_item(&mut v, from);
        let tree = SubvolRef::parse(&raw).unwrap().tree();
        let top = tree.0.block;
        let count = |v: &mut Vol| {
            let (k, item) = v.store.extent_containing(top).unwrap();
            ExtentItem::decode(&k, &item).unwrap().refcount
        };
        assert_eq!(count(&mut v), 1);
        let mut living = raw_item(&mut v, FIRST_SUBVOL);
        SubvolMut::over(&mut living).unwrap().set_tree(tree);
        tamper(&mut v, |v| {
            let mut m = SubvolMut::over(&mut raw).unwrap();
            m.set_flags(SUBVOL_DELETING | SUBVOL_RECEIVING);
            m.set_state(9);
            for (id, item) in [(id, &raw), (FIRST_SUBVOL, &living)] {
                let k = Key::new(id, T_SUBVOL, 0);
                v.store.insert(ROOT_TREE, k, item).unwrap();
            }
        });
        let mut v = remount(v);
        let raise = RepairOptions {
            raise_refcounts: true,
            ..RepairOptions::default()
        };
        let log = v.repair(raise).unwrap();
        let undecided = |l: &String| l.contains("contradict");
        assert!(log.refused.iter().any(undecided), "{log:#?}");
        assert_eq!(count(&mut v), 2, "{owner_too}: {log:#?}");
    }
}

/// One flag that says "being received" or "deleted", in a subvolume whose state is another
/// one, does not hide what is damaged in it.
#[test]
fn a_wrong_flag_hides_no_damaged_node() {
    for flag in [SUBVOL_RECEIVING, SUBVOL_DELETING] {
        let mut v = vol(8192, 1024);
        scattered(&mut v, "database", 200);
        let id = v.snapshot(b"other", false).unwrap();
        v.sync().unwrap();
        v.select_subvol(id).unwrap();
        let root = v.root().unwrap();
        v.create(root, b"new", 0o644).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        v.sync().unwrap();
        let mut raw = raw_item(&mut v, id);
        let kept: Vec<u64> = leaves(&mut v, FIRST_SUBVOL).iter().map(|l| l.0).collect();
        let own = leaves(&mut v, id);
        let own = own.iter().find(|l| !kept.contains(&l.0)).unwrap().0;
        tamper(&mut v, |v| {
            let mut m = SubvolMut::over(&mut raw).unwrap();
            let flags = m.as_ref().flags();
            m.set_flags(flags | flag);
            let k = Key::new(id, T_SUBVOL, 0);
            v.store.insert(ROOT_TREE, k, &raw).unwrap();
        });
        let p = without(v, &[own]).check().problems;
        let told = |l: &String| l.contains(&format!("{own}")) && !l.contains("meta extent");
        assert!(p.iter().any(told), "flag {flag}, node {own}: {p:#?}");
    }
}

/// The field `state` decides if a flag is missing: of what a deletion has given back
/// nothing is read, and nothing is told about it.
#[test]
fn a_missing_flag_makes_no_other_findings() {
    for (steps, what) in [
        (0u64, "a receive"),
        (2, "a part is gone"),
        (0, "all is gone"),
    ] {
        let mut v = vol(8192, 1024);
        let f = scattered(&mut v, "database", 200);
        let id = v.snapshot(b"other", false).unwrap();
        // (Nodes of its own.)
        v.select_subvol(id).unwrap();
        for i in 0..200u64 {
            v.write_at(f, 2 * i * BLOCK as u64, &[0xee; BLOCK]).unwrap();
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
        v.sync().unwrap();
        let mut v = remount(v);
        if what == "a receive" {
            tamper(&mut v, |v| {
                v.edit_subvol(id, |sv| sv.flags = SUBVOL_RECEIVING).unwrap();
            });
        } else {
            v.delete_subvol_later(id).unwrap();
            v.sync().unwrap();
            v.set_reclaim_items_per_txn(MIN_RECLAIM_ITEMS_PER_TXN)
                .unwrap();
            v.reclaim(steps).unwrap();
        }
        let mut raw = raw_item(&mut v, id);
        if what == "all is gone" {
            SubvolMut::over(&mut raw)
                .unwrap()
                .set_tree(Ptr40(TreePtr::NONE));
        }
        let sv = SubvolRef::parse(&raw).unwrap();
        assert_eq!(sv.cursor() != Cursor::BEGIN, steps > 0, "{what}");
        let flags = sv.flags() & !(SUBVOL_RECEIVING | SUBVOL_DELETING);
        SubvolMut::over(&mut raw).unwrap().set_flags(flags);
        tamper(&mut v, |v| {
            let k = Key::new(id, T_SUBVOL, 0);
            v.store.insert(ROOT_TREE, k, &raw).unwrap();
        });
        let p = remount(v).check().problems;
        let of_item = |l: &String| l.contains("contradict each other");
        let leak = |l: &String| l.contains("no live node") || l.contains("parent pointers");
        assert!(p.iter().any(of_item), "{what}: {p:#?}");
        let gone = what == "all is gone";
        assert!(
            p.iter().all(|l| of_item(l) || gone && leak(l)),
            "{what}: {p:#?}"
        );
    }
}

/// Where file block `fb` is on the disk.
fn block_of(v: &Vol, ino: u64, fb: u64) -> u64 {
    let (s, e) = v.extent_at(ino, fb).unwrap().unwrap();
    e.disk_start + (fb - s)
}

/// A write that begins in front of preallocated blocks takes those for what lies there,
/// however many extents are before them.
#[test]
fn a_write_uses_the_preallocated_blocks_behind_other_extents() {
    const PRE: u64 = 64;
    for encrypted in [false, true] {
        for before in [1u64, 2, 3] {
            let mut v = fixture(41).v;
            let sub = v.list_subvols().unwrap();
            let sub = sub.iter().find(|s| s.encrypted == encrypted).unwrap().id;
            v.select_subvol(sub).unwrap();
            let root = v.root().unwrap();
            let f = v.create(root, b"some", 0o644).unwrap();
            let at = |fb: u64| fb * BLOCK as u64;
            // (From the last one to the first: each is an extent of its own.)
            for fb in (0..before).rev() {
                v.write_at(f, at(fb), &[1; BLOCK]).unwrap();
            }
            v.fallocate(f, 0, at(before), at(PRE)).unwrap();
            v.sync().unwrap();
            let (s, e) = v.next_extent(f.ino, before, before + 1).unwrap().unwrap();
            assert_eq!((s, e.kind, e.lblocks()), (before, EXT_PREALLOC, PRE));

            let mut data = vec![0u8; (before + PRE) as usize * BLOCK];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i * 7 / 5) as u8;
            }
            let (mut done, len) = (0, data.len());
            while done < len {
                done += v.write_at(f, done as u64, &data[done..]).unwrap();
            }
            for fb in before..before + PRE {
                let (have, want) = (block_of(&v, f.ino, fb), e.disk_start + fb - before);
                assert_eq!(have, want, "block {fb}, {before} before, {encrypted}");
            }
            let mut back = vec![0; len];
            v.read_at(f, 0, &mut back).unwrap();
            assert!(back == data);
            v.sync().unwrap();
            clean(&mut v);
        }
    }
}

/// An extent of lost data that goes on behind the end of every file is damage in one
/// item: looking for a hole ends at the end of the file.
#[test]
fn a_lost_extent_without_end_has_no_hole() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 3 * BLOCK]).unwrap();
    v.sync().unwrap();
    tamper(&mut v, |v| {
        let lost = FileExtent::lost(u64::MAX / BLOCK as u64, 1);
        let k = Key::new(f.ino, T_EXTENT_DATA, BLOCK as u64);
        v.store.insert(FIRST_SUBVOL, k, &lost.encode()).unwrap();
    });
    let size = 3 * BLOCK as u64;
    assert_eq!(v.seek_hole(f, 0).unwrap(), size);
    assert_eq!(v.seek_hole(f, size - 1).unwrap(), size);
    assert_eq!(v.seek_data(f, size - 1).unwrap(), size - 1);
}

/// Two extent items that have the same block: it is freed once.
#[test]
fn a_block_of_two_extents_is_not_freed_twice() {
    for g_first in [true, false] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        v.write_at(f, 0, &[1; 4 * BLOCK]).unwrap();
        v.write_at(g, 0, &[2; BLOCK]).unwrap();
        v.sync().unwrap();
        let shared = block_of(&v, f.ino, 0) + 2;
        let generation = v.extent_at(g.ino, 0).unwrap().unwrap().1.generation;
        tamper(&mut v, |v| {
            let item = ExtentItem {
                refcount: 1,
                flags: EXT_DATA,
                generation,
                backref: BackRef::Data {
                    subvol: FIRST_SUBVOL,
                    ino: g.ino,
                    offset: 0,
                },
                crc: 0,
            };
            let k = Key::new(shared, T_EXTENT, 1);
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
            let k = Key::new(g.ino, T_EXTENT_DATA, 0);
            let e = FileExtent::written(shared, 1, generation);
            v.store.insert(FIRST_SUBVOL, k, &e.encode()).unwrap();
        });
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 1000,
        })
        .unwrap();
        let used = v.statfs().1;
        let (one, other) = if g_first { (g, f) } else { (f, g) };
        v.truncate(one, 0).unwrap();
        assert_eq!(v.truncate(other, 0), Err(NxfsError::Corrupted));
        // What was done before that call stays, and nothing else.
        v.sync().unwrap();
        assert!(v.inode(other.ino).unwrap().size > 0);
        assert_eq!(v.inode(one.ino).unwrap().size, 0);
        assert!(v.statfs().1 <= used);
    }
}

/// The same for a block that is freed without a look at its extent item, such as a node
/// of one of the volume's own trees.
#[test]
fn a_block_is_not_freed_twice_in_one_transaction() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 4 * BLOCK]).unwrap();
    v.sync().unwrap();
    let at = block_of(&v, f.ino, 0);
    for (start, len) in [(at + 1, 1), (at, 2), (at + 1, 3), (at, 4)] {
        v.store.begin().unwrap();
        v.store.free_blocks(at + 1, 1).unwrap();
        assert_eq!(v.store.free_blocks(start, len), Err(NxfsError::Corrupted));
        v.store.abort();
    }
    clean(&mut v);
}

/// `f` while data finds space only in pieces of `most` blocks: it has to end.
fn in_pieces<T>(most: u64, f: impl FnOnce() -> T) -> T {
    TEST_DATA_PIECES.with(|c| c.set((most, 200)));
    let r = f();
    TEST_DATA_PIECES.with(|c| c.set((0, 0)));
    r
}

/// The estimate says that there is room, and then there is none: the copy ends with an
/// error, or with what was done before, whether other changes wait for their commit or
/// not.
#[test]
fn a_copy_without_space_ends() {
    for batched in [false, true] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        let data: Vec<u8> = (0..40 * BLOCK).map(|i| (i % 251) as u8).collect();
        v.write_at(f, 0, &data).unwrap();
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1000,
            })
            .unwrap();
        }
        let len = data.len() as u64 - 1;
        for waiting in [false, true] {
            if waiting {
                v.create(root, b"other", 0o644).unwrap();
            }
            let r = in_pieces(0, || v.clone_range(f, 1, g, 0, len));
            assert_eq!(r, Err(NxfsError::NoSpace), "{batched} {waiting}");
            assert_eq!(v.inode(g.ino).unwrap().size, 0);
        }
        assert_eq!(v.clone_range(f, 1, g, 0, len), Ok(len));
        let mut got = vec![0; len as usize];
        v.read_at(g, 0, &mut got).unwrap();
        assert!(got == data[1..]);
        v.lookup(root, b"other").unwrap();
        v.sync().unwrap();
        clean(&mut v);
    }
}

/// The same for data that is received. If there is space only in small pieces, it goes in
/// smaller parts.
#[test]
fn a_receive_without_space_ends() {
    let mut src = vol(8192, 1024);
    let root = src.root().unwrap();
    let f = src.create(root, b"f", 0o644).unwrap();
    let data: Vec<u8> = (0..40 * BLOCK).map(|i| (i % 251) as u8).collect();
    src.write_at(f, 0, &data).unwrap();
    let snap = src.snapshot(b"s", true).unwrap();
    let mut stream = Vec::new();
    src.send(snap, None, &SendOptions::new(), &mut stream)
        .unwrap();
    let opts = ReceiveOptions::new();
    for most in [0, 1, 5] {
        let mut v = vol(8192, 1024);
        let r = in_pieces(most, || v.receive(&mut &stream[..], &opts));
        if most == 0 {
            assert_eq!(r, Err(NxfsError::NoSpace));
        } else {
            v.select_subvol(r.unwrap()).unwrap();
            let root = v.root().unwrap();
            let f = v.lookup(root, b"f").unwrap();
            let mut got = vec![0; data.len()];
            v.read_at(f, 0, &mut got).unwrap();
            assert!(got == data);
        }
        clean(&mut v);
    }
}

/// A deleted file whose last mapping goes in pieces, of which the first ones were never
/// written: they have no checksums, and so no node changes before the commit.
#[test]
fn a_piece_that_was_never_written_is_progress() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"f", 0o644).unwrap();
    let b = BLOCK as u64;
    v.fallocate(f, 0, 0, 900 * b).unwrap();
    v.write_at(f, 400 * b, &[1; 10 * BLOCK]).unwrap();
    v.sync().unwrap();
    let one = |v: &Vol, fb| v.extent_at(f.ino, fb).unwrap().unwrap().1.kind;
    assert_ne!(one(&v, 400), EXT_PREALLOC);
    TEST_ONLY_PIECES.with(|c| c.set(true));
    let r = v.unlink(root, b"f").and_then(|()| v.sync());
    TEST_ONLY_PIECES.with(|c| c.set(false));
    assert_eq!(r, Ok(()));
    assert!(v.inode(f.ino).is_err(), "it is still there");
    assert!(v.statfs().1 <= base + 2);
    clean(&mut v);
}

/// The leaf with the inode of a folder is lost, and nothing else of it. Each name is
/// there after the salvage, or a line says that it is gone.
#[test]
fn a_salvage_tells_each_name_that_it_gives_up() {
    let (mut v, d, files) = big_folder(100);
    let root = v.root().unwrap();
    let k = inode_key_of(d.ino);
    let hit = leaves(&mut v, FIRST_SUBVOL)
        .into_iter()
        .find(|l| l.1 <= k && k <= l.2)
        .unwrap();
    let mut v = without(v, &[hit.0]);
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{:#?}", log.after.problems);
    let all: Vec<String> = log.actions.iter().chain(&log.lost).cloned().collect();
    std::println!("{hit:?} {all:#?}");
    let root = v.root().unwrap_or(root);
    let folder = v.lookup(root, b"folder");
    for (i, f) in files.iter().enumerate() {
        let name = format!("{i:0>120}");
        let there = folder.and_then(|d| v.lookup(d, name.as_bytes())).is_ok();
        let told = log.lost.iter().any(|l| l.contains(&name));
        assert!(there || told, "inode {}: {name}", f.ino);
    }
}

fn inode_key_of(ino: u64) -> Key {
    Key::new(ino, T_INODE, 0)
}

/// A receive into a new subvolume broke off: its name can be used again, and only one has
/// it.
#[test]
fn the_name_of_a_receive_that_broke_off_is_free() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[7; 9 * BLOCK]).unwrap();
    v.snapshot(b"s", true).unwrap();
    let all = v.list_subvols().unwrap();
    let id = all.iter().find(|s| s.name == b"s").unwrap().id;
    let mut stream = Vec::new();
    v.send(id, None, &SendOptions::new(), &mut stream).unwrap();
    let half = ReceiveOptions {
        name: Some(b"x".to_vec()),
        ..Default::default()
    };
    let r = v.receive(&mut &stream[..stream.len() - 9], &half);
    assert!(r.is_err());
    let names = |v: &mut Vol, name: &[u8]| {
        let all = v.subvol_entries().unwrap();
        let has = |id: u64, v: &mut Vol| v.subvol_item(id).unwrap().name == name;
        all.iter().filter(|s| has(s.0, v)).count()
    };
    assert_eq!(names(&mut v, b"x"), 1, "it is there");
    v.snapshot(b"x", false).unwrap();
    assert_eq!(names(&mut v, b"x"), 1);
    assert_eq!(v.snapshot(b"x", false), Err(NxfsError::Exist));
    clean(&mut v);
}

/// What a finding is does not depend on the names in it.
#[test]
fn a_finding_is_a_leak_only_if_it_is_one() {
    use super::fsck::Severity::{Corruption, Leak};
    let (mut v, ..) = big_folder(100);
    let root = v.root().unwrap();
    v.create(root, b"notes (leak)", 0o644).unwrap();
    v.sync().unwrap();
    let last = leaves(&mut v, FIRST_SUBVOL).last().unwrap().0;
    let r = without(v, &[last]).check();
    std::println!("{:#?}", r.problems);
    assert!(r.problems.iter().any(|p| p.contains("notes (leak)")));
    assert!(r.count(Corruption) > 0);
    for (i, p) in r.problems.iter().enumerate() {
        let leak = p.ends_with("(leak)");
        assert_eq!(r.severity(i) == Leak, leak, "{p}");
    }
}

/// One block of a file cannot be read: `send` stops, and it can be asked for the file.
#[test]
fn a_send_that_fails_names_the_file() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"folder", 0o755).unwrap();
    let mut at = 0;
    for name in [&b"good"[..], b"bad", b"other"] {
        let f = v.create(d, name, 0o644).unwrap();
        v.write_at(f, 0, &[name[0]; 9 * BLOCK]).unwrap();
        if name == b"bad" {
            at = v.extent_at(f.ino, 0).unwrap().unwrap().1.disk_start;
        }
    }
    v.snapshot(b"s", true).unwrap();
    let mut v = without(v, &[at + 3]);
    let all = v.list_subvols().unwrap();
    let id = all.iter().find(|s| s.name == b"s").unwrap().id;
    let r = v.send(id, None, &SendOptions::new(), &mut Vec::new());
    assert!(r.is_err());
    assert_eq!(v.send_failed_at().as_deref(), Some("/folder/bad"));
    // The next one has not failed.
    let cur = v.send_begin(id, None, &SendOptions::new()).unwrap();
    assert_eq!(v.send_failed_at(), None);
    v.send_end(cur);
}

/// Of a very long path, only the end is shown, and little memory is used.
#[test]
fn a_send_that_fails_far_down_names_the_end_of_the_path() {
    let mut v = vol(8192, 1024);
    let mut d = v.root().unwrap();
    for i in 0..60 {
        let name = format!("{i:03}{}", "d".repeat(200));
        d = v.mkdir(d, name.as_bytes(), 0o755).unwrap();
    }
    let f = v.create(d, b"bad", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9 * BLOCK]).unwrap();
    let at = v.extent_at(f.ino, 0).unwrap().unwrap().1.disk_start;
    let id = v.snapshot(b"s", true).unwrap();
    let mut v = without(v, &[at + 3]);
    assert!(
        v.send(id, None, &SendOptions::new(), &mut Vec::new())
            .is_err()
    );
    let path = v.send_failed_at().unwrap();
    assert!(path.starts_with(".../0"), "{path}");
    assert!(path.ends_with(&format!("/059{}/bad", "d".repeat(200))));
    assert!((4096..4400).contains(&path.len()), "{}", path.len());
}

/// An attribute stands where its name does not lead, in the snapshot only. The backup must
/// not lose it without a word.
#[test]
fn a_send_does_not_drop_an_attribute_that_is_in_the_wrong_place() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_xattr(f, b"user.a", b"1", 0).unwrap();
    v.set_xattr(f, b"user.b", b"2", 0).unwrap();
    let one = v.snapshot(b"one", true).unwrap();
    v.write_at(f, 0, b"changed").unwrap();
    let (lo, hi) = (Key::new(f.ino, T_XATTR, 0), Key::new(f.ino, T_XATTR + 1, 0));
    let (k, item) = v.store.first_in_shared(SV, &lo, &hi).unwrap().unwrap();
    tamper(&mut v, |v| {
        assert!(v.store.delete(SV, &k).unwrap());
        let wrong = Key::new(f.ino, T_XATTR, k.offset + 1);
        v.store.insert(SV, wrong, &item).unwrap();
    });
    let two = v.snapshot(b"two", true).unwrap();
    let r = v.send(two, Some(one), &SendOptions::new(), &mut Vec::new());
    assert_eq!(r.err(), Some(NxfsError::Corrupted));
    // In the parent only: neither.
    let r = v.send(one, Some(two), &SendOptions::new(), &mut Vec::new());
    assert_eq!(r.err(), Some(NxfsError::Corrupted));
}

/// Two copies that were received on their own have different keys for the hashes of names:
/// the attributes are the same nevertheless.
#[test]
fn a_send_finds_attributes_in_a_parent_with_another_hash_key() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..40 {
        let name = format!("user.name-{i}").into_bytes();
        v.set_xattr(root, &name, b"value", 0).unwrap();
    }
    let s = v.snapshot(b"s", true).unwrap();
    let stream = send_to_vec(&mut v, s, None, false);
    let a = receive_from_slice(&mut v, &stream, Some(b"a")).unwrap();
    let b = receive_from_slice(&mut v, &stream, Some(b"b")).unwrap();
    assert_ne!(
        v.store.dir_hash_key_for(a).unwrap(),
        v.store.dir_hash_key_for(b).unwrap()
    );
    let between = send_to_vec(&mut v, b, Some(a), false);
    assert!(!between.windows(10).any(|w| w == b"user.name-"));
}

/// Two volumes with the same random calls, one with room for the bitmaps of three groups
/// only: every block of them is the same in the end, and the limit holds.
#[test]
fn bitmaps_that_are_dropped_and_read_again_change_nothing() {
    let limit = 3 * BLOCK;
    let run = |seed: u64, bitmaps: Option<usize>| {
        let mut rng = super::tests::Rng(seed);
        let opts = MountOptions {
            bitmap_bytes: bitmaps,
            ..super::alloc_skip_tests::no_chance()
        };
        let dev = vol(20 * 1024, 1024).into_dev();
        let mut v = Volume::mount_with(dev, false, (5, 0), &opts).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 40,
        })
        .unwrap();
        let root = v.root().unwrap();
        let mut most = 0;
        for i in 0..250 {
            let name = format!("f{}", rng.below(60));
            let len = rng.below(150) as usize * 4000;
            let _ = match rng.below(8) {
                0..4 => {
                    let f = v.lookup(root, name.as_bytes());
                    let f = f.or_else(|_| v.create(root, name.as_bytes(), 0o644));
                    f.and_then(|f| v.write_at(f, rng.below(3_000_000), &vec![i as u8; len]))
                        .map(|_| ())
                }
                4 | 5 => v.unlink(root, name.as_bytes()),
                6 => v.snapshot(name.as_bytes(), true).map(|_| ()),
                _ => match v
                    .list_subvols()
                    .unwrap()
                    .iter()
                    .find(|s| s.id != FIRST_SUBVOL)
                {
                    Some(s) => v.delete_subvol(s.id),
                    None => v.sync(),
                },
            };
            if rng.below(10) == 0 {
                v.sync().unwrap();
                // (What the next group needs comes on top.)
                most = most.max(v.store.bitmap_bytes());
            }
        }
        v.sync().unwrap();
        clean(&mut v);
        v.unmount().map(|dev| (dev, most)).unwrap()
    };
    let mut needed = 0;
    for seed in 1..6 {
        let (a, all) = run(seed, None);
        let (b, most) = run(seed, Some(limit));
        needed += usize::from(all > most);
        std::println!("{seed}: {most} of {all}");
        let read = |d: &MemoryDisk, b| {
            let mut buf = [0; BLOCK];
            d.read_block(b, &mut buf).unwrap();
            buf
        };
        let other = (0..a.total_blocks()).find(|&x| read(&a, x) != read(&b, x));
        assert_eq!(other, None, "seed {seed}");
        assert!(most <= 8 * BLOCK, "seed {seed}: {most}");
    }
    assert!(needed > 2, "the limit was not needed");
}

/// Every group is used, one after the other: with a limit the bitmaps stay few, also when
/// all of it is freed and checked.
#[test]
fn the_limit_for_bitmaps_holds_on_a_large_volume() {
    let run = |limit: Option<usize>| {
        let mut v = vol(60 * 1024, 1024);
        v.set_bitmap_bytes(limit);
        let root = v.root().unwrap();
        let mut most = 0;
        let mut look = |v: &Vol| most = most.max(v.store.bitmap_bytes());
        for i in 0..55 {
            let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
            v.fallocate(f, 0, 0, 1000 * BLOCK as u64).unwrap();
            look(&v);
        }
        for i in 0..55 {
            v.unlink(root, format!("f{i}").as_bytes()).unwrap();
            look(&v);
        }
        clean(&mut v);
        look(&v);
        most / BLOCK
    };
    let (all, few) = (run(None), run(Some(4 * BLOCK)));
    assert!(all > 50, "{all}");
    assert!(few <= 6, "{few}");
}

/// A volume in a batch, with `n` deleted files of `each` blocks that are not freed yet.
fn with_backlog(total: usize, n: usize, each: u64) -> Vol {
    let mut v = vol(total, 1024);
    v.set_reclaim_items_per_txn(4).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let root = v.root().unwrap();
    for i in 0..n {
        let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
        v.fallocate(f, 0, 0, each * BLOCK as u64).unwrap();
    }
    v.sync().unwrap();
    for i in 0..n {
        v.unlink(root, format!("f{i}").as_bytes()).unwrap();
    }
    v
}

/// Neither an `fsync` nor a batch that is full waits until all deleted files are freed.
#[test]
fn an_fsync_does_not_wait_for_deleted_files() {
    let mut v = with_backlog(8192, 100, 8);
    let root = v.root().unwrap();
    let f = v.create(root, b"small", 0o644).unwrap();
    let before = v.statfs().2;
    v.fsync(f).unwrap();
    assert_eq!(v.statfs().2, before + 1);
    assert!(!v.batch_pending() && v.reclaim_pending().unwrap());

    // The first change after this fills the batch.
    v.set_durability(Durability::Batched { max_dirty_nodes: 1 })
        .unwrap();
    let before = v.statfs().2;
    v.create(root, b"more", 0o644).unwrap();
    assert!(!v.batch_pending());
    assert_eq!(v.statfs().2, before + 1);
    assert!(v.reclaim_pending().unwrap());
    v.sync().unwrap();
    assert!(!v.reclaim_pending().unwrap());
    clean(&mut v);
}

/// A call that finds no room frees as much as it needs, not all there is.
#[test]
fn a_call_without_room_frees_only_what_it_needs() {
    let mut v = with_backlog(16384, 400, 32);
    v.commit_batch().unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"new", 0o644).unwrap();
    let (mut at, mut waits, mut most) = (0u64, 0u64, 0u64);
    let piece = 64 * BLOCK as u64;
    while v.reclaim_pending().unwrap() {
        let before = v.statfs().2;
        v.fallocate(f, 0, at, piece).unwrap();
        at += piece;
        let spent = v.statfs().2 - before;
        waits += u64::from(spent > 1);
        most = most.max(spent);
        assert!(at < 1 << 30);
    }
    std::println!("{waits} calls freed something, at most {most} commits");
    assert!(waits > 3 && most <= 40, "{waits} {most}");
    // Nothing of the room is missing at the end.
    while v.fallocate(f, 0, at, piece).is_ok() {
        at += piece;
    }
    assert!(at / BLOCK as u64 > 12_800, "{}", at / BLOCK as u64);
    v.sync().unwrap();
    clean(&mut v);
}

/// With discards on request a commit does none, and those that wait do not take the room.
#[test]
fn discards_on_request_do_not_keep_a_commit_waiting() {
    let run = |discards: Discards| {
        let opts = MountOptions {
            discards,
            ..MountOptions::default()
        };
        let v = vol(16384, 1024);
        let mut v = Volume::mount_with(v.unmount().unwrap(), false, (2000, 0), &opts).unwrap();
        v.store.dev.record_discards(true);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &vec![1; 1000 * BLOCK]).unwrap();
        for i in 0..300u32 {
            let at = u64::from(i * 389 % 1000) * BLOCK as u64;
            v.write_at(f, at, &vec![i as u8; BLOCK]).unwrap();
        }
        v
    };
    assert!(run(Discards::InCommit).store.dev.discard_log.len() > 100);
    let mut v = run(Discards::Never);
    assert_eq!(
        (v.store.dev.discard_log.len(), v.discard_pending(10)),
        (0, 0)
    );
    let mut v = run(Discards::OnRequest);
    assert!(v.store.dev.discard_log.is_empty());
    let waiting = v.store.undiscarded_blocks();
    assert!(waiting > 100);
    let left = v.discard_pending(1);
    assert_eq!(v.store.dev.discard_log.len(), 1);
    assert_eq!(v.discard_pending(left), 0);
    let told: u64 = v.store.dev.discard_log.iter().map(|d| d.1).sum();
    assert_eq!(told, waiting);
    assert_eq!(v.store.undiscarded_blocks(), 0);
    clean(&mut v);

    // Nobody asks, and the volume is written over many times: there is always room.
    let root = v.root().unwrap();
    let mut names = 0u32;
    let mut most = 0;
    for round in 0..12 {
        while v.statfs().1 * 100 / v.statfs().0 < 90 {
            let f = v
                .create(root, format!("n{names}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &vec![round; 100 * BLOCK]).unwrap();
            names += 1;
            most = most.max(v.store.undiscarded_blocks());
        }
        while names > 0 {
            names -= 1;
            v.unlink(root, format!("n{names}").as_bytes()).unwrap();
            most = most.max(v.store.undiscarded_blocks());
        }
    }
    // (Also with most of the volume waiting.)
    assert!(most > 16384 / 2, "{most}");
    clean(&mut v);
}

/// The list in pieces is the whole list, also beside an item that has no business there,
/// and a name is free or not whatever else has it.
#[test]
fn the_list_of_subvolumes_in_pieces() {
    let mut v = vol(8192, 1024);
    for i in 0..40 {
        v.snapshot(format!("s{i}").as_bytes(), true).unwrap();
    }
    let part = v.snapshot(b"part", false).unwrap();
    let ids: Vec<u64> = v.list_subvols().unwrap().iter().map(|s| s.id).collect();
    assert_eq!(ids.len(), 42);
    tamper(&mut v, |v| {
        for id in [ids[3], ids[20]] {
            let k = Key::new(id, T_SUBVOL - 1, 0);
            v.store.insert(ROOT_TREE, k, b"junk").unwrap();
        }
        v.edit_subvol(part, |sv| sv.flags = SUBVOL_RECEIVING)
            .unwrap();
    });
    for step in [1, 2, 3, 7, 41, 42, 1000] {
        let mut got: Vec<u64> = Vec::new();
        loop {
            let after = got.last().copied().unwrap_or(0);
            let l = v.list_subvols_after(after, step).unwrap();
            got.extend(l.iter().map(|s| s.id));
            if l.len() < step {
                break;
            }
        }
        assert_eq!(got, ids[..41], "{step}");
    }
    assert_eq!(v.snapshot(b"s39", true), Err(NxfsError::Exist));
    assert_eq!(v.subvol_by_name(b"part"), Err(NxfsError::NotFound));
    let new = v.snapshot(b"part", true).unwrap();
    assert_eq!(v.subvol_by_name(b"part"), Ok(new));
    assert_eq!(v.subvol_item(part), Err(NxfsError::NotFound));
}
