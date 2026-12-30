// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! File data that a salvage cannot find (`fs/lost.rs`): it must not read as
//! zeros, and the user must learn which file it was.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::fsck::Report;
use super::pool_test_help::*;
use super::send::SendOptions;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn byte(i: u64) -> u8 {
    (i % 250) as u8 + 1
}

/// A file of `n` separate blocks, with a hole after each.
pub(super) fn scattered<D: BlockDevice>(v: &mut Volume<D>, name: &str, n: u64) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    for i in 0..n {
        v.write_at(f, 2 * i * BLOCK as u64, &[byte(i); BLOCK])
            .unwrap();
    }
    f
}

/// Leaves of `tree`: block, first key, last key.
pub(super) fn leaves<D: BlockDevice>(v: &mut Volume<D>, tree: u64) -> Vec<(u64, Key, Key)> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            if let super::node::Body::Leaf(items) = &n.body
                && let (Some(a), Some(z)) = (items.first(), items.last())
            {
                out.push((b, a.0, z.0));
            }
            Ok(())
        })
        .unwrap();
    out.sort_by_key(|l| l.1);
    out
}

/// The leaves that hold only extents of `ino`.
pub(super) fn extent_leaves<D: BlockDevice>(
    v: &mut Volume<D>,
    tree: u64,
    ino: u64,
) -> Vec<(u64, Key, Key)> {
    let only = |k: &Key| k.objectid == ino && k.ty == T_EXTENT_DATA;
    let mut out = leaves(v, tree);
    out.retain(|(_, a, z)| only(a) && only(z));
    assert!(!out.is_empty(), "no leaf with extents only");
    out
}

/// Zeros in the place of these blocks, and a new mount.
pub(super) fn hurt(v: Volume<MemoryDisk>, blocks: &[u64]) -> Volume<MemoryDisk> {
    let mut dev = v.into_dev();
    for &b in blocks {
        dev.write_block(b, &[0; BLOCK]).unwrap();
    }
    Volume::mount(dev, false, (5, 0)).unwrap()
}

/// Read each block of `f` as `scattered` wrote it. Returns those that fail.
fn check_scattered<D: BlockDevice>(
    v: &mut Volume<D>,
    tree: u64,
    f: InodeRef,
    n: u64,
    ctx: &str,
) -> Vec<u64> {
    let mut bad = Vec::new();
    for b in 0..2 * n - 1 {
        let mut buf = [0xee; BLOCK];
        match v.read_at_in(tree, f, b * BLOCK as u64, &mut buf) {
            Ok(_) => {
                let want = if b % 2 == 0 { byte(b / 2) } else { 0 };
                assert!(buf == [want; BLOCK], "{ctx}: block {b} reads {}", buf[0]);
            }
            Err(e) => {
                // (`Corrupted`: its leaf is damaged, and nobody has repaired that yet.)
                let known = matches!(e, NxfsError::Io | NxfsError::Corrupted);
                assert!(known, "{ctx}: block {b}: {e:?}");
                bad.push(b);
            }
        }
    }
    bad
}

/// Nothing to do any more, apart from the rebuild of free space.
pub(super) fn assert_idle(log: &RepairLog, ctx: &str) {
    let idle = |a: &String| a.starts_with("bitmaps and numbers of used blocks");
    assert!(
        log.actions.iter().all(idle) && log.refused.is_empty() && log.lost.is_empty(),
        "{ctx}: {log:#?}"
    );
}

/// All that a check finds is the lost data.
pub(super) fn assert_only_lost(r: &Report, ctx: &str) {
    assert!(!r.problems.is_empty(), "{ctx}");
    for p in &r.problems {
        assert!(
            p.contains(": lost data, bytes "),
            "{ctx}: {:#?}",
            r.problems
        );
    }
}

fn say(list: &[String]) -> String {
    list.join("\n")
}

/// A leaf with mappings is lost. Reading them fails
/// after the salvage, a check names the file, the rest is as it was, and the
/// file can be written, cut off and deleted.
#[test]
fn salvage_marks_what_it_lost_of_a_file() {
    let mut v = vol(8192, 1024);
    let f = scattered(&mut v, "database", 300);
    let root = v.root().unwrap();
    let other = v.create(root, b"other", 0o644).unwrap();
    v.write_at(other, 0, b"fine").unwrap();
    clean(&mut v);
    let all = extent_leaves(&mut v, FIRST_SUBVOL, f.ino);
    for n in 0..=all.len() {
        // (The last round: every leaf that has only extents of the file.)
        let hit: Vec<_> = if n < all.len() {
            vec![all[n]]
        } else {
            all.clone()
        };
        let ctx = alloc::format!("leaf {n} of {}", all.len());
        let v = Volume::mount(v.store.dev.clone(), false, (3, 0)).unwrap();
        let blocks: Vec<u64> = hit.iter().map(|h| h.0).collect();
        let mut v = hurt(v, &blocks);
        let log = v.repair(SALVAGE).unwrap();
        assert!(say(&log.lost).contains("/database"), "{ctx}: {log:#?}");
        assert!(say(&log.lost).contains("reading them now fails"), "{ctx}");
        assert_only_lost(&log.after, &ctx);
        assert!(say(&log.after.notes).contains("/database"), "{ctx}");

        let mut v = Volume::mount(v.into_dev(), false, (6, 0)).unwrap();
        let bad = check_scattered(&mut v, FIRST_SUBVOL, f, 300, &ctx);
        for (_, a, z) in &hit {
            for b in (a.offset / BLOCK as u64..=z.offset / BLOCK as u64).step_by(2) {
                assert!(bad.contains(&b), "{ctx}: block {b} reads as zeros");
            }
        }
        if n < all.len() {
            // Not much more than was lost.
            let most = (hit[0].2.offset - hit[0].1.offset) / BLOCK as u64 + 3;
            assert!(bad.len() as u64 <= most, "{ctx}: {bad:?}");
        }
        let mut b = [0u8; 4];
        assert_eq!(v.read_at(other, 0, &mut b), Ok(4));
        assert_eq!(&b, b"fine");
        let s = v.snapshot(b"s", true).unwrap();
        let mut out = Vec::new();
        assert!(v.send(s, None, &SendOptions::new(), &mut out).is_err());
        v.delete_subvol(s).unwrap();
        v.reclaim(u64::MAX).unwrap();
        for opts in [RepairOptions::default(), SALVAGE] {
            let log = v.repair(opts).unwrap();
            assert_idle(&log, &ctx);
            assert_only_lost(&log.after, &ctx);
            let trust = RepairOptions {
                trust_data: true,
                ..opts
            };
            assert_only_lost(&v.repair(trust).unwrap().after, &ctx);
        }

        // Written again, a block is good. One written in part still fails.
        assert!(v.write_at(f, bad[0] * BLOCK as u64 + 5, b"x").is_err());
        for &b in &bad {
            let x = if b % 2 == 0 { byte(b / 2) } else { 0 };
            v.write_at(f, b * BLOCK as u64, &[x; BLOCK]).unwrap();
        }
        assert_eq!(
            check_scattered(&mut v, FIRST_SUBVOL, f, 300, &ctx),
            Vec::<u64>::new()
        );
        clean(&mut v);
    }
}

