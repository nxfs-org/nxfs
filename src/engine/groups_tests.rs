// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Bitmaps and the group tree (SPACE 2, FORMAT 7.3): damage closes a group and
//! costs nothing that a file has, repair and scrub bring it back, and the odd
//! places (a short last piece, RAID-Z) keep their numbers.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool::Pool;
use super::pool_test_help::*;
use crate::storage::{BlockDevice, MemoryDisk, crc32c};

type Vol = Volume<MemoryDisk>;

const G: u32 = 1024;
const T: (u64, u32) = (5, 0);

/// Files of 20 blocks with data in every group of a volume.
fn filled(v: &mut Vol) -> Vec<InodeRef> {
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..150u32 {
        let name = alloc::format!("f{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &vec![i as u8; 20 * BLOCK]).unwrap();
        files.push(f);
    }
    clean(v);
    files
}

fn assert_content(v: &mut Vol, files: &[InodeRef], from: usize) {
    for (i, f) in files.iter().enumerate().skip(from) {
        let mut b = vec![0; 20 * BLOCK];
        assert_eq!(v.read_at(*f, 0, &mut b), Ok(b.len()));
        assert!(b.iter().all(|&x| x == i as u8), "file {i}");
    }
}

/// First blocks of the data of `f`, one per extent.
fn blocks<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Vec<(u64, u64)> {
    let (lo, hi) = (
        Key::new(f.ino, T_EXTENT_DATA, 0),
        Key::new(f.ino, T_EXTENT_DATA + 1, 0),
    );
    let maps = v.store.range(SV, lo, hi, usize::MAX).unwrap();
    let maps = maps.iter().map(|(_, b)| FileExtent::decode(b).unwrap());
    maps.map(|e| (e.disk_start, e.disk_len)).collect()
}

/// The bitmap block that counts for the group at `start`.
fn bitmap<D: BlockDevice>(v: &mut Volume<D>, start: u64) -> u64 {
    let len = u64::from(G);
    v.store.valid_bitmaps(start, start + len).unwrap()[0].0
}

fn used_of(v: &mut Vol, start: u64) -> u64 {
    let all = v.store.test_counts();
    all.iter().find(|g| g.0 == start).unwrap().2
}

/// A group whose bitmap is lost, or shows another number of blocks than the
/// item, gives no block. Its files can be read and deleted, and the numbers of
/// used blocks stay right.
#[test]
fn a_damaged_group_gives_nothing_and_takes_everything_back() {
    let g = u64::from(G);
    for lost in [true, false] {
        let mut v = vol(8192, G);
        let files = filled(&mut v);
        let start = 2 * g;
        // The files with data there.
        let inside = |v: &mut Vol, f| blocks(v, f).iter().any(|x| x.0 / g == 2);
        let there: Vec<_> = files
            .iter()
            .copied()
            .filter(|&f| inside(&mut v, f))
            .collect();
        assert!(there.len() > 20, "{}", there.len());
        let at = bitmap(&mut v, start);
        let mut dev = if lost {
            v.into_dev()
        } else {
            let n = used_of(&mut v, start);
            v.store.test_count(&[(start, n - 3)]).unwrap();
            v.into_dev()
        };
        if lost {
            dev.write_block(at, &[0x33; BLOCK]).unwrap();
        }
        let mut v = Volume::mount(dev, false, T).unwrap();
        assert!(!v.check().ok());
        assert_content(&mut v, &files, 0);
        let was = used_of(&mut v, start);
        let total = v.store.used_blocks();
        // Freed: the numbers go down.
        let root = v.root().unwrap();
        for (i, f) in files.iter().enumerate() {
            if there[..10].contains(f) {
                v.unlink(root, alloc::format!("f{i}").as_bytes()).unwrap();
            }
        }
        v.reclaim(u64::MAX).unwrap();
        v.sync().unwrap();
        assert!(used_of(&mut v, start) + 100 < was, "lost {lost}");
        assert!(v.store.used_blocks() + 190 < total);
        // Filled to the end: nothing lands in the group.
        let mut new = Vec::new();
        for i in 0..4000u32 {
            let name = alloc::format!("n{i}");
            let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
                break;
            };
            if v.write_at(f, 0, &[0xee; 4 * BLOCK]).is_err() {
                break;
            }
            new.push(f);
        }
        assert!(new.len() > 400, "{}", new.len());
        for &f in &new {
            assert!(
                !inside(&mut v, f),
                "lost {lost}: a closed group gave a block"
            );
        }
        // Again after a mount.
        let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
        let root = v.root().unwrap();
        for i in 0..40 {
            v.unlink(root, alloc::format!("n{i}").as_bytes()).unwrap();
        }
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
        clean(&mut v);
        // And now the group is as good as the others.
        let mut back = false;
        for i in 0..400u32 {
            let name = alloc::format!("m{i}");
            let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
                break;
            };
            if v.write_at(f, 0, &[0xdd; 4 * BLOCK]).is_err() {
                break;
            }
            back |= inside(&mut v, f);
        }
        assert!(back, "lost {lost}");
        clean(&mut v);
        for (i, f) in files.iter().enumerate() {
            if !there[..10].contains(f) {
                let mut b = vec![0; 20 * BLOCK];
                assert_eq!(v.read_at(*f, 0, &mut b), Ok(b.len()));
                assert!(b.iter().all(|&x| x == i as u8), "file {i}");
            }
        }
    }
}

