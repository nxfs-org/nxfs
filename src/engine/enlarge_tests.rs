// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Making a volume larger (FORMAT 3.3): the numbers around the ends of groups, full
//! volumes, power cuts at each write, bad places, and what stays at the old ends. (Random
//! histories: `space_model_tests`.)

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use super::crypt_store_tests::node_key;
use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use super::mount_slot_tests::{CutDisk, Disk, load, save};
use super::space_model::Watched;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const T: (u64, u32) = (7, 0);
const G: u32 = 256;

/// A device with `room` blocks, and on it a volume of `n` blocks that has the files `f0`,
/// `f1` and `f2`.
fn smaller_volume(n: u64, room: u64) -> MemoryDisk {
    let d = MemoryDisk::new(n as usize);
    let mut v = Volume::format_with(d, UUID, HKEY, T, G).unwrap();
    for i in 0..3 {
        save(&mut v, &format!("f{i}"), &[i + 1; 9000]);
        v.sync().unwrap();
    }
    let mut d = v.unmount().unwrap();
    d.resize(room).unwrap();
    d
}

fn mount<D: BlockDevice>(d: D) -> Volume<D> {
    let v = Volume::mount(d, false, T).unwrap();
    assert_eq!(v.why_read_only(), None);
    v
}

fn total<D: BlockDevice>(v: &Volume<D>) -> u64 {
    v.store.committed.total_blocks
}

fn assert_files<D: BlockDevice>(v: &mut Volume<D>) {
    for i in 0..3 {
        let want = [i + 1; 9000].to_vec();
        assert_eq!(load(v, &format!("f{i}"), 9000), Ok(want), "f{i}");
    }
}

fn read<D: BlockDevice>(d: &D, b: u64) -> [u8; BLOCK] {
    let mut buf = [0; BLOCK];
    d.read_block(b, &mut buf).unwrap();
    buf
}

fn is_empty<D: BlockDevice>(d: &D, old_end: u64) -> bool {
    (old_end - 17..old_end).all(|b| read(d, b) == [0; BLOCK])
}

/// Every step from a size to another one near the end of a group: the tail of the volume
/// lies before it, across it or behind it, and the last piece has a group or not. The model
/// looks at each commit.
#[test]
fn each_size_near_the_end_of_a_group_fits_the_model() {
    let g = u64::from(G);
    let near = |k: u64| {
        let more = [0, 1, 5, 16, 17, 18, 40, 63, 64, 80, 81, 82, 150];
        more.into_iter().map(move |i| k * g + i)
    };
    let mut tried = 0;
    for old in near(4) {
        let first = smaller_volume(old, old);
        for new in near(4).chain(near(5)).filter(|new| *new >= old + 17) {
            let mut dev = Watched::over(first.clone(), G, node_key(3));
            dev.look_now();
            let mut v = mount(dev);
            v.grow(new)
                .unwrap_or_else(|e| panic!("{old} to {new}: {e:?}"));
            assert_eq!(total(&v), new);
            assert!(is_empty(&v.store.dev, old), "{old} to {new}");
            assert_eq!(v.store.free_runs().unwrap(), v.store.dev.free_runs());
            clean(&mut v);
            // Once more, over the end of the next group.
            let last = new + g + 3;
            v.grow(last)
                .unwrap_or_else(|e| panic!("{old}, {new}, {last}: {e:?}"));
            save(&mut v, "more", &[9; 90_000]);
            v.sync().unwrap();
            clean(&mut v);
            let mut v = mount(v.unmount().unwrap());
            assert_eq!(total(&v), last);
            assert_files(&mut v);
            assert_eq!(load(&mut v, "more", 90_000), Ok(vec![9; 90_000]));
            clean(&mut v);
            tried += 1;
        }
    }
    assert!(tried > 100, "{tried}");
}