/// Deleting the file, or cutting it off before the lost part, takes what stands for
/// it away.
#[test]
fn what_stands_for_lost_data_goes_with_the_file() {
    for cut in [false, true] {
        let mut v = vol(8192, 1024);
        let empty = v.statfs().1;
        let f = scattered(&mut v, "database", 300);
        let (b, first, _) = extent_leaves(&mut v, FIRST_SUBVOL, f.ino)[1];
        let mut v = hurt(v, &[b]);
        v.repair(SALVAGE).unwrap();
        let root = v.root().unwrap();
        if cut {
            v.truncate(f, first.offset - BLOCK as u64).unwrap();
        } else {
            v.unlink(root, b"database").unwrap();
        }
        v.reclaim(u64::MAX).unwrap();
        clean(&mut v);
        if !cut {
            assert_eq!(v.statfs().1, empty);
        }
    }
}

/// A leaf that a snapshot shares is lost in both, and each says so. The
/// snapshot is not what it was, and gets a new identity.
#[test]
fn salvage_marks_what_it_lost_of_a_snapshot() {
    let mut v = vol(8192, 1024);
    let f = scattered(&mut v, "database", 300);
    let snap = v.snapshot(b"day1", true).unwrap();
    let uuid = v.subvol_item(snap).unwrap().uuid;
    let live = v.subvol_item(FIRST_SUBVOL).unwrap().uuid;
    let (b, first, _) = extent_leaves(&mut v, snap, f.ino)[0];
    let mut v = hurt(v, &[b]);
    let log = v.repair(SALVAGE).unwrap();
    assert_only_lost(&log.after, "snapshot");
    for id in [FIRST_SUBVOL, snap] {
        let bad = check_scattered(&mut v, id, f, 300, "snapshot");
        assert!(bad.contains(&(first.offset / BLOCK as u64)));
        let who = alloc::format!("subvolume {id})");
        assert!(say(&log.lost).contains(&who), "{log:#?}");
    }
    assert_ne!(v.subvol_item(snap).unwrap().uuid, uuid);
    assert_eq!(v.subvol_item(FIRST_SUBVOL).unwrap().uuid, live);
    let told = |a: &&String| a.contains("new identity") && a.contains("day1");
    assert_eq!(log.actions.iter().filter(told).count(), 1, "{log:#?}");
    let now = v.subvol_item(snap).unwrap().uuid;
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
    assert_eq!(v.subvol_item(snap).unwrap().uuid, now);
}

/// Compressed extents are longer than what they take on the disk.
#[test]
fn salvage_marks_lost_compressed_data() {
    let dev = MemoryDisk::new(16_384);
    let features = WITH_LZ4;
    let mut v = Volume::format_features(dev, UUID, HKEY, (1000, 0), 1024, features).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"log", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    const PART: usize = 8 * BLOCK;
    for i in 0..200u64 {
        // (Not in order, so that the extents stay apart.)
        let i = i * 77 % 200;
        v.write_at(f, i * PART as u64, &vec![byte(i); PART])
            .unwrap();
    }
    let i = v.getattr(f).unwrap();
    assert!(v.statfs().1 < i.blocks, "not compressed");
    let (b, first, last) = extent_leaves(&mut v, FIRST_SUBVOL, f.ino)[1];
    let mut v = hurt(v, &[b]);
    let log = v.repair(SALVAGE).unwrap();
    assert_only_lost(&log.after, "compressed");
    assert!(say(&log.lost).contains("/log"), "{log:#?}");
    let mut bad = 0;
    for i in 0..200u64 {
        let at = i * PART as u64;
        let mut buf = vec![0xee; PART];
        match v.read_at(f, at, &mut buf) {
            Ok(_) => assert!(buf.iter().all(|&x| x == byte(i)), "part {i}"),
            Err(_) => bad += 1,
        }
        let lost = (first.offset..=last.offset).contains(&at);
        assert!(!lost || v.read_at(f, at, &mut buf).is_err(), "part {i}");
    }
    assert!((1..200).contains(&bad), "{bad}");
    // (The inode counts what is mapped.)
    assert_eq!(v.getattr(f).unwrap().blocks, i.blocks - 8 * bad);
}

