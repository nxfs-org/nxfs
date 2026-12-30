// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The new tree of a salvage that did not come to its end (REPAIR 4): the item
//! SALVAGE, the power cut at each write, and what is done to the volume before the
//! next salvage.

use alloc::string::String;
use alloc::vec::Vec;
use std::cell::RefCell;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::repair_lost_tests::{
    Cut, assert_idle, assert_only_lost, extent_leaves, hurt, leaves, scattered,
};
use super::store::{new_tree_id, new_tree_key};
use crate::error::NxfsError;
use crate::format::items::root::SalvageRef;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

std::thread_local! {
    static TOLD: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn note(line: &str) {
    TOLD.with(|t| t.borrow_mut().push(line.into()));
}

fn take_told() -> Vec<String> {
    TOLD.with(core::cell::RefCell::take)
}

fn commit<T>(v: &mut Vol, f: impl FnOnce(&mut Vol) -> T) -> T {
    v.store.begin().unwrap();
    let r = f(v);
    v.store.commit((1, 0)).unwrap();
    r
}

struct Sample {
    disk: MemoryDisk,
    big: InodeRef,
    /// Three blocks that are allocated, and not written.
    room: InodeRef,
    keep: InodeRef,
    /// Files whose inode is lost.
    gone: Vec<String>,
}

/// A volume whose default subvolume has lost a leaf with extents and one with inodes.
fn sample() -> Sample {
    sample_with(|_| {})
}

/// The same, with files that `more` makes before the others.
fn sample_with(more: impl FnOnce(&mut Vol)) -> Sample {
    let mut v = vol(8192, 1024);
    more(&mut v);
    let root = v.root().unwrap();
    let room = v.create(root, b"room", 0o644).unwrap();
    v.fallocate(room, 0, 0, 3 * BLOCK as u64).unwrap();
    let keep = v.create(root, b"keep", 0o644).unwrap();
    v.write_at(keep, 0, &[9; 3 * BLOCK]).unwrap();
    let big = scattered(&mut v, "big", 300);
    let name = |i: u64| alloc::format!("small{i:02}");
    let small: Vec<InodeRef> = (0..60)
        .map(|i| {
            let f = v.create(root, name(i).as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[i as u8; 100]).unwrap();
            f
        })
        .collect();
    clean(&mut v);
    let extents = extent_leaves(&mut v, FIRST_SUBVOL, big.ino)[1].0;
    let mut all = leaves(&mut v, FIRST_SUBVOL);
    all.retain(|(_, a, z)| a.objectid > small[10].ino && z.objectid < u64::MAX);
    let (inodes, a, z) = all[0];
    let hit = |f: &InodeRef| {
        let k = Key::new(f.ino, T_INODE, 0);
        a <= k && k <= z
    };
    let gone = (0..60).filter(|&i| hit(&small[i as usize]));
    let gone: Vec<String> = gone.map(name).collect();
    assert!(gone.len() > 2 && gone.len() < 40);
    Sample {
        disk: hurt(v, &[extents, inodes]).into_dev(),
        big,
        room,
        keep,
        gone,
    }
}

fn mount(disk: &MemoryDisk) -> Vol {
    Volume::mount(disk.clone(), false, (6, 0)).unwrap()
}

/// One batch is copied, then the power goes.
fn begun(disk: &MemoryDisk) -> Vol {
    let mut v = mount(disk);
    Volume::<MemoryDisk>::test_set_salvage_batch_items(100);
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(true);
    assert_eq!(v.repair(SALVAGE).err(), Some(NxfsError::Io));
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(false);
    Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
    let v = mount(&v.into_dev());
    assert!(v.store.has_new_tree(FIRST_SUBVOL).unwrap());
    v
}

/// What a salvage of the sample says.
fn whole_report(s: &Sample) -> Vec<String> {
    let mut lost = mount(&s.disk).repair(SALVAGE).unwrap().lost;
    for name in &s.gone {
        assert!(lost.iter().any(|l| l.contains(name)), "{name}: {lost:#?}");
    }
    assert!(lost.iter().any(|l| l.starts_with("/big (inode")));
    lost.sort();
    lost
}

/// Salvage, and look at everything that is left.
fn assert_ends_well(v: Vol, s: &Sample, ctx: &str) -> (Vol, RepairLog) {
    let mut v = v;
    let log = v.repair(SALVAGE).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
    assert_only_lost(&log.after, ctx);
    assert!(log.after.pending.is_empty(), "{ctx}: {log:#?}");
    assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
    assert!(v.store.new_trees().unwrap().is_empty(), "{ctx}");
    let ids: Vec<u64> = v.subvol_ids().unwrap().iter().map(|t| t.0).collect();
    assert_eq!(ids, [FIRST_SUBVOL], "{ctx}: the old tree has not gone");
    assert_idle(&v.repair(SALVAGE).unwrap(), ctx);
    let mut v = mount(&v.unmount().unwrap());
    let root = v.root().unwrap();
    for name in &s.gone {
        let r = v.lookup(root, name.as_bytes());
        assert_eq!(r.err(), Some(NxfsError::NotFound), "{ctx}: {name}");
    }
    (v, log)
}

/// Wherever the power goes, the volume is the damaged one or the salvaged one, and
/// everything that is lost was told: by this salvage or by the next one.
#[test]
fn a_cut_at_any_write_of_a_salvage_loses_no_report() {
    let s = sample();
    let whole = whole_report(&s);
    let run = |left: u64| {
        let dev = Cut {
            inner: s.disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.set_tell_lost(Some(note));
        v.store.dev.left = left;
        Volume::<MemoryDisk>::test_set_salvage_batch_items(100);
        let _ = v.repair(SALVAGE);
        Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used)
    };
    let (_, writes) = run(1 << 40);
    take_told();
    let step = if cfg!(debug_assertions) { 7 } else { 1 };
    let mut seen = [0; 3];
    for n in (0..=writes).step_by(step) {
        let ctx = alloc::format!("cut after {n} of {writes} writes");
        let (d, _) = run(n);
        let mut told = take_told();
        told.sort();
        let mut v = mount(&d);
        let before = v.check();
        let begun = v.store.has_new_tree(FIRST_SUBVOL).unwrap();
        let done = v.store.walk(FIRST_SUBVOL, &mut |_, _| Ok(())).is_ok();
        seen[usize::from(begun) + 2 * usize::from(done)] += 1;
        assert!(!(begun && done), "{ctx}: both");
        assert!(v.in_use_but_free().unwrap_or_default().is_empty(), "{ctx}");
        if begun {
            let told = |l: &String| l.contains("a salvage of subvolume 256 is not finished");
            assert!(before.pending.iter().any(told), "{ctx}: {before:#?}");
        }
        if done {
            assert_eq!(told, whole, "{ctx}: gone without a word");
        }
        let (mut v, log) = assert_ends_well(v, &s, &ctx);
        let mut lost = log.lost;
        lost.sort();
        if done {
            // (That their data is freed only now can be said once more.)
            lost.retain(|l| !l.contains("nothing refers to them any more"));
            assert!(lost.is_empty(), "{ctx}: {lost:#?}");
        } else {
            assert_eq!(lost, whole, "{ctx}");
        }
        assert_eq!(v.getattr(s.big).unwrap().size, 599 * BLOCK as u64, "{ctx}");
        let mut b = [0; 3 * BLOCK];
        assert_eq!(v.read_at(s.keep, 0, &mut b).unwrap(), b.len(), "{ctx}");
        assert_eq!(b, [9; 3 * BLOCK], "{ctx}");
    }
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
}

/// The volume is used before the next salvage: what was written, also into the
/// blocks that both trees have as allocated ones, is there after it, and what was
/// deleted does not come back.
#[test]
fn a_volume_can_be_used_before_the_salvage_goes_on() {
    let s = sample();
    let mut v = begun(&s.disk);
    let root = v.root().unwrap();
    v.write_at(s.room, BLOCK as u64, &[4; BLOCK]).unwrap();
    v.unlink(root, b"keep").unwrap();
    let new = v.create(root, b"new", 0o600).unwrap();
    v.write_at(new, 0, &[5; 5000]).unwrap();
    v.reclaim(u64::MAX).unwrap();
    let used = v.statfs().1;
    let (mut v, log) = assert_ends_well(mount(&v.into_dev()), &s, "used");
    let told = |l: &String| l.contains("it is out of date");
    assert!(log.actions.iter().any(told), "{log:#?}");
    let mut b = [1; 3 * BLOCK];
    assert_eq!(v.read_at(s.room, 0, &mut b).unwrap(), b.len());
    let want = |i: usize| if i / BLOCK == 1 { 4 } else { 0 };
    assert!(b.iter().enumerate().all(|(i, &x)| x == want(i)));
    let mut b = [0; 5000];
    assert_eq!(v.read_at(new, 0, &mut b).unwrap(), 5000);
    assert_eq!(b, [5; 5000]);
    assert_eq!(v.lookup(root, b"keep").err(), Some(NxfsError::NotFound));
    // (What `keep` had was held by the copy.)
    assert!(v.statfs().1 < used, "{} of {used}", v.statfs().1);
}

/// While the new tree has a reference to them too, files are written into preallocated
/// space, also those with two names and those that share it with a clone. Then some of
/// them are deleted, and new files take the space that is free. No block may be given
/// away that the old tree, the new tree or a clone still has.
#[test]
fn files_in_preallocated_space_are_deleted_before_the_salvage_goes_on() {
    const B: u64 = BLOCK as u64;
    let s = sample_with(|v| {
        let root = v.root().unwrap();
        let f = v.create(root, b"hard0", 0o644).unwrap();
        v.fallocate(f, 0, 0, 40 * B).unwrap();
        v.link(f, root, b"hard1").unwrap();
        let f = v.create(root, b"clone0", 0o644).unwrap();
        v.write_at(f, 0, &[7; 3 * BLOCK]).unwrap();
        v.fallocate(f, 0, 3 * B, 37 * B).unwrap();
        let g = v.create(root, b"clone1", 0o644).unwrap();
        v.clone_range(f, 0, g, 0, 40 * B).unwrap();
    });
    // The byte of each block.
    let bytes = |v: &mut Vol, name: &str, n: usize| -> Vec<u8> {
        let root = v.root().unwrap();
        let f = v.lookup(root, name.as_bytes()).unwrap();
        let mut b = alloc::vec![0xff; n * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut b), Ok(b.len()), "{name}");
        let same = |c: &[u8]| c.iter().all(|x| *x == c[0]);
        assert!(b.chunks(BLOCK).all(same), "{name}");
        b.chunks(BLOCK).map(|c| c[0]).collect()
    };
    let step = if cfg!(debug_assertions) { 3 } else { 1 };
    for case in (0..32).step_by(step) {
        let mut v = begun(&s.disk);
        let root = v.root().unwrap();
        let mut want =
            [("hard0", 0), ("hard1", 0), ("clone0", 7), ("clone1", 7)].map(|(name, first)| {
                let mut b = [0; 40];
                b[..3].fill(first);
                (name, b)
            });
        for round in 0..=case / 16 {
            for (i, n) in [(0, 0), (1, 1), (2, 2), (3, 3), (2, 3)] {
                let f = v.lookup(root, want[i].0.as_bytes()).unwrap();
                let (at, x) = (10 + 7 * n + round, (100 + 10 * round + n) as u8);
                v.write_at(f, at as u64 * B, &[x; 2 * BLOCK]).unwrap();
                want[i].1[at..at + 2].fill(x);
                if i < 2 {
                    want[1 - i].1 = want[i].1;
                }
            }
            v.write_at(s.room, B, &[4; BLOCK]).unwrap();
            if round == 0 && case >= 16 {
                v = begun(&v.into_dev());
            }
        }
        let ctx = alloc::format!("case {case}");
        let mut left = Vec::new();
        for (i, (name, bytes)) in want.iter().enumerate() {
            if case >> i & 1 != 0 {
                v.unlink(root, name.as_bytes()).unwrap();
            } else {
                left.push((*name, *bytes));
            }
        }
        if case % 2 == 0 {
            v.unlink(root, b"room").unwrap();
        }
        v.reclaim(u64::MAX).unwrap();
        // Enough to go round all free blocks once.
        let mut new = Vec::new();
        for i in 0..80 {
            let name = alloc::format!("new{i}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            if v.write_at(f, 0, &[0x55; 60 * BLOCK]) == Ok(60 * BLOCK) {
                new.push(name);
            }
        }
        assert!(new.len() > 60, "{ctx}: {}", new.len());
        let v = mount(&v.into_dev());
        let (mut v, _) = assert_ends_well(v, &s, &ctx);
        for (name, want) in left {
            assert_eq!(bytes(&mut v, name, 40), want, "{ctx}: {name}");
        }
        for name in new {
            assert_eq!(bytes(&mut v, &name, 60), [0x55; 60], "{ctx}: {name}");
        }
        assert_eq!(bytes(&mut v, "keep", 3), [9; 3], "{ctx}");
        assert!(v.in_use_but_free().unwrap().is_empty(), "{ctx}");
    }
}