/// A volume without a free block becomes larger, and its new blocks can be used at once.
/// If there are too few for the commit itself, nothing has changed.
#[test]
fn a_full_volume_grows() {
    let full = || {
        let d = smaller_volume(1100, 1100);
        let mut dev = Watched::over(d, G, node_key(3));
        dev.look_now();
        let mut v = mount(dev);
        let root = v.root().unwrap();
        let f = v.create(root, b"big", 0o644).unwrap();
        let mut at = 0;
        loop {
            match v.write_at(f, at, &[5; BLOCK]) {
                Ok(n) => at += n as u64,
                Err(e) => break assert_eq!(e, NxfsError::NoSpace),
            }
        }
        v.sync().unwrap();
        (v, f, at)
    };
    for more in [17, 18, 30, 100, 156, 600] {
        let (mut v, f, at) = full();
        match v.grow(1100 + more) {
            Ok(()) => assert_eq!(total(&v), 1100 + more),
            Err(e) => {
                assert!(e == NxfsError::NoSpace && more < 100, "{more}: {e:?}");
                assert_eq!(total(&v), 1100);
            }
        }
        clean(&mut v);
        if more >= 100 {
            let blocks = more - 60;
            let data = vec![6; blocks as usize * BLOCK];
            assert_eq!(v.write_at(f, at, &data), Ok(data.len()), "{more}");
        }
        let root = v.root().unwrap();
        v.unlink(root, b"big").unwrap();
        v.sync().unwrap();
        let mut v = mount(v.into_dev());
        assert_files(&mut v);
        clean(&mut v);
    }
}

/// The power goes after each write and each flush of a growth, and then after each one of
/// the mount that follows. The volume has one of the two sizes, the new one if the call has
/// returned, and nothing is lost. After a whole mount the old end is empty.
#[test]
fn a_growth_that_is_cut_off_anywhere_is_done_or_not() {
    let (old, new) = (1100, 1500);
    let disk = CutDisk::over(smaller_volume(old, new));
    let mut sizes = BTreeSet::new();
    let mut steps = 0;
    for arrived in [false, true] {
        for cut in 0.. {
            let d = disk.fork();
            let mut v = mount(d.clone());
            save(&mut v, "last", b"data");
            v.sync().unwrap();
            d.left.set(Some(cut));
            let done = v.grow(new).is_ok();
            // (The volume is dropped, not closed.)
            drop(v);
            d.restart(arrived);
            steps += 1;
            for second in (0..60).step_by(if done { 7 } else { 3 }) {
                let d = d.fork();
                d.left.set(Some(second));
                if let Ok(mut v) = Volume::mount(d.clone(), false, T) {
                    save_or_not(&mut v);
                }
                d.restart(arrived);
                let mut v = mount(d.clone());
                let ctx = format!("{arrived}, cuts at {cut} and {second}");
                assert!([old, new].contains(&total(&v)), "{ctx}");
                assert!(!done || total(&v) == new, "{ctx}: the growth is lost");
                sizes.insert((done, total(&v)));
                assert_files(&mut v);
                assert_eq!(load(&mut v, "last", 4), Ok(b"data".to_vec()), "{ctx}");
                clean(&mut v);
                if total(&v) == new {
                    assert!(is_empty(&d, old), "{ctx}");
                } else {
                    v.grow(new).unwrap();
                }
                save(&mut v, "after", &[7; 50_000]);
                v.sync().unwrap();
                clean(&mut v);
            }
            if done {
                break;
            }
        }
    }
    assert_eq!(
        Vec::from_iter(sizes),
        [(false, old), (false, new), (true, new)]
    );
    assert!(steps > 40, "{steps}");
}

fn save_or_not<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let _ = v.create(root, b"second", 0o644);
    let _ = v.sync();
}

/// After a growth was reported, any one place of the rings can go bad, and the volume is
/// found with its new size, or it is only read (`docs/v1/model/grow_slots.py`).
#[test]
fn one_bad_place_does_not_undo_a_growth() {
    let (old, new) = (1100, 1500);
    for more in 0..3 {
        let mut v = mount(smaller_volume(old, new));
        v.grow(new).unwrap();
        for i in 0..more {
            save(&mut v, &format!("m{i}"), b"data");
            v.sync().unwrap();
        }
        let newest = v.store.generation();
        let good = v.into_dev();
        for place in 0..RING_SLOTS {
            for at in slot_blocks(new, place) {
                let mut d = good.clone();
                d.write_block(at, &[0x5a; BLOCK]).unwrap();
                let v = Volume::mount(d, true, T).unwrap();
                assert_eq!((total(&v), v.store.generation()), (new, newest), "{at}");
                let d = Disk::over(good.clone());
                d.faults.borrow_mut().bad.insert(at);
                let v = Volume::mount(d, true, T).unwrap();
                assert_eq!((total(&v), v.store.generation()), (new, newest), "{at}");
            }
        }
    }
}