/// A small file has its data in the item itself.
#[test]
fn salvage_marks_a_small_file_without_its_data() {
    let dev = MemoryDisk::new(8192);
    let features = WITH_INLINE;
    let mut v = Volume::format_features(dev, UUID, HKEY, (1000, 0), 1024, features).unwrap();
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..200u64 {
        let name = alloc::format!("small-{i:03}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[byte(i)]).unwrap();
        files.push(f);
    }
    for i in 0..200usize {
        let i = i * 77 % 200;
        let data = vec![byte(i as u64); 700 + i * 7 % 90];
        v.write_at(files[i], 0, &data).unwrap();
    }
    // One that has nothing, and one that is all hole.
    v.create(root, b"empty", 0o644).unwrap();
    // Leaves that start between an inode and its data.
    let hit: Vec<_> = leaves(&mut v, FIRST_SUBVOL)
        .into_iter()
        .filter(|(_, a, _)| a.ty == T_EXTENT_DATA)
        .collect();
    assert!(!hit.is_empty());
    let blocks: Vec<u64> = hit.iter().map(|h| h.0).collect();
    let mut v = hurt(v, &blocks);
    let log = v.repair(SALVAGE).unwrap();
    assert_only_lost(&log.after, "inline");
    let (mut lost, mut gone) = (0, 0);
    for (i, f) in files.iter().enumerate() {
        let i = i as u64;
        let name = alloc::format!("small-{i:03}");
        let mut b = vec![0xee; 1000];
        match v.read_at(*f, 0, &mut b) {
            Ok(n) => {
                assert_eq!(n, 700 + i as usize * 7 % 90);
                assert!(b[..n].iter().all(|&x| x == byte(i)), "{name}");
                continue;
            }
            Err(NxfsError::Io) => lost += 1,
            Err(NxfsError::Stale) => gone += 1,
            Err(e) => panic!("{name}: {e:?}"),
        }
        assert!(say(&log.lost).contains(&name), "{name}: {log:#?}");
    }
    assert!((1..=hit.len()).contains(&lost), "{lost}");
    assert!(gone > 0);
}

/// A lost range that is far larger than the volume: all of it is marked.
#[test]
fn salvage_marks_a_lost_part_of_any_length() {
    let mut v = vol(16_384, 1024);
    let f = scattered(&mut v, "sparse", 300);
    v.truncate(f, 1 << 41).unwrap();
    let last = *extent_leaves(&mut v, FIRST_SUBVOL, f.ino).last().unwrap();
    // The last leaf of the tree: up to the end of the file.
    let mut v = hurt(v, &[last.0]);
    let log = v.repair(SALVAGE).unwrap();
    let lost = say(&log.lost);
    assert!(lost.contains("reading them now fails"), "{lost}");
    assert!(!lost.contains("ZEROS"), "{lost}");
    assert_only_lost(&log.after, "sparse");
    let mut b = [0u8; BLOCK];
    for at in [last.1.offset, (1 << 41) - BLOCK as u64] {
        assert_eq!(v.read_at(f, at, &mut b), Err(NxfsError::Io));
    }
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
}

/// A pool: lost data stays lost, whatever a scrub or a rebuild does, and is no new
/// damage for them.
#[test]
fn salvage_marks_lost_data_on_a_pool() {
    for (profile, n) in [
        (PROFILE_MIRROR2, 2),
        (PROFILE_MIRROR3, 3),
        (PROFILE_RAIDZ1, 3),
        (PROFILE_RAIDZ2, 4),
    ] {
        let ctx = alloc::format!("profile {profile}");
        let mut v = new_pool(n, profile);
        let f = scattered(&mut v, "database", 300);
        let (b, first, _) = extent_leaves(&mut v, FIRST_SUBVOL, f.ino)[1];
        // Every copy, and the parity.
        v.store.dev.write_block(b, &[0; BLOCK_SIZE]).unwrap();
        let mut v = mount(v.into_dev().into_devices(), false);
        let log = v.repair(SALVAGE).unwrap();
        assert!(say(&log.lost).contains("/database"), "{ctx}: {log:#?}");
        assert_only_lost(&log.after, &ctx);
        for _ in 0..2 {
            let bad = check_scattered(&mut v, FIRST_SUBVOL, f, 300, &ctx);
            assert!(bad.contains(&(first.offset / BLOCK as u64)), "{ctx}");
            let s = v.scrub().unwrap();
            // (What stands for it has no blocks: REPAIR 5.)
            assert_eq!((s.bad, s.unrecoverable), (0, 0), "{ctx}: {s:?}");
            for m in 0..n {
                let mut members = closed(v);
                members[m] = emptied(&members[m]);
                v = mount(members, false);
                assert_eq!(rebuild(&mut v).lost, 0, "{ctx}, member {m}");
                let bad = check_scattered(&mut v, FIRST_SUBVOL, f, 300, &ctx);
                assert!(
                    bad.contains(&(first.offset / BLOCK as u64)),
                    "{ctx}, member {m}"
                );
            }
        }
        let root = v.root().unwrap();
        v.unlink(root, b"database").unwrap();
        v.reclaim(u64::MAX).unwrap();
        let r = v.check();
        assert!(r.ok(), "{ctx}: {:#?}", r.problems);
        assert_eq!(bad_copies(&mut v), Vec::<String>::new(), "{ctx}");
    }
}

/// The power goes after so many writes.
#[derive(Clone)]
pub(super) struct Cut {
    pub(super) inner: MemoryDisk,
    pub(super) left: u64,
}

impl BlockDevice for Cut {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.left = self.left.checked_sub(1).ok_or(-5)?;
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

/// Whenever the power goes, the lost part never reads as zeros, not even when
/// the volume is used before the next repair, and that one ends the work.
#[test]
fn a_cut_while_lost_data_is_marked_does_no_harm() {
    let mut v = vol(8192, 1024);
    let f = scattered(&mut v, "database", 150);
    let snap = v.snapshot(b"snap", true).unwrap();
    let all = extent_leaves(&mut v, FIRST_SUBVOL, f.ino);
    let blocks: Vec<u64> = all.iter().map(|l| l.0).collect();
    let disk = hurt(v, &blocks).into_dev();
    // Small batches: the marks of one file take several commits.
    Volume::<MemoryDisk>::test_set_salvage_batch_items(16);
    let run = |left: u64| {
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.store.dev.left = left;
        let r = v.repair(SALVAGE);
        let used = left - v.store.dev.left;
        (v.into_dev().inner, r.ok(), used)
    };
    let check = |v: &mut Volume<MemoryDisk>, ctx: &str| {
        for id in [FIRST_SUBVOL, snap] {
            let bad = check_scattered(v, id, f, 150, ctx);
            for (_, a, z) in &all {
                for b in (a.offset / BLOCK as u64..=z.offset / BLOCK as u64).step_by(2) {
                    assert!(bad.contains(&b), "{ctx}: subvolume {id}, block {b}");
                }
            }
        }
    };
    let (_, whole, writes) = run(1 << 40);
    let whole = whole.unwrap();
    assert!(!told_ranges(&whole, FIRST_SUBVOL, f.ino).is_empty());
    let mut resumed = 0;
    let step = (writes / 120).max(1) | 1;
    let mut n = 0;
    while n < writes {
        let ctx = alloc::format!("cut after {n} of {writes} writes");
        let (d, ..) = run(n);
        let mut v = Volume::mount(d, false, (7, 0)).unwrap();
        check(&mut v, &ctx);
        // The trees that this run rebuilds.
        let mut left = vec![FIRST_SUBVOL, snap];
        left.retain(|&t| v.store.walk(t, &mut |_, _| Ok(())).is_err());
        if n % 2 == 0 {
            let root = v.root().unwrap();
            let mode = 0o700 + (n % 8) as u32;
            v.setattr(root, Some(mode), None, None, None, None).unwrap();
        }
        let log = v.repair(SALVAGE).unwrap();
        assert_only_lost(&log.after, &ctx);
        check(&mut v, &ctx);
        // All that they lost is told, not only what the first run left.
        for t in left {
            assert_eq!(
                told_ranges(&log, t, f.ino),
                told_ranges(&whole, t, f.ino),
                "{ctx}"
            );
            resumed += usize::from(n % 2 != 0);
        }
        assert_idle(&v.repair(SALVAGE).unwrap(), &ctx);
        n += step;
    }
    assert!(resumed > 20, "{resumed}");
    Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
}

/// The lost part of a file ends where the next mapping starts, which can be past the
/// damaged leaf. After a cut the marks there were taken for data of the file: the
/// next run told less than was lost.
#[test]
fn a_resumed_salvage_knows_its_marks_past_the_damage() {
    let mut v = vol(8192, 1024);
    let f = scattered(&mut v, "database", 300);
    let all = extent_leaves(&mut v, FIRST_SUBVOL, f.ino);
    // The second leaf is lost, and the third one starts with a hole.
    let start = all[2].1.offset;
    let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
    v.fallocate(f, punch, start, 16 * BLOCK as u64).unwrap();
    v.sync().unwrap();
    let now = extent_leaves(&mut v, FIRST_SUBVOL, f.ino);
    assert_eq!(now[1].1, all[1].1);
    assert_eq!(now[2].1.offset, start + 16 * BLOCK as u64);
    let lost = now[1];
    let mut v = hurt(v, &[lost.0]);
    // (The parent still says where that leaf began.)
    let keys = v.lost_keys(FIRST_SUBVOL).unwrap();
    assert_eq!(keys[0].1.unwrap().offset, start);
    let disk = v.into_dev();
    Volume::<MemoryDisk>::test_set_salvage_batch_items(8);
    let run = |disk: &MemoryDisk, left: u64| {
        let inner = disk.clone();
        let mut v = Volume::mount(
            Cut {
                inner,
                left: u64::MAX,
            },
            false,
            (6, 0),
        )
        .unwrap();
        v.store.dev.left = left;
        let r = v.repair(SALVAGE);
        let used = left - v.store.dev.left;
        (v.into_dev().inner, r.ok(), used)
    };
    let (_, whole, writes) = run(&disk, 1 << 40);
    let whole = told_ranges(&whole.unwrap(), FIRST_SUBVOL, f.ino);
    assert!(!whole.is_empty());
    let mut resumed = 0;
    for n in (0..writes).step_by((writes / 150).max(1) as usize) {
        let ctx = alloc::format!("cut after {n} of {writes} writes");
        let (d, ..) = run(&disk, n);
        let mut v = Volume::mount(d, false, (7, 0)).unwrap();
        if v.store.walk(FIRST_SUBVOL, &mut |_, _| Ok(())).is_err() {
            let log = v.repair(SALVAGE).unwrap();
            assert_eq!(told_ranges(&log, FIRST_SUBVOL, f.ino), whole, "{ctx}");
            resumed += 1;
        }
        for b in lost.1.offset / BLOCK as u64..=lost.2.offset / BLOCK as u64 {
            let mut buf = [0xee; BLOCK];
            let r = v.read_at_in(FIRST_SUBVOL, f, b * BLOCK as u64, &mut buf);
            assert!(
                matches!(r, Err(NxfsError::Io | NxfsError::Corrupted)),
                "{ctx}: block {b}: {r:?}"
            );
        }
    }
    assert!(resumed > 20, "{resumed}");
    Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
}

/// A receive was cut off, and what it had received is damaged. The repair stopped
/// there, before it had put anything else right.
#[test]
fn a_damaged_incomplete_receive_does_not_stop_a_repair() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; BLOCK]).unwrap();
    let g = scattered(&mut v, "database", 200);
    let part = v.snapshot(b"part", true).unwrap();
    super::crypt_store_tests::tamper(&mut v, |v| {
        v.edit_subvol(part, |sv| sv.flags = SUBVOL_RECEIVING)
            .unwrap();
        // A mapping that does not decode.
        let k = Key::new(g.ino, T_EXTENT_DATA, 20 * BLOCK as u64);
        assert!(v.store.get(part, &k).unwrap().is_some());
        v.store.insert(part, k, &[0xff; 5]).unwrap();
        // Something else to put right: the link count of a file.
        let mut i = v.inode(f.ino).unwrap();
        i.nlink = 3;
        v.store
            .insert(FIRST_SUBVOL, Key::new(f.ino, T_INODE, 0), &i.encode())
            .unwrap();
    });
    let options = MountOptions {
        defer_reclaim: true,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.into_dev(), false, (5, 0), &options).unwrap();
    v.repair(RepairOptions::default()).unwrap();
    assert_eq!(v.getattr(f).unwrap().nlink, 1);
    assert_eq!(v.read_at(f, 0, &mut [0; BLOCK]), Ok(BLOCK));
}

