// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair of a volume that is full (docs/v1/REPAIR.md 3, "On a full volume", and 6,
//! test 15): it ends, what it can do without room is done, and afterwards everything
//! can be deleted.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::repair_lost_tests::Cut;
use super::space_tests::down_to_the_floor;
use super::store::{BackRef, Class, Cost};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const B: u64 = BLOCK as u64;
const LARGE: Size = (8192, 1024);

/// What is wrong with the volume.
#[derive(Clone, Copy, Debug, Default)]
struct Harm {
    /// A bitmap block is lost.
    bitmap: bool,
    /// Extents that nothing refers to.
    leaks: u64,
    /// Data extents without an item.
    data: usize,
    /// Nodes without an item.
    nodes: usize,
    /// Files that no name leads to.
    adrift: usize,
}

/// The size of the volume and its groups.
type Size = (usize, u32);

/// How full it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Free {
    /// What deletions that need room leave (`R2`).
    Low,
    /// What one step of a deletion needs (`Wd`).
    Step,
}

struct Full {
    v: Vol,
    /// Blocks in use on the empty volume.
    base: u64,
    names: Vec<String>,
    adrift: Vec<InodeRef>,
}

/// Take away the extent items of `blocks`.
fn without_items(v: &mut Vol, blocks: &[u64]) {
    tamper(v, |v| {
        for &b in blocks {
            let (k, _) = v.store.extent_containing(b).unwrap();
            assert!(v.store.delete(EXTENT_TREE, &k).unwrap());
        }
    });
}

/// Take away the names of `files` in the root folder, in all places.
fn without_names(v: &mut Vol, files: &[InodeRef]) {
    let key = v.store.dir_hash_key_for_selected().unwrap();
    tamper(v, |v| {
        let all = v.store.range(FIRST_SUBVOL, Key::MIN, Key::MAX, usize::MAX);
        for (k, item) in all.unwrap() {
            let gone = match k.ty {
                T_INODE_REF => files.iter().any(|f| f.ino == k.objectid),
                T_DIR_INDEX => (0..files.len()).any(|i| {
                    let name = format!("small{i}");
                    if !item.ends_with(name.as_bytes()) {
                        return false;
                    }
                    let hash = siphash24(&key, name.as_bytes()) & (u64::MAX >> 1);
                    let hashed = Key::new(ROOT_INO, T_DIR_HASH, hash);
                    assert!(v.store.delete(FIRST_SUBVOL, &hashed).unwrap());
                    true
                }),
                _ => false,
            };
            if gone {
                assert!(v.store.delete(FIRST_SUBVOL, &k).unwrap());
            }
        }
    });
}

/// Free blocks.
fn room(v: &Vol) -> u64 {
    let (total, used, _) = v.statfs();
    total - used
}

/// `false` if `class` has no room for `n` blocks of `f`.
fn write(v: &mut Vol, class: Class, f: InodeRef, at: u64, n: usize) -> bool {
    let data = vec![5; n * BLOCK];
    match v.grouped(class, Cost::NONE.guessed(), |v| v.write_at(f, at, &data)) {
        Ok(_) => true,
        Err(NxfsError::NoSpace) => false,
        Err(e) => panic!("{e:?}"),
    }
}

/// The data extents that inode `ino` wrote.
fn data_of(v: &mut Vol, ino: u64) -> Vec<u64> {
    let all = v.extent_maps().data_extents.into_iter();
    all.filter(|(_, (_, of))| matches!(of, BackRef::Data { ino: i, .. } if *i == ino))
        .map(|(start, _)| start)
        .collect()
}