/// The item SALVAGE is damaged, or a node that it leads to: the salvage begins again.
#[test]
fn a_damaged_new_tree_is_made_again() {
    let s = sample();
    let whole = whole_report(&s);
    for (what, n) in [("item", 0), ("pointer", 0), ("node", 0), ("node", 1)] {
        let ctx = alloc::format!("{what} {n}");
        let mut v = begun(&s.disk);
        let key = new_tree_key(FIRST_SUBVOL);
        let mut item = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
        assert_eq!(item.len(), SalvageRef::LEN);
        let v = match what {
            "node" => {
                let new = leaves(&mut v, new_tree_id(FIRST_SUBVOL));
                assert!(new.len() > 1);
                let mut v = hurt(v, &[new[n * (new.len() - 1)].0]);
                let r = v.check();
                let told = |l: &String| l.contains("the new tree");
                assert!(r.pending.iter().any(told), "{ctx}: {r:#?}");
                v
            }
            _ => {
                match what {
                    "item" => item.truncate(30),
                    // To a block that no volume has.
                    _ => item[..8].copy_from_slice(&(u64::MAX - 9).to_le_bytes()),
                }
                commit(&mut v, |v| v.store.insert(ROOT_TREE, key, &item).unwrap());
                mount(&v.into_dev())
            }
        };
        let (_, log) = assert_ends_well(v, &s, &ctx);
        let mut lost = log.lost;
        lost.sort();
        assert_eq!(lost, whole, "{ctx}");
    }
}