/// The byte ranges that `log` says are lost of inode `ino` in subvolume `tree`,
/// with what the line says about them.
fn told_ranges(log: &RepairLog, tree: u64, ino: u64) -> Vec<String> {
    let who = alloc::format!("(inode {ino}, subvolume {tree}): bytes ");
    let lines = log.lost.iter().filter_map(|l| l.split_once(&who));
    lines.map(|l| String::from(l.1)).collect()
}

/// Where a leaf with inodes is lost, their names are, too.
#[test]
fn salvage_tells_which_files_are_gone() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..120u64 {
        let name = alloc::format!("file-{i:03}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[byte(i); 300]).unwrap();
        files.push((name, f));
    }
    let (b, ..) = leaves(&mut v, FIRST_SUBVOL)
        .into_iter()
        .rfind(|(_, a, z)| a.objectid > ROOT_INO && z.objectid > a.objectid + 1)
        .unwrap();
    let mut v = hurt(v, &[b]);
    let log = v.repair(SALVAGE).unwrap();
    let mut gone = 0;
    for (name, f) in &files {
        let r = v.read_at(*f, 0, &mut [0u8; 300]);
        if r.is_ok() {
            continue;
        }
        gone += 1;
        assert!(say(&log.lost).contains(name.as_str()), "{name}: {log:#?}");
    }
    assert!(gone > 0);
}

/// A tree node: block, level, and the keys that its parent gives it.
fn all_nodes(v: &mut Volume<MemoryDisk>, tree: u64) -> Vec<u64> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, _| {
            out.push(b);
            Ok(())
        })
        .unwrap();
    out
}