/// The old end is not used any more: that a place there cannot be read hides no commit.
#[test]
fn a_bad_place_at_an_old_end_says_nothing() {
    let (old, new) = (1100, 1500);
    let mut v = mount(smaller_volume(old, new));
    v.grow(new).unwrap();
    let next = (v.store.generation() + 1) % RING_SLOTS;
    let good = v.into_dev();
    let [a, b] = slot_blocks(new, next);
    for (places, hidden) in [([a, slot_blocks(old, next)[1]], false), ([a, b], true)] {
        let d = Disk::over(good.clone());
        d.faults.borrow_mut().bad.extend(places);
        let v = Volume::mount(d, true, T).unwrap();
        let unread = matches!(v.why_read_only(), Some(WhyReadOnly::NewestUnread(_)));
        assert_eq!(unread, hidden, "{places:?}");
    }
}

/// The new end takes no write: nothing has changed, and the volume can be used.
#[test]
fn a_new_end_that_cannot_be_written_leaves_the_volume_as_it_is() {
    let (old, new) = (1100, 1500);
    for b in [new - 17, new - 16, new - 1] {
        let d = Disk::over(smaller_volume(old, new));
        let mut v = mount(d.clone());
        d.faults.borrow_mut().broken.insert(b);
        assert_eq!(v.grow(new), Err(NxfsError::Io), "{b}");
        assert_eq!(total(&v), old);
        save(&mut v, "more", b"data");
        v.sync().unwrap();
        clean(&mut v);
        // (There is a good end before it.)
        v.grow(new - 40).unwrap();
        clean(&mut v);
        drop(v);
        let mut v = mount(d);
        assert_eq!(total(&v), new - 40);
        assert_files(&mut v);
        assert_eq!(load(&mut v, "more", 4), Ok(b"data".to_vec()));
    }
}

/// What cannot be done, and changes nothing.
#[test]
fn a_size_that_cannot_be_is_refused() {
    let mut v = mount(smaller_volume(1100, 1500));
    let before = v.store.generation();
    // (Smaller, too little, more than there can be.)
    for blocks in [0, 1024, 1099, 1101, 1116, MAX_TOTAL_BLOCKS + 1, u64::MAX] {
        assert_eq!(v.grow(blocks), Err(NxfsError::Invalid), "{blocks}");
    }
    assert_eq!(v.grow(1100), Ok(()));
    assert_eq!(v.store.generation(), before);
    let mut r = Volume::mount(v.into_dev(), true, T).unwrap();
    assert_eq!(r.grow(1500), Err(NxfsError::ReadOnly));
    // A device that cannot become larger.
    let mut v = mount(Disk::over(smaller_volume(1100, 1500)));
    assert_eq!(v.grow(1600), Err(NxfsError::Invalid));
    v.grow(1500).unwrap();
}

/// The slot has room for 32 old sizes.
#[test]
fn a_volume_grows_32_times() {
    let mut v = mount(smaller_volume(1100, 1100));
    for i in 1..=32 {
        let r = v.grow(1100 + 40 * i);
        assert_eq!(r, Ok(()), "{i}");
        assert_eq!(v.store.old_runs(0, u64::MAX).count(), i as usize, "{i}");
    }
    clean(&mut v);
    let size = total(&v);
    assert_eq!(v.grow(size + 500), Err(NxfsError::Invalid));
    let now = v.store.dev.total_blocks();
    assert_eq!(now, size, "the device was made larger");
    let mut v = mount(v.unmount().unwrap());
    let used: u64 = v.store.old_runs(0, size).map(|(s, e)| e - s).sum();
    assert_eq!(used, 32 * 17);
    assert_files(&mut v);
    clean(&mut v);
}