/// Blocks in use whose bits say that they are free: deleting the file works,
/// counts them once, and closes the group.
#[test]
fn blocks_that_were_shown_as_free_are_freed_once() {
    let mut v = vol(8192, G);
    let files = filled(&mut v);
    let wrong: Vec<_> = blocks(&mut v, files[60]);
    v.store.test_mark(&wrong, false).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
    let root = v.root().unwrap();
    let used = v.store.used_blocks();
    v.unlink(root, b"f60").unwrap();
    v.reclaim(u64::MAX).unwrap();
    v.sync().unwrap();
    // (Nodes come and go.)
    assert!(v.store.used_blocks().abs_diff(used) < 10);
    let sum: u64 = v.store.test_counts().iter().map(|g| g.2).sum();
    assert_eq!(sum, v.store.used_blocks());
    for i in 0..20u32 {
        let name = alloc::format!("n{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[1; 9 * BLOCK]).unwrap();
        let group = wrong[0].0 / u64::from(G);
        assert!(
            blocks(&mut v, f)
                .iter()
                .all(|x| x.0 / u64::from(G) != group)
        );
    }
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_content(&mut v, &files[..60], 0);
    clean(&mut v);
}

/// A commit writes the copy that does not count, and leaves the bitmap of the
/// commit before it whole.
#[test]
fn the_two_copies_of_a_bitmap_take_turns() {
    let mut v = vol(4096, G);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut last: Option<(u64, u32)> = None;
    for i in 0..6u8 {
        v.write_at(f, u64::from(i) * 9000, &[i; 9000]).unwrap();
        v.sync().unwrap();
        // (All of it is in the first group.)
        let now = v.store.valid_bitmaps(0, u64::from(G)).unwrap();
        assert_eq!(now.len(), 1);
        let (at, crc) = now[0];
        let read = |v: &mut Vol, at| {
            let mut b = [0u8; BLOCK];
            v.store.dev.read_block(at, &mut b).unwrap();
            crc32c(&b)
        };
        assert_eq!(read(&mut v, at), crc);
        if let Some((old, old_crc)) = last {
            assert_eq!(at.abs_diff(old), 1, "the other copy");
            assert_eq!(read(&mut v, old), old_crc, "the old one is whole");
        }
        last = Some((at, crc));
    }
}

/// A last piece that is too short for a group gives no space, whatever its
/// length: every volume can be filled, checked and mounted again.
#[test]
fn volumes_of_every_length_near_a_group() {
    let g = G as usize;
    let least = g / 4;
    let tail = TAIL_BLOCKS as usize;
    let mut groups = Vec::new();
    for more in [
        0,
        1,
        tail,
        tail + 1,
        tail + least - 1,
        tail + least,
        tail + least + 1,
        g - 1,
    ] {
        let mut v = vol(3 * g + more, G);
        groups.push(v.store.block_groups().unwrap().len());
        let root = v.root().unwrap();
        for i in 0..5000u32 {
            let name = alloc::format!("f{i}");
            let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
                break;
            };
            if v.write_at(f, 0, &[7; 9 * BLOCK]).is_err() {
                break;
            }
        }
        let (total, used) = (v.store.capacity(), v.store.used_blocks());
        assert!(used * 100 > total * 85, "{more}: {used} of {total}");
        let mut v = Volume::mount(v.into_dev(), false, T).unwrap();
        clean(&mut v);
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
        let last = v.store.free_runs().unwrap().last().copied();
        let end = FIRST_DATA_BLOCK + v.store.capacity();
        assert!(last.is_none_or(|(s, l)| s + l <= end));
    }
    assert_eq!(groups, [3, 3, 3, 3, 3, 4, 4, 4]);
}