/// The leaf of `tree` with the inode item of `ino`.
fn inode_leaf(v: &mut Volume<MemoryDisk>, tree: u64, ino: u64) -> u64 {
    let k = Key::new(ino, T_INODE, 0);
    let hit = leaves(v, tree)
        .into_iter()
        .find(|(_, a, z)| *a <= k && k <= *z);
    hit.unwrap().0
}

/// The inodes that the lines on subvolume `tree` give up for sure, and those
/// that may have been there: from "inode N", and from "may have held" lines with
/// "inodes A to B" or "inode A" parts.
fn told(log: &RepairLog, tree: u64) -> (Vec<u64>, Vec<(u64, u64)>) {
    let (mut sure, mut maybe) = (Vec::new(), Vec::new());
    let here = alloc::format!("subvolume {tree}");
    for l in log.lost.iter().filter(|l| l.contains(&here)) {
        if let Some((_, list)) = l.split_once("may have held inodes ") {
            for part in list.split(':').next().unwrap().split(", ") {
                let mut n = part.split(" to ").map(|x| x.parse::<u64>().unwrap());
                let a = n.next().unwrap();
                maybe.push((a, n.next().unwrap_or(a)));
            }
        } else if let Some((_, rest)) = l.split_once("gone: inode ") {
            let n = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap();
            sure.push(n.parse().unwrap());
        }
    }
    (sure, maybe)
}

/// The leaf with some files and everything that names them is lost:
/// their number, and what was left of their data, is told.
#[test]
fn salvage_tells_of_files_that_are_lost_with_their_names() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..4u8 {
        let name = alloc::format!("photo{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 5000]).unwrap();
        files.push(f.ino);
    }
    files.push(scattered(&mut v, "big", 300).ino);
    v.sync().unwrap();
    clean(&mut v);
    let leaf = inode_leaf(&mut v, FIRST_SUBVOL, ROOT_INO);
    let mut v = hurt(v, &[leaf]);
    // Before the salvage the damage is no secret, and a plain repair refuses.
    let r = v.check();
    assert!(say(&r.problems).contains("damaged node"), "{r:#?}");
    let used = v.statfs().1;
    let plain = v.repair(RepairOptions::default());
    assert_eq!(plain.err(), Some(NxfsError::Corrupted));
    assert_eq!(v.statfs().1, used);

    let log = v.repair(SALVAGE).unwrap();
    let (mut sure, maybe) = told(&log, FIRST_SUBVOL);
    sure.sort();
    assert_eq!(sure, files, "{log:#?}");
    assert!(maybe.is_empty(), "{log:#?}");
    for ino in &files {
        assert!(v.getattr_ino(*ino).is_err());
    }
    // The root directory is a new one.
    assert!(say(&log.lost).contains("root directory"), "{log:#?}");
    clean(&mut v);
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
    let mut v = Volume::mount(v.into_dev(), false, (9, 0)).unwrap();
    assert_idle(&v.repair(SALVAGE).unwrap(), "after a mount");
}