/// The new tree was being taken away when the power went: nobody goes on with it.
#[test]
fn a_new_tree_that_was_given_up_is_not_used() {
    let s = sample();
    let mut v = begun(&s.disk);
    commit(&mut v, |v| {
        v.store.give_up_new_tree(FIRST_SUBVOL).unwrap();
        // Half of its items have gone, among them all of `keep`.
        let tree = new_tree_id(FIRST_SUBVOL);
        while let Some((k, val)) = v.store.seek_le(tree, &Key::MAX).unwrap() {
            if k.objectid < s.keep.ino {
                break;
            }
            v.store.delete(tree, &k).unwrap();
            for m in leaf_data_refs(&k, &val).unwrap() {
                v.store.drop_mapping(&m).unwrap();
            }
        }
    });
    let (mut v, log) = assert_ends_well(mount(&v.into_dev()), &s, "");
    let mut lost = log.lost;
    lost.sort();
    assert_eq!(lost, whole_report(&s));
    let mut b = [0; 3 * BLOCK];
    assert_eq!(v.read_at(s.keep, 0, &mut b).unwrap(), b.len());
}

/// The damage is gone (the user deleted what had it, or the drive came back): a plain
/// repair takes the new tree away.
#[test]
fn a_plain_repair_takes_a_new_tree_away_that_nobody_needs() {
    let s = sample();
    let mut good = begun(&s.disk).into_dev();
    // (The blocks are as before the damage.)
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[3; 9000]).unwrap();
    clean(&mut v);
    let used = v.statfs().1;
    commit(&mut v, |v| {
        let old = v.store.root_of(FIRST_SUBVOL).unwrap();
        v.store.begin_new_tree(FIRST_SUBVOL, old).unwrap();
    });
    let r = v.check();
    assert!(r.ok() && r.pending.len() == 1, "{r:#?}");
    let log = v.repair(RepairOptions::default()).unwrap();
    let told = |l: &String| l.contains("nothing is wrong with the subvolume any more");
    assert!(log.actions.iter().any(told), "{log:#?}");
    clean(&mut v);
    assert!(v.store.new_trees().unwrap().is_empty());
    assert!(v.statfs().1 <= used);
    // One that is needed stays.
    good.flush().unwrap();
    let mut v = mount(&good);
    let r = v.repair(RepairOptions::default());
    assert_eq!(r.err(), Some(NxfsError::Corrupted));
    assert!(v.store.has_new_tree(FIRST_SUBVOL).unwrap());
}