fn fill_pool(v: &mut Volume<Pool<MemoryDisk>>) -> Vec<(InodeRef, u8)> {
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..60u8 {
        let f = v.create(root, &[b'p', b'A' + i], 0o644).unwrap();
        v.write_at(f, 0, &vec![i; 30 * BLOCK + 9]).unwrap();
        files.push((f, i));
    }
    v.sync().unwrap();
    clean(v);
    files
}

fn assert_pool(v: &mut Volume<Pool<MemoryDisk>>, files: &[(InodeRef, u8)]) {
    for &(f, i) in files {
        let mut b = vec![0; 30 * BLOCK + 9];
        assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()));
        assert!(b.iter().all(|&x| x == i), "file {i}");
    }
}

/// Bitmaps have the copies of the metadata: scrub finds a bad one and writes it
/// again, and a member that is replaced gets them too.
#[test]
fn scrub_and_replacement_carry_the_bitmaps() {
    for (n, profile) in [
        (3, PROFILE_MIRROR2),
        (3, PROFILE_RAIDZ1),
        (5, PROFILE_RAIDZ2),
    ] {
        let mut v = new_pool(n, profile);
        let files = fill_pool(&mut v);
        let maps = v.store.valid_bitmaps(0, u64::MAX).unwrap();
        assert!(maps.len() >= 2, "{profile}");
        for &(at, _) in &maps {
            assert!(v.store.dev.rz_pos(at).is_none(), "{at} lies in RAID-Z");
        }
        // One copy of each is damaged.
        for &(at, _) in &maps {
            let pool = &mut v.store.dev;
            let (m, block) = (0..n)
                .find_map(|m| Some((m, pool.place_on(m, at)?)))
                .unwrap();
            let dev = pool.members[m].dev.as_mut().unwrap();
            dev.write_block(block, &[0x33; BLOCK]).unwrap();
        }
        let r = v.scrub().unwrap();
        assert_eq!((r.bad, r.healed), (maps.len() as u64, maps.len() as u64));
        assert_eq!(r.unrecoverable, 0);
        assert_eq!(v.scrub().unwrap().bad, 0, "{profile}");
        // A member that starts with nothing, and then only the others and it.
        let mut members = closed(v);
        members[1] = emptied(&members[1]);
        v = mount(members, false);
        assert_eq!(rebuild(&mut v).lost, 0, "{profile}");
        sound(&mut v, "rebuilt");
        let mut v = mount_degraded(without(&closed(v), 0));
        assert!(!v.is_read_only());
        clean(&mut v);
        assert_pool(&mut v, &files);
        let root = v.root().unwrap();
        let f = v.create(root, b"more", 0o644).unwrap();
        v.write_at(f, 0, &[1; 50 * BLOCK]).unwrap();
        clean(&mut v);
    }
}

/// Every commit cut off after each of its writes: the volume is one of the two
/// states, and clean.
#[test]
fn a_commit_cut_off_at_any_write_leaves_whole_bitmaps() {
    let mut v = vol(4096, G);
    let root = v.root().unwrap();
    for i in 0..20u8 {
        let f = v.create(root, &[b'a' + i], 0o644).unwrap();
        v.write_at(f, 0, &[i; 6 * BLOCK]).unwrap();
    }
    v.sync().unwrap();
    let before = v.into_dev();
    let mut cut = 0;
    loop {
        let dev = Cut {
            inner: before.clone(),
            left: usize::MAX,
        };
        let mut v = Volume::mount(dev, false, T).unwrap();
        v.store.dev.left = cut;
        let root = v.root().unwrap();
        let done = v.unlink(root, b"c").is_ok()
            && v.create(root, b"new", 0o644)
                .and_then(|f| v.write_at(f, 0, &[9; 11 * BLOCK]))
                .is_ok()
            && v.sync().is_ok();
        let mut v = Volume::mount(v.into_dev().inner, false, T).unwrap();
        clean(&mut v);
        if done {
            break;
        }
        cut += 1;
        assert!(cut < 500);
    }
    assert!(cut > 10, "{cut}");
}

/// A device on which nothing is written any more after `left` writes.
struct Cut {
    inner: MemoryDisk,
    left: usize,
}

impl BlockDevice for Cut {
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        self.left = self.left.checked_sub(1).ok_or(-5)?;
        self.inner.write_block(b, buf)
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.inner.flush()
    }
}