/// Files without data leave no trace: the numbers that were given out and may
/// have been there are told, and no others. A file whose deletion was pending is
/// not missed.
#[test]
fn salvage_says_what_it_cannot_know() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    for i in 0..5 {
        let name = alloc::format!("empty{i}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    // (So many extents that the next file has its inode in another leaf.)
    let dying = scattered(&mut v, "dying", 300);
    v.open(dying).unwrap();
    v.unlink(root, b"dying").unwrap();
    let big = scattered(&mut v, "big", 300);
    let leaf = inode_leaf(&mut v, FIRST_SUBVOL, ROOT_INO);
    // (Not reclaimed at the mount: the leaf is damaged.)
    let mut v = hurt(v, &[leaf]);
    let log = v.repair(SALVAGE).unwrap();
    let (sure, maybe) = told(&log, FIRST_SUBVOL);
    // (Its mark was in the leaf that is lost, so nobody knows any more that it was
    // deleted.)
    assert_eq!(sure, [dying.ino], "{log:#?}");
    // (Most of this one is in other leaves, with its inode and its name.)
    assert!(v.getattr(big).is_ok());
    assert_eq!(maybe, [(257, 261)], "{log:#?}");
    clean(&mut v);
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
}

/// Every node of a tree with directories, deleted files and a snapshot, one after
/// the other: what a salvage loses is told, and nothing is made up. Doubt is
/// said only where names can have been lost.
#[test]
fn salvage_accounts_for_every_inode() {
    let (mut unnamed, mut doubts, mut quiet) = (0, 0, 0);
    for layout in 0..3u64 {
        let mut v = vol(16_384, 1024);
        let root = v.root().unwrap();
        let mut dirs = vec![root];
        let mut files = Vec::new();
        for i in 0..180u64 {
            // Long names in some, so that nodes have few items.
            let long = "x".repeat((layout * 60 * (i % 3)) as usize);
            let name = alloc::format!("n{i:03}{long}").into_bytes();
            let dir = dirs[(i * 7 % dirs.len() as u64) as usize];
            if i % 12 == 5 {
                dirs.push(v.mkdir(dir, &name, 0o755).unwrap());
                continue;
            }
            let f = v.create(dir, &name, 0o644).unwrap();
            if i % 4 != 0 {
                v.write_at(f, 0, &vec![byte(i); 3000 * (i % 5 + 1) as usize])
                    .unwrap();
            }
            files.push((dir, name));
        }
        for (dir, name) in files.iter().skip(3).step_by(5) {
            v.unlink(*dir, name).unwrap();
        }
        let snap = v.snapshot(b"snap", true).unwrap();
        for (dir, name) in files.iter().skip(4).step_by(10) {
            v.unlink(*dir, name).unwrap();
        }
        clean(&mut v);
        let next = v.subvol_item(FIRST_SUBVOL).unwrap().next_ino;
        let trees = [FIRST_SUBVOL, snap];
        let inodes = |v: &mut Volume<MemoryDisk>, t: u64| -> Vec<u64> {
            let all = v.store.range(t, Key::MIN, Key::MAX, usize::MAX).unwrap();
            let of = all.iter().filter(|(k, _)| k.ty == T_INODE);
            of.map(|(k, _)| k.objectid).collect()
        };
        let before = trees.map(|t| inodes(&mut v, t));
        let tops = trees.map(|t| v.store.root_of(t).unwrap().block);
        let mut nodes = all_nodes(&mut v, FIRST_SUBVOL);
        nodes.extend(all_nodes(&mut v, snap));
        nodes.sort();
        nodes.dedup();
        nodes.retain(|b| !tops.contains(b));
        for b in nodes {
            let ctx = alloc::format!("layout {layout}, node {b}");
            let clone = Volume::mount(v.store.dev.clone(), true, (3, 0)).unwrap();
            let mut w = hurt(clone, &[b]);
            let log = w.repair(SALVAGE).unwrap();
            for (t, before) in trees.iter().zip(&before) {
                let after = inodes(&mut w, *t);
                let (sure, maybe) = told(&log, *t);
                let root_new = say(&log.lost).contains("root directory");
                for ino in before.iter().filter(|i| !after.contains(i)) {
                    let known = sure.contains(ino);
                    let maybe = maybe.iter().any(|m| (m.0..=m.1).contains(ino));
                    assert!(known || maybe, "{ctx}: inode {ino} of {t}: {log:#?}");
                    assert!(!(known && maybe), "{ctx}: inode {ino} told twice");
                    unnamed += usize::from(known);
                }
                for ino in &sure {
                    assert!(before.contains(ino), "{ctx}: {ino} never was: {log:#?}");
                    assert!(!after.contains(ino), "{ctx}: {ino} is there: {log:#?}");
                }
                for m in &maybe {
                    assert!(m.0 > ROOT_INO && m.1 < next && m.0 <= m.1, "{ctx}: {m:?}");
                    let there = |i: &u64| (m.0..=m.1).contains(i);
                    assert!(!after.iter().any(there), "{ctx}: {m:?}: {log:#?}");
                    // A directory lost entries: its own node, or the root's.
                    doubts += 1;
                }
                let gone = before.iter().any(|i| !after.contains(i));
                if !gone && !root_new {
                    assert!(sure.is_empty(), "{ctx}: {log:#?}");
                    quiet += usize::from(maybe.is_empty());
                }
            }
            assert_idle_or_lost(&w.repair(SALVAGE).unwrap(), &ctx);
        }
    }
    assert!(
        unnamed > 100 && doubts > 0 && quiet > 0,
        "{unnamed} {doubts} {quiet}"
    );
}

/// Nothing to do any more; the marks of lost data may be there.
fn assert_idle_or_lost(log: &RepairLog, ctx: &str) {
    assert_idle(log, ctx);
    for p in &log.after.problems {
        assert!(p.contains(": lost data, bytes "), "{ctx}: {log:#?}");
    }
}

/// Items of an inode that is missing, in a tree without damage: a plain repair
/// leaves them and says so, `--salvage` removes them, and says which file they
/// belonged to.
#[test]
fn a_plain_repair_tells_of_inodes_that_are_missing() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"letter", 0o644).unwrap();
    v.write_at(f, 0, &[1; 9000]).unwrap();
    v.store.begin().unwrap();
    let k = Key::new(f.ino, T_INODE, 0);
    assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
    v.store.commit((1, 0)).unwrap();
    for _ in 0..2 {
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.lost.is_empty() && !log.after.ok(), "{log:#?}");
        assert!(say(&log.refused).contains("letter"), "{log:#?}");
    }
    let log = v.repair(SALVAGE).unwrap();
    assert_eq!(told(&log, FIRST_SUBVOL).0, [f.ino], "{log:#?}");
    assert!(say(&log.lost).contains("letter"), "{log:#?}");
    clean(&mut v);
    assert_idle(&v.repair(RepairOptions::default()).unwrap(), "second");
}

/// A damaged leaf of the root tree, with whole subvolumes in it: nothing is
/// dropped, and it is no secret.
#[test]
fn damage_in_the_root_tree_loses_no_subvolume_in_silence() {
    let mut v = vol(16_384, 1024);
    let root = v.root().unwrap();
    v.create(root, b"f", 0o644).unwrap();
    for i in 0..60 {
        let name = alloc::format!("snapshot-{i:03}-{}", "y".repeat(150));
        v.snapshot(name.as_bytes(), true).unwrap();
    }
    let all = all_nodes(&mut v, ROOT_TREE);
    assert!(all.len() > 2);
    for b in all {
        let mut dev = v.store.dev.clone();
        dev.write_block(b, &[0; BLOCK]).unwrap();
        // (Without the newest commit a mount falls back, or fails.)
        let Ok(mut w) = Volume::mount(dev, false, (5, 0)) else {
            continue;
        };
        assert!(!w.check().ok(), "node {b}");
        let generation = w.store.generation();
        match w.repair(SALVAGE) {
            Err(_) => {}
            Ok(log) => {
                assert!(!log.refused.is_empty(), "node {b}: {log:#?}");
                assert!(!log.after.ok(), "node {b}: {log:#?}");
            }
        }
        assert_eq!(w.store.generation(), generation, "node {b}");
    }
}

/// A leaf with only extents of one file held no inode and no name: nothing but
/// that file is told.
#[test]
fn salvage_raises_no_false_alarm_for_a_leaf_with_extents() {
    let mut v = vol(8192, 1024);
    let f = scattered(&mut v, "database", 300);
    let root = v.root().unwrap();
    for i in 0..5 {
        let name = alloc::format!("empty{i}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    v.unlink(root, b"empty2").unwrap();
    clean(&mut v);
    let one = extent_leaves(&mut v, FIRST_SUBVOL, f.ino)[0].0;
    let log = hurt(v, &[one]).repair(SALVAGE).unwrap();
    assert_eq!(log.lost.len(), 1, "{log:#?}");
    assert!(log.lost[0].starts_with("/database (inode "), "{log:#?}");
}

/// The power is cut after the rebuilt tree took the place of the old one: the
/// next repair still says that data has no owner any more.
#[test]
fn a_cut_after_the_salvage_leaves_a_trace_of_lost_files() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"photo", 0o644).unwrap();
    v.write_at(f, 0, &[7; 5000]).unwrap();
    scattered(&mut v, "big", 300);
    clean(&mut v);
    let leaf = inode_leaf(&mut v, FIRST_SUBVOL, ROOT_INO);
    let mut v = hurt(v, &[leaf]);
    v.test_salvage_one(FIRST_SUBVOL).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, (9, 0)).unwrap();
    let log = v.repair(RepairOptions {
        raise_refcounts: true,
        ..SALVAGE
    });
    let log = log.unwrap();
    let who = alloc::format!("inode {} of subvolume 256", f.ino);
    assert!(say(&log.lost).contains(&who), "{log:#?}");
    clean(&mut v);
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
}