fn full(size: Size, free: Free, harm: Harm) -> Full {
    let mut v = vol(size.0, size.1);
    let base = v.statfs().1;
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2048,
    })
    .unwrap();
    let (mut names, mut adrift) = (Vec::new(), Vec::new());
    for i in 0..200 {
        let name = format!("small{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[1; BLOCK]).unwrap();
        match i < harm.adrift {
            true => adrift.push(f),
            false => names.push(name),
        }
    }
    let many = v.create(root, b"many", 0o644).unwrap();
    names.push("many".into());
    for i in 0..harm.data as u64 {
        v.write_at(many, 2 * i * B, &[2; BLOCK]).unwrap();
    }
    let filler = v.create(root, b"filler", 0o644).unwrap();
    names.push("filler".into());
    v.write_at(filler, 0, &[3; 64 * BLOCK]).unwrap();
    v.set_durability(Durability::PerCall).unwrap();

    let of_many = data_of(&mut v, many.ino);
    assert_eq!(of_many.len(), harm.data);
    if harm.adrift > 0 {
        without_names(&mut v, &adrift);
    }
    if harm.leaks > 0 {
        tamper(&mut v, |v| {
            for i in 0..harm.leaks {
                let backref = BackRef::Data {
                    subvol: FIRST_SUBVOL,
                    ino: 9999,
                    offset: 2 * i * B,
                };
                v.store.alloc_data(1, None, backref).unwrap();
            }
        });
    }
    // Large pieces first: the rest is slow.
    let mut at = 64 * B;
    while v.write_at(filler, at, &[3; 64 * BLOCK]).is_ok() {
        at += 64 * B;
    }
    names.extend(down_to_the_floor(&mut v, filler));
    without_items(&mut v, &of_many);
    // (That gave some room back.)
    at = v.getattr(filler).unwrap().size.next_multiple_of(B) + B;
    while write(&mut v, Class::Giving, filler, at, 1) {
        at += 2 * B;
    }
    // What nothing may take but a deletion.
    loop {
        if free != Free::Step {
            break;
        }
        let more = room(&v).saturating_sub(v.store.test_floor(Class::Freeing));
        if more == 0 || !write(&mut v, Class::Freeing, filler, at, more.min(16) as usize) {
            break;
        }
        at += 17 * B;
    }
    v.sync().unwrap();
    if harm.nodes > 0 {
        let mut nodes = Vec::new();
        v.store
            .walk(FIRST_SUBVOL, &mut |b, _| {
                nodes.push(b);
                Ok(())
            })
            .unwrap();
        nodes.truncate(harm.nodes);
        assert_eq!(nodes.len(), harm.nodes);
        without_items(&mut v, &nodes);
    }
    if harm.bitmap {
        // One that says that some of its blocks are free.
        let counts = v.store.test_counts();
        let (start, len, _) = *counts.iter().min_by_key(|g| g.2).unwrap();
        let (bitmap, _) = v.store.valid_bitmaps(start, start + len).unwrap()[0];
        let now = v.now();
        let mut dev = v.into_dev();
        dev.write_block(bitmap, &[0x77; BLOCK]).unwrap();
        v = Volume::mount(dev, false, now).unwrap();
    }
    Full {
        v,
        base,
        names,
        adrift,
    }
}

/// Everything can be deleted, and nothing stays.
fn empty(full: Full, ctx: &str) {
    let Full {
        mut v,
        base,
        names,
        adrift,
    } = full;
    let root = v.root().unwrap();
    if !adrift.is_empty() {
        let there = v.lookup(root, b"lost+found").expect(ctx);
        for f in adrift {
            let name = format!("{}", f.ino);
            assert_eq!(v.lookup(there, name.as_bytes()), Ok(f), "{ctx}");
            v.unlink(there, name.as_bytes()).expect(ctx);
        }
        v.rmdir(root, b"lost+found").expect(ctx);
    }
    for name in names {
        v.unlink(root, name.as_bytes())
            .unwrap_or_else(|e| panic!("{ctx}: {name}: {e:?}"));
    }
    v.sync().unwrap();
    clean(&mut v);
    let now = v.statfs().1;
    assert!(now < base + 40, "{ctx}: {now} blocks used, {base} before");
}

fn harms() -> Vec<Harm> {
    let mut out = Vec::new();
    for n in 1..16 {
        out.push(Harm {
            bitmap: n & 1 != 0,
            leaks: if n & 2 != 0 { 1500 } else { 0 },
            data: if n & 4 != 0 { 1000 } else { 0 },
            nodes: if n & 8 != 0 { 5 } else { 0 },
            adrift: 0,
        });
    }
    out
}

fn no_leaks(v: &mut Vol, ctx: &str) {
    assert!(data_of(v, 9999).is_empty(), "{ctx}");
}