/// Deleting a damaged subvolume takes its new tree with it, also after a power cut,
/// and all its space comes back.
#[test]
fn a_deleted_subvolume_takes_its_new_tree_along() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let big = scattered(&mut v, "big", 300);
    clean(&mut v);
    let used = v.statfs().1;
    let snap = v.snapshot(b"snap", false).unwrap();
    // The leaf is one of the snapshot alone.
    for i in 0..300u64 {
        v.write_at(big, 2 * i * BLOCK as u64, &[7; BLOCK]).unwrap();
    }
    clean(&mut v);
    let hit = extent_leaves(&mut v, snap, big.ino)[1].0;
    let mut v = hurt(v, &[hit]);
    Volume::<MemoryDisk>::test_set_salvage_batch_items(100);
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(true);
    assert_eq!(v.repair(SALVAGE).err(), Some(NxfsError::Io));
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(false);
    Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
    let disk = v.into_dev();
    let run = |left: u64| {
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        assert!(v.store.has_new_tree(snap).unwrap());
        v.store.dev.left = left;
        let r = v.delete_subvol(snap).and_then(|()| v.reclaim(u64::MAX));
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used, r)
    };
    let (d, writes, r) = run(1 << 40);
    assert!(r.is_ok());
    for n in 0..=writes {
        let ctx = alloc::format!("cut after {n} of {writes} writes");
        let d = if n == writes { d.clone() } else { run(n).0 };
        let mut v = mount(&d);
        if v.subvol_ids().unwrap().iter().any(|t| t.0 == snap) && v.delete_subvol(snap).is_ok() {
            v.reclaim(u64::MAX).unwrap();
        }
        // (What only the damaged leaf named is a leak.)
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{ctx}: {log:#?}");
        assert!(v.store.new_trees().unwrap().is_empty(), "{ctx}");
        assert!(
            v.statfs().1 <= used + 4,
            "{ctx}: {} of {used}",
            v.statfs().1
        );
        assert_eq!(v.lookup(root, b"big").unwrap(), big, "{ctx}");
        clean(&mut v);
    }
}