/// `n` files whose long names need a leaf for every few of them, and then one
/// file that takes all the space that is left.
fn full_of_names(blocks: usize, n: usize) -> Volume<MemoryDisk> {
    let mut v = vol(blocks, 1024);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 64,
    })
    .unwrap();
    let root = v.root().unwrap();
    for i in 0..n {
        v.create(root, long_name(i).as_bytes(), 0o644).unwrap();
    }
    v.set_durability(Durability::PerCall).unwrap();
    let f = v.create(root, b"filler", 0o644).unwrap();
    let mut at = 0;
    for len in [64, 8, 1] {
        while v
            .write_at(f, at * BLOCK as u64, &vec![7; len * BLOCK])
            .is_ok()
        {
            at += len as u64;
        }
    }
    clean(&mut v);
    v
}

fn long_name(i: usize) -> String {
    alloc::format!("{i:04}{}", "x".repeat(236))
}

/// A leaf in the middle of the names.
fn middle_leaf(v: &mut Volume<MemoryDisk>) -> u64 {
    let mut all = leaves(v, FIRST_SUBVOL);
    all.retain(|(_, a, z)| (a.objectid, a.ty) == (ROOT_INO, T_DIR_INDEX) && a.ty == z.ty);
    all[all.len() / 2].0
}

/// A volume without the space for the copy. The salvage leaves it as it
/// was: files can be deleted, also after a new mount, and the space that they
/// give back is enough for the next salvage.
#[test]
fn a_salvage_without_space_leaves_a_usable_volume() {
    let mut v = full_of_names(4096, 2800);
    let hit = middle_leaf(&mut v);
    let v = hurt(v, &[hit]);
    let disk = v.into_dev();
    for again in [false, true] {
        let ctx = alloc::format!("new mount: {again}");
        let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
        let before = v.statfs();
        for _ in 0..3 {
            assert_eq!(v.repair(SALVAGE).err(), Some(NxfsError::NoSpace), "{ctx}");
        }
        // (The space trees can have a few nodes more.)
        let used = v.statfs().1;
        assert!(used < before.1 + 16, "{ctx}: {used} of {before:?}");
        assert!(!v.store.has_new_tree(FIRST_SUBVOL).unwrap(), "{ctx}");
        if again {
            v = Volume::mount(v.into_dev(), false, (6, 0)).unwrap();
        }
        let root = v.root().unwrap();
        v.unlink(root, b"filler").expect(&ctx);
        v.reclaim(u64::MAX).unwrap();
        let used = v.statfs().1;
        assert!(used < before.1 - 500, "{ctx}: {used} of {before:?}");
        let log = v.repair(SALVAGE).expect(&ctx);
        assert!(log.after.ok(), "{ctx}: {:#?}", log.after.problems);
        assert_idle(&v.repair(SALVAGE).unwrap(), &ctx);
        v.create(root, b"new", 0o644).expect(&ctx);
    }
}

/// The power goes while a salvage finds that there is no space, or takes its
/// copy away again: files can still be deleted, and the next salvage works.
#[test]
fn a_cut_in_a_salvage_without_space_leaves_a_usable_volume() {
    let mut v = full_of_names(4096, 2800);
    let hit = middle_leaf(&mut v);
    let disk = hurt(v, &[hit]).into_dev();
    let run = |left: u64| {
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.store.dev.left = left;
        let _ = v.repair(SALVAGE);
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used)
    };
    let (_, writes) = run(1 << 40);
    for n in 0..24 {
        let ctx = alloc::format!("cut {n} of 24 in {writes} writes");
        let (d, _) = run(writes * n / 24);
        let mut v = Volume::mount(d, false, (7, 0)).unwrap();
        // (One that goes on ends the same way.)
        if n % 2 == 0 {
            assert_eq!(v.repair(SALVAGE).err(), Some(NxfsError::NoSpace), "{ctx}");
        }
        let root = v.root().unwrap();
        v.unlink(root, b"filler").expect(&ctx);
        v.reclaim(u64::MAX).unwrap();
        // (A copy that was cut off holds its references until it is dropped.)
        let log = match v.repair(SALVAGE) {
            Err(NxfsError::NoSpace) => v.repair(SALVAGE).expect(&ctx),
            r => r.expect(&ctx),
        };
        assert!(log.after.ok(), "{ctx}: {:#?}", log.after.problems);
        assert_idle(&v.repair(SALVAGE).unwrap(), &ctx);
    }
}

/// A full volume with snapshots, and the power goes: at no moment an extent has more
/// references than its count says, and the salvage ends or changes nothing.
#[test]
fn no_count_is_too_low_while_a_full_volume_is_salvaged() {
    // Runs that found no room before the first write, in the middle, and enough.
    let mut ends = [0; 3];
    for (snapshots, spare) in [(0, 0), (0, 60), (0, 300), (1, 700), (3, 100)] {
        let mut v = full_of_names(6000, 400);
        let root = v.root().unwrap();
        // Room for the snapshots, which is used up again.
        let filler = v.lookup(root, b"filler").unwrap();
        let size = v.getattr(filler).unwrap().size;
        v.truncate(filler, size - 1200 * BLOCK as u64).unwrap();
        let mut ids = Vec::new();
        for i in 0..snapshots {
            let name = alloc::format!("s{i}");
            ids.push(v.snapshot(name.as_bytes(), i % 2 == 0).unwrap());
            // (Not all nodes are shared.)
            let f = v.lookup(root, long_name(100 * i).as_bytes()).unwrap();
            v.setattr(f, Some(0o600), None, None, None, None).unwrap();
        }
        super::space_tests::down_to_the_floor(&mut v, filler);
        // (Every second block there is a hole.)
        let size = v.getattr(filler).unwrap().size;
        v.truncate(filler, size - 2 * spare * BLOCK as u64).unwrap();
        v.sync().unwrap();
        clean(&mut v);
        let hit = middle_leaf(&mut v);
        let disk = hurt(v, &[hit]).into_dev();
        let run = |left: u64| {
            let dev = Cut {
                inner: disk.clone(),
                left: u64::MAX,
            };
            let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
            v.store.dev.left = left;
            let r = v.repair(SALVAGE);
            let used = left - v.store.dev.left;
            (v.into_dev().inner, r, used)
        };
        let (d, whole, writes) = run(1 << 40);
        let ctx = alloc::format!("{snapshots} snapshots, {spare} blocks, {writes} writes");
        let room = whole.is_ok();
        assert!(room || whole.as_ref().err() == Some(&NxfsError::NoSpace));
        ends[usize::from(writes > 0) + usize::from(room)] += 1;
        let mut v = Volume::mount(d, false, (7, 0)).unwrap();
        assert_eq!(v.test_low_counts(), 0, "{ctx}");
        let mut n = 0;
        while n < writes {
            let ctx = alloc::format!("{ctx}, cut after {n}");
            let (d, ..) = run(n);
            let mut v = Volume::mount(d, false, (7, 0)).unwrap();
            assert_eq!(v.test_low_counts(), 0, "{ctx}");
            assert_eq!(v.in_use_but_free().unwrap(), [], "{ctx}");
            let r = v.repair(SALVAGE);
            if !room {
                assert_eq!(r.err(), Some(NxfsError::NoSpace), "{ctx}");
                assert_eq!(v.test_low_counts(), 0, "{ctx}");
                for &id in &ids {
                    v.delete_subvol(id).expect(&ctx);
                }
                let root = v.root().unwrap();
                v.unlink(root, b"filler").expect(&ctx);
                v.sync().expect(&ctx);
                v.reclaim(u64::MAX).expect(&ctx);
                let r = v.repair(SALVAGE);
                assert!(r.expect(&ctx).after.ok(), "{ctx}");
            } else {
                assert!(r.expect(&ctx).after.ok(), "{ctx}");
            }
            assert_idle(&v.repair(SALVAGE).unwrap(), &ctx);
            n += (writes / 14).max(1) | 1;
        }
    }
    assert!(ends.iter().all(|&n| n > 0), "{ends:?}");
}