/// Alone and together. Only data extents without an item need room for good, and if
/// there is none, repair says so and has done the rest.
#[test]
fn a_full_volume_is_repaired() {
    for free in [Free::Low, Free::Step] {
        for harm in harms() {
            let ctx = format!("{free:?} {harm:?}");
            let mut f = full(LARGE, free, harm);
            let log = f.v.repair(RepairOptions::default()).expect(&ctx);
            let closed = f.v.store.closed_groups().unwrap();
            assert!(closed.is_empty(), "{ctx}: {closed:?}");
            // Once, however often the steps were run.
            let count = |of: &[String], what: &str| of.iter().filter(|l| l.contains(what)).count();
            let leaked = usize::from(harm.leaks > 0);
            assert_eq!(count(&log.lost, "inode 9999"), leaked, "{ctx}: {log:#?}");
            assert_eq!(count(&log.actions, "bitmaps and"), 1, "{ctx}: {log:#?}");
            if harm.leaks > 0 || harm.data == 0 {
                assert_eq!(log.stopped, None, "{ctx}: {:#?}", log.refused);
            }
            if log.stopped.is_some() {
                // What is whole can go, and gives the room.
                let root = f.v.root().unwrap();
                f.v.unlink(root, b"filler").expect(&ctx);
                f.names.retain(|n| n != "filler");
                f.v.sync().unwrap();
                let log = f.v.repair(RepairOptions::default()).expect(&ctx);
                assert_eq!(log.stopped, None, "{ctx}: {:#?}", log.refused);
            }
            clean(&mut f.v);
            no_leaks(&mut f.v, &ctx);
            empty(f, &ctx);
        }
    }
}

/// Files that no name leads to are neither deleted nor changed if there is no room for
/// `/lost+found`, however often it is tried. With room they get names there.
#[test]
fn files_without_a_name_stay_if_there_is_no_room() {
    for (bitmap, leaks) in [(false, 0), (true, 0), (true, 1500)] {
        let harm = Harm {
            bitmap,
            leaks,
            adrift: 20,
            ..Harm::default()
        };
        let ctx = format!("{harm:?}");
        let mut f = full(LARGE, Free::Step, harm);
        for round in 0..3 {
            let ctx = format!("{ctx}, round {round}");
            let log = f.v.repair(RepairOptions::default()).expect(&ctx);
            assert_eq!(log.stopped, None, "{ctx}");
            assert_eq!(log.after.ok(), leaks > 0, "{ctx}: {:#?}", log.refused);
            // (The leaks were data of somebody.)
            assert_eq!(
                log.lost.len(),
                usize::from(leaks > 0 && round == 0),
                "{ctx}"
            );
            assert!(log.lost.iter().all(|l| l.contains("inode 9999 ")), "{ctx}");
            let left_out = |l: &String| l.contains("steps were left out");
            assert_eq!(log.refused.iter().any(left_out), leaks == 0, "{ctx}");
            f.v = Volume::mount(f.v.into_dev(), false, (7, 0)).unwrap();
            for &i in &f.adrift {
                assert_eq!(f.v.getattr(i).expect(&ctx).nlink, 1, "{ctx}");
                let mut data = [0; BLOCK];
                assert_eq!(f.v.read_at(i, 0, &mut data), Ok(BLOCK), "{ctx}");
                assert_eq!(data, [1; BLOCK], "{ctx}");
            }
        }
        if leaks == 0 {
            let root = f.v.root().unwrap();
            f.v.unlink(root, b"filler").expect(&ctx);
            f.names.retain(|n| n != "filler");
            f.v.sync().unwrap();
            let log = f.v.repair(RepairOptions::default()).expect(&ctx);
            assert!(log.after.ok(), "{ctx}: {:#?}", log.refused);
        }
        empty(f, &ctx);
    }
}