/// So many old ends lie side by side that a new, short group has no place for its bitmaps.
/// That size is refused, and nothing has changed; a larger one is fine.
#[test]
fn a_new_group_full_of_old_ends_is_refused() {
    let mut v = mount(smaller_volume(1100, 1100));
    let refused = (1..=32).find(|_| {
        let size = total(&v);
        let r = v.grow(size + 17);
        assert!(r == Ok(()) || (r, total(&v)) == (Err(NxfsError::Invalid), size));
        r.is_err()
    });
    assert!(refused.is_some());
    clean(&mut v);
    save(&mut v, "more", b"data");
    let size = total(&v) + 60;
    v.grow(size).unwrap();
    let mut v = mount(v.unmount().unwrap());
    assert_eq!(total(&v), size);
    assert_files(&mut v);
    assert_eq!(load(&mut v, "more", 4), Ok(b"data".to_vec()));
    clean(&mut v);
}

/// The bitmap of a group shows the old end as free, and the numbers fit that. No block is
/// taken from this group, the check finds it, and a repair puts it right.
#[test]
fn an_old_end_that_is_shown_as_free_is_not_used() {
    let (old, new) = (1100, 1500);
    let mut v = mount(smaller_volume(old, new));
    v.grow(new).unwrap();
    v.store.test_mark(&[(old - 17, 17)], false).unwrap();
    let mut v = mount(v.into_dev());
    assert!(!v.check().ok());
    let start = old - old % u64::from(G);
    assert_eq!(v.store.closed_groups().unwrap(), [(start, G.into())]);
    save(&mut v, "more", &[8; 300_000]);
    v.sync().unwrap();
    assert!(is_empty(&v.store.dev, old));
    v.repair(RepairOptions::default()).unwrap();
    clean(&mut v);
    assert_eq!(v.store.closed_groups().unwrap(), []);
    let end = v.store.old_runs(0, new).next().unwrap();
    assert_eq!(end, (old - 17, old));
    let free = v.store.free_runs().unwrap();
    assert!(free.iter().all(|&(s, l)| s + l <= end.0 || end.1 <= s));
}

/// An old slot at an old end is no commit, whatever it says; the check speaks of it, and
/// the next mount that may write clears the place.
#[test]
fn what_stands_at_an_old_end_goes() {
    let (old, new) = (1100, 1500);
    let small = smaller_volume(old, new);
    let mut v = mount(small.clone());
    v.grow(new).unwrap();
    let mut d = v.unmount().unwrap();
    for b in old - 17..old {
        d.write_block(b, &read(&small, b)).unwrap();
    }
    let mut v = Volume::mount(d.clone(), true, T).unwrap();
    assert_eq!(total(&v), new);
    let r = v.check();
    assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
    assert!(
        r.problems[0].starts_with("old end at block 1100"),
        "{:?}",
        r.problems
    );
    let mut v = mount(d);
    assert!(is_empty(&v.store.dev, old));
    clean(&mut v);
    assert_files(&mut v);
}

/// Ring A is lost after a growth: the volume is found at the end of its device, and a
/// repair makes it whole.
#[test]
fn a_grown_volume_without_its_first_ring_is_repaired() {
    let (old, new) = (1100, 1500);
    let mut v = mount(smaller_volume(old, new));
    v.grow(new).unwrap();
    save(&mut v, "more", b"data");
    let mut d = v.unmount().unwrap();
    for place in 0..RING_SLOTS {
        d.write_block(slot_blocks(new, place)[0], &[0; BLOCK])
            .unwrap();
    }
    let mut v = Volume::mount(d, false, T).unwrap();
    assert!(v.is_read_only());
    assert_eq!(total(&v), new);
    v.repair(RepairOptions::default()).unwrap();
    let mut v = mount(v.unmount().unwrap());
    assert_eq!(total(&v), new);
    assert_files(&mut v);
    assert_eq!(load(&mut v, "more", 4), Ok(b"data".to_vec()));
    clean(&mut v);
}