/// The old tree gets a name that no other subvolume has.
#[test]
fn the_name_of_the_old_tree_can_be_taken() {
    let mut v = vol(8192, 1024);
    for name in ["salvaged-256", "salvaged-256.1"] {
        v.snapshot(name.as_bytes(), false).unwrap();
    }
    let big = scattered(&mut v, "big", 300);
    clean(&mut v);
    let hit = extent_leaves(&mut v, FIRST_SUBVOL, big.ino)[1].0;
    let mut v = hurt(v, &[hit]);
    let log = v.repair(SALVAGE).unwrap();
    assert_only_lost(&log.after, "");
    assert_eq!(v.subvol_ids().unwrap().len(), 3);
}

/// The root node itself is damaged, of the only subvolume: the volume can still be
/// opened. If it was a leaf, a salvage makes an empty subvolume; else the node is built
/// again.
#[test]
fn a_damaged_root_node_is_salvaged() {
    for big in [false, true] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        for i in 0..if big { 200u32 } else { 3 } {
            let name = alloc::format!("f{i}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[1; 5000]).unwrap();
        }
        let top = v.store.root_ptr_shared(FIRST_SUBVOL).unwrap();
        assert_eq!(top.level > 0, big);
        let mut dev = v.into_dev();
        dev.write_block(top.block, &[0; BLOCK]).unwrap();
        let mut v = Volume::mount(dev, false, (5, 0)).unwrap();
        assert!(!v.check().ok());
        if !big {
            assert!(v.repair(RepairOptions::default()).is_err());
        }
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok() && log.refused.is_empty(), "{log:#?}");
        assert_eq!(log.lost.is_empty(), big);
        let mut v = mount(&v.unmount().unwrap());
        let root = v.root().unwrap();
        assert_eq!(v.lookup(root, b"f2").is_ok(), big);
        v.create(root, b"new", 0o644).unwrap();
        clean(&mut v);
    }
}

/// What is left of the old tree after a power cut has nothing that a check complains of.
#[test]
fn the_old_tree_is_in_order_after_a_cut() {
    let s = sample();
    let run = |left: u64| {
        let dev = Cut {
            inner: s.disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.store.dev.left = left;
        let _ = v.repair(SALVAGE);
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used)
    };
    let writes = run(1 << 40).1;
    let mut seen = 0;
    for n in 0..=writes {
        let opts = MountOptions {
            reclaim_on_request: true,
            ..MountOptions::default()
        };
        let mut v = Volume::mount_with(run(n).0, false, (7, 0), &opts).unwrap();
        if v.subvol_ids().unwrap().len() < 2 {
            continue;
        }
        seen += 1;
        let r = v.check();
        let wrong = |p: &&String| p.contains("last snapshot") || p.contains("wrong value");
        assert_eq!(r.problems.iter().find(wrong), None, "cut {n} of {writes}");
    }
    assert!(seen > 0);
}