std::thread_local! {
    static TOLD: core::cell::RefCell<Vec<String>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// What nothing refers to was in a file once: that is told before the first piece of it
/// is freed.
#[test]
fn a_cut_loses_no_line_on_what_was_freed() {
    let harm = Harm {
        leaks: 1500,
        ..Harm::default()
    };
    let disk = full(LARGE, Free::Low, harm).v.into_dev();
    let run = |left: u64| {
        TOLD.with(core::cell::RefCell::take);
        let dev = Cut {
            inner: disk.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.set_tell_lost(Some(|l| TOLD.with(|t| t.borrow_mut().push(l.into()))));
        v.store.dev.left = left;
        let _ = v.repair(RepairOptions::default());
        let used = left - v.store.dev.left;
        (
            v.into_dev().inner,
            TOLD.with(core::cell::RefCell::take),
            used,
        )
    };
    let (_, _, writes) = run(1 << 40);
    let mut partly = 0;
    for n in (0..writes).step_by((writes / 40).max(1) as usize) {
        let (d, told, _) = run(n);
        let mut v = Volume::mount(d, false, (7, 0)).unwrap();
        let left = data_of(&mut v, 9999).len() as u64;
        partly += u64::from(left > 0 && left < harm.leaks);
        let said = told.iter().filter(|l| l.contains("inode 9999")).count();
        assert!(said == 1 || said == 0 && left == harm.leaks, "{n}: {left}");
    }
    assert!(partly > 0, "one commit freed all");
}

/// Without room for a checksum, a snapshot does not lose its identity for it.
#[test]
fn a_snapshot_keeps_its_identity_if_no_checksum_fits() {
    let mut v = vol(LARGE.0, LARGE.1);
    let root = v.root().unwrap();
    let f = v.create(root, b"file", 0o644).unwrap();
    v.write_at(f, 0, &[1; BLOCK]).unwrap();
    let block = data_of(&mut v, f.ino)[0];
    let snap = v.snapshot(b"snap", true).unwrap();
    let filler = v.create(root, b"filler", 0o644).unwrap();
    v.write_at(filler, 0, &[3; 64 * BLOCK]).unwrap();
    let mut at = 64 * B;
    while v.write_at(filler, at, &[3; 64 * BLOCK]).is_ok() {
        at += 64 * B;
    }
    down_to_the_floor(&mut v, filler);
    at = v.getattr(filler).unwrap().size.next_multiple_of(B) + B;
    while room(&v) > v.store.test_floor(Class::Freeing)
        && write(&mut v, Class::Freeing, filler, at, 1)
    {
        at += 2 * B;
    }
    v.sync().unwrap();
    tamper(&mut v, |v| v.store.csum_clear(block, 1).unwrap());
    let trust = RepairOptions {
        trust_data: true,
        ..RepairOptions::default()
    };
    let old = v.subvol_item(snap).unwrap().uuid;
    let log = v.repair(trust).unwrap();
    let no_room = |l: &String| l.contains("1 blocks have no checksum, and there is no room");
    assert!(log.refused.iter().any(no_room), "{log:#?}");
    assert_eq!(v.subvol_item(snap).unwrap().uuid, old);
    v.unlink(root, b"filler").unwrap();
    v.sync().unwrap();
    let log = v.repair(trust).unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert_ne!(v.subvol_item(snap).unwrap().uuid, old);
}

/// Everything at once, and the power goes at each write.
#[test]
fn a_cut_in_the_repair_of_a_full_volume_does_no_harm() {
    let harm = Harm {
        bitmap: true,
        leaks: 400,
        data: 200,
        nodes: 5,
        adrift: 5,
    };
    for free in [Free::Low, Free::Step] {
        let f = full((4096, 512), free, harm);
        let (base, names, adrift) = (f.base, f.names, f.adrift);
        let disk = f.v.into_dev();
        let run = |left: u64| {
            let dev = Cut {
                inner: disk.clone(),
                left: u64::MAX,
            };
            let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
            v.store.dev.left = left;
            let r = v.repair(RepairOptions::default());
            let used = left - v.store.dev.left;
            (v.into_dev().inner, r, used)
        };
        let (_, whole, writes) = run(1 << 40);
        let whole = whole.unwrap();
        assert!(whole.after.ok(), "{whole:#?}");
        let step = (writes / 60).max(1) | 1;
        for n in (0..writes).step_by(step as usize) {
            let ctx = format!("{free:?}, cut after {n} of {writes} writes");
            let (d, r, _) = run(n);
            assert!(r.is_err() || n + 8 > writes, "{ctx}");
            let mut v = Volume::mount(d, false, (7, 0)).unwrap();
            let log = v.repair(RepairOptions::default()).expect(&ctx);
            assert_eq!(log.stopped, None, "{ctx}: {:#?}", log.refused);
            clean(&mut v);
            no_leaks(&mut v, &ctx);
            let f = Full {
                v,
                base,
                names: names.clone(),
                adrift: adrift.clone(),
            };
            empty(f, &ctx);
        }
    }
}