/// A full volume, but a small tree: the copy may use a part of the reserve.
#[test]
fn a_salvage_works_on_a_full_volume() {
    let mut v = full_of_names(40_000, 120);
    let hit = middle_leaf(&mut v);
    let mut v = hurt(v, &[hit]);
    let log = v.repair(SALVAGE).unwrap();
    assert!(log.after.ok(), "{:#?}", log.after.problems);
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
    let root = v.root().unwrap();
    v.unlink(root, b"filler").unwrap();
    v.create(root, b"new", 0o644).unwrap();
}

/// The lost range of a sparse file is far larger than the volume. What stands
/// for it takes no room that is needed to delete files.
#[test]
fn a_huge_lost_range_does_not_fill_the_volume() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let other = v.create(root, b"other", 0o644).unwrap();
    v.write_at(other, 0, &[1; 4 * BLOCK]).unwrap();
    let f = scattered(&mut v, "sparse", 300);
    v.truncate(f, 1 << 42).unwrap();
    let last = *extent_leaves(&mut v, FIRST_SUBVOL, f.ino).last().unwrap();
    let mut v = hurt(v, &[last.0]);
    let log = v.repair(SALVAGE).unwrap();
    assert_only_lost(&log.after, "sparse");
    assert!(!say(&log.lost).contains("ZEROS"), "{log:#?}");
    let mut b = [0u8; BLOCK];
    assert!(v.read_at(f, last.1.offset, &mut b).is_err());
    let mut v = Volume::mount(v.into_dev(), false, (6, 0)).unwrap();
    v.unlink(root, b"other").unwrap();
    v.unlink(root, b"sparse").unwrap();
    v.reclaim(u64::MAX).unwrap();
    clean(&mut v);
    assert_idle(&v.repair(SALVAGE).unwrap(), "second");
    let new = v.create(root, b"new", 0o644).unwrap();
    v.write_at(new, 0, &[1; 100 * BLOCK]).unwrap();
}

/// The inode of the root directory is lost: nobody but root can look into the
/// new one, as the old one may have been private, and the user is told.
#[test]
fn a_new_root_directory_is_private() {
    let mut v = vol(8192, 1024);
    scattered(&mut v, "database", 300);
    // (So that no older commit has the same tree with other nodes.)
    for i in 0..6 {
        v.snapshot(alloc::format!("s{i}").as_bytes(), true).unwrap();
    }
    let first = inode_leaf(&mut v, FIRST_SUBVOL, ROOT_INO);
    let mut v = hurt(v, &[first]);
    let log = v.repair(SALVAGE).unwrap();
    assert!(say(&log.lost).contains("mode 0700"), "{log:#?}");
    let root = v.root().unwrap();
    assert_eq!(v.getattr(root).unwrap().mode & 0o7777, 0o700);
}

/// The power goes in the middle of a salvage, and the user makes room by deleting
/// a file that the unfinished copy has. The next salvage gives its space back.
#[test]
fn an_outdated_salvage_copy_does_not_keep_the_space() {
    for cut in [0, 1, 6, 24] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"filler", 0o644).unwrap();
        let dir = v.mkdir(root, b"names", 0o755).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 64,
        })
        .unwrap();
        for i in 0..2800 {
            v.create(dir, long_name(i).as_bytes(), 0o644).unwrap();
        }
        v.set_durability(Durability::PerCall).unwrap();
        let mut at = 0;
        for len in [64, 8, 1] {
            while v
                .write_at(f, at * BLOCK as u64, &vec![7; len * BLOCK])
                .is_ok()
            {
                at += len as u64;
            }
        }
        clean(&mut v);
        let mut all = leaves(&mut v, FIRST_SUBVOL);
        all.retain(|(_, a, z)| (a.objectid, a.ty) == (dir.ino, T_DIR_INDEX) && a.ty == z.ty);
        let hit = all[all.len() / 2].0;
        let mut v = hurt(v, &[hit]);
        for _ in 0..cut {
            Volume::<MemoryDisk>::test_stop_salvage_after_batch(true);
            let r = v.repair(SALVAGE);
            Volume::<MemoryDisk>::test_stop_salvage_after_batch(false);
            assert!(r.is_err());
            v = Volume::mount(v.into_dev(), false, (6, 0)).unwrap();
        }
        v.unlink(root, b"filler").unwrap();
        v.reclaim(u64::MAX).unwrap();
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "cut {cut}: {:#?}", log.after.problems);
        assert!(!v.store.has_new_tree(FIRST_SUBVOL).unwrap());
        let mut v = Volume::mount(v.into_dev(), false, (7, 0)).unwrap();
        clean(&mut v);
        let used = v.statfs().1;
        assert!(used < 4096 - at, "cut {cut}: {used} blocks in use");
    }
}
