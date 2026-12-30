// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What single calls ask for (docs/v1/SPACE.md 4): never less than they take, and they
//! do not give up while there is a way to make room.

use alloc::format;
use alloc::string::String;
use alloc::vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool::{Pool, PoolShape};
use super::space_tests::down_to_the_floor;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const B: u64 = BLOCK as u64;
const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 4096,
};

fn read(v: &mut Volume<MemoryDisk>, f: InodeRef) -> vec::Vec<u8> {
    let mut b = vec![0; v.getattr(f).unwrap().size as usize];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), b.len());
    b
}

/// Data that an earlier session has put inside the items of a file moves to a block of
/// its own if this one does not do that.
#[test]
fn data_inside_the_items_counts_also_if_this_session_makes_none() {
    type Call = fn(&mut Volume<MemoryDisk>, InodeRef);
    let calls: [(&str, Call); 4] = [
        ("write", |v, f| {
            assert_eq!(v.write_at(f, 10, b"xyz"), Ok(3));
        }),
        ("write behind it", |v, f| {
            assert_eq!(v.write_at(f, 2 * B, &[7; BLOCK]), Ok(BLOCK));
        }),
        ("grow", |v, f| v.truncate(f, 3 * B + 5).unwrap()),
        ("fallocate", |v, f| v.fallocate(f, 0, B, B).unwrap()),
    ];
    for (what, call) in calls {
        let mut v = vol(4096, 512);
        v.set_inline(true);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 100]).unwrap();
        v.sync().unwrap();
        assert!(v.can_be_inline(f.ino));
        v.set_inline(false);
        assert!(v.can_be_inline(f.ino), "{what}");
        v.set_durability(BATCHED).unwrap();
        // (`test_check_limit` compares what it took with what it asked for.)
        call(&mut v, f);
        let b = read(&mut v, f);
        assert!(b.iter().skip(13).take(87).all(|x| *x == 1), "{what}");
        v.sync().unwrap();
        clean(&mut v);
    }
}

/// The estimate of a large write, held against what it takes: over many mappings of
/// preallocated blocks, over many of written ones, and compressed.
#[test]
fn a_large_write_asks_for_what_it_takes() {
    const LEN: u64 = 200;
    for what in ["ready", "two", "written", "lz4"] {
        let disk = MemoryDisk::new(8192);
        let mut v = Volume::format_features(disk, UUID, HKEY, (1, 0), 1024, WITH_LZ4).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        let step = if what == "two" { LEN / 2 } else { 1 };
        for b in (0..LEN).step_by(step as usize) {
            match what {
                "ready" | "two" => v.fallocate(f, 0, b * B, step * B).unwrap(),
                "written" => assert_eq!(v.write_at(f, b * B, &[1; BLOCK]), Ok(BLOCK)),
                _ => {}
            }
            v.write_at(g, b * B, &[2; BLOCK]).unwrap();
        }
        v.set_compression(f, what == "lz4").unwrap();
        v.truncate(f, LEN * B).unwrap();
        v.sync().unwrap();
        v.set_durability(BATCHED).unwrap();
        let (from, to) = match what {
            "two" => (LEN / 2 - 1, LEN / 2 + 1),
            _ => (0, LEN),
        };
        let (cost, _) = v.write_cost(f.ino, from, to).unwrap();
        // (Now it counts as the most, and is compared.)
        let cost = Cost {
            guess: false,
            ..cost
        };
        let data = vec![9; ((to - from) * B) as usize];
        let n = v.grouped(Class::Adding, cost, |v| v.write_at(f, from * B, &data));
        assert_eq!(n, Ok(data.len()), "{what}");
        v.sync().unwrap();
        let b = read(&mut v, f);
        assert!(b[(from * B) as usize..(to * B) as usize] == data, "{what}");
        clean(&mut v);
    }
}

/// A batch has freed a lot, which can be used after its commit. With each amount of free
/// space before it, a call that needs room for a long value finds it.
#[test]
fn a_long_value_goes_after_a_commit_if_it_must() {
    let mut base = vol(4096, 512);
    let root = base.root().unwrap();
    let f = base.create(root, b"f", 0o644).unwrap();
    // (In many runs: a neighbour takes every second block.)
    for i in 0..40 {
        let name = format!("x{i}");
        let g = base.create(root, name.as_bytes(), 0o644).unwrap();
        base.write_at(g, 0, &[1; BLOCK]).unwrap();
    }
    for i in (0..40).step_by(2) {
        base.unlink(root, format!("x{i}").as_bytes()).unwrap();
    }
    base.set_xattr(f, b"user.long", &[7; 60 * BLOCK], 0)
        .unwrap();
    let big = base.create(root, b"big", 0o644).unwrap();
    base.fallocate(big, 0, 0, 600 * B).unwrap();
    let fill = base.create(root, b"fill", 0o644).unwrap();
    let mut at = 0;
    while base.write_at(fill, at, &[1; BLOCK]).is_ok() {
        at += 2 * B;
    }
    let any = Cost::NONE.guessed();
    let mut tried = 0;
    loop {
        at += 2 * B;
        let r = base.grouped(Class::Giving, any, |v| v.write_at(fill, at, &[5; BLOCK]));
        if r == Err(NxfsError::NoSpace) {
            break;
        }
        r.unwrap();
        let mut v = Volume::mount(base.store.dev.clone(), false, (9, 0)).unwrap();
        v.set_durability(BATCHED).unwrap();
        let f = v.lookup(root, b"f").unwrap();
        v.unlink(root, b"big").unwrap();
        v.remove_xattr(f, b"user.long")
            .unwrap_or_else(|e| panic!("{e:?} with {} blocks free", v.store.test_room()));
        v.sync().unwrap();
        clean(&mut v);
        tried += 1;
    }
    assert!(tried > 30, "{tried}");
}

/// The field for the last mark holds a file that is open, but has a name: what a truncate
/// has left of it can go. And what needs no mark does not ask for the field.
#[test]
fn an_open_file_with_a_name_stops_no_deletion() {
    let mut v = vol(4096, 512);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let live = v.create(root, b"live", 0o644).unwrap();
    v.create(root, b"other", 0o644).unwrap();
    let two = v.create(root, b"two", 0o644).unwrap();
    v.link(two, root, b"names").unwrap();
    v.mkdir(root, b"dir", 0o755).unwrap();
    let mut at = 0;
    // (Many mappings, so that a truncate leaves some.)
    while v.write_at(f, at, &[1; BLOCK]).is_ok() {
        v.write_at(live, at, &[1; BLOCK]).unwrap_or(0);
        at += 2 * B;
    }
    down_to_the_floor(&mut v, f);
    v.reclaim_on_request = true;
    v.set_reclaim_items_per_txn(MIN_RECLAIM_ITEMS_PER_TXN)
        .unwrap();
    let (sv, gone) = (v.store.selected(), v.create(root, b"no", 0o644));
    assert_eq!(gone, Err(NxfsError::NoSpace));
    v.open(live).unwrap();
    v.truncate(live, 0).unwrap();
    if v.store.pending_ino(sv) != Ok(live.ino) {
        panic!("the field was not used: {:?}", v.store.marks(sv));
    }
    v.unlink(root, b"names").unwrap();
    v.rmdir(root, b"dir").unwrap();
    assert_eq!(v.store.pending_ino(sv), Ok(live.ino), "no mark was needed");
    v.unlink(root, b"other").unwrap();
    assert_ne!(v.store.pending_ino(sv), Ok(live.ino));
    v.release(live).unwrap();
    v.sync().unwrap();
    clean(&mut v);
}

/// A file with an attribute that cannot be read does not become the one that has the field,
/// which nobody could take from it. The others can be deleted.
#[test]
fn a_file_with_a_damaged_attribute_stops_no_deletion() {
    let mut v = vol(4096, 512);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let bad = v.create(root, b"bad", 0o644).unwrap();
    v.set_xattr(bad, b"user.a", b"value", 0).unwrap();
    v.create(root, b"other", 0o644).unwrap();
    let mut at = 0;
    while v.write_at(f, at, &[1; BLOCK]).is_ok() {
        at += 2 * B;
    }
    down_to_the_floor(&mut v, f);
    let sv = v.store.selected();
    let (lo, hi) = (
        Key::new(bad.ino, T_XATTR, 0),
        Key::new(bad.ino, T_XATTR + 1, 0),
    );
    let (key, mut item) = v.store.range(sv, lo, hi, 1).unwrap().remove(0);
    let last = item.len() - 1;
    item.truncate(last);
    v.txn_now(Class::Freeing, |v| v.store.insert(sv, key, &item).map(drop))
        .unwrap();
    v.reclaim_on_request = true;
    let gone = v.create(root, b"no", 0o644);
    assert_eq!(gone, Err(NxfsError::NoSpace));
    assert_eq!(v.unlink(root, b"bad"), Err(NxfsError::Corrupted));
    assert_eq!(v.store.pending_ino(sv), Ok(0));
    v.unlink(root, b"other").unwrap();
    v.reclaim(u64::MAX).unwrap();
    v.lookup(root, b"bad").unwrap();
}

fn raidz(blocks: usize) -> Volume<Pool<MemoryDisk>> {
    let disks = (0..3).map(|_| MemoryDisk::new(blocks)).collect();
    let shape = PoolShape::of(PROFILE_RAIDZ1, 2048).unwrap();
    Volume::format_pool(disks, &shape, UUID, HKEY, (1, 0), 0).unwrap()
}

/// Each run of data ends with a whole row in RAID-Z: two values of a block need two rows,
/// and a new chunk is made in time.
#[test]
fn two_long_values_find_two_rows() {
    let mut v = raidz(20_000);
    let root = v.root().unwrap();
    let mut n = 0;
    while v.store.growable() > 4096 {
        let name = |n: u32, c: char| format!("{c}{n}").into_bytes();
        let one = v.create(root, &name(n, 'a'), 0o644).unwrap();
        // One row and then two: each number of free rows comes up.
        if n % 3 == 0 {
            v.write_at(one, 0, &[1; BLOCK]).unwrap();
        } else {
            v.write_at(one, 0, &vec![1; 48 * BLOCK]).unwrap();
        }
        let long = Cost::attribute(BLOCK);
        v.grouped(Class::Adding, Cost::CREATE + long + long, |v| {
            let f = v.create(root, &name(n, 'b'), 0o644)?;
            v.set_xattr(f, b"user.a", &[1; BLOCK], 0)?;
            v.set_xattr(f, b"user.b", &[2; BLOCK], 0)
        })
        .unwrap_or_else(|e| panic!("{e:?} after {n}, {} can grow", v.store.growable()));
        n += 1;
    }
    assert!(n > 100, "{n}");
    v.sync().unwrap();
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// A chunk for data costs nodes. If that would take what deletions need, one for nodes is
/// made first, and none for data if there is no place for both.
#[test]
fn a_chunk_for_data_leaves_what_deletions_need() {
    let mut both = 0;
    // (What is left for the last chunk differs.)
    for blocks in (6300..7000).step_by(200) {
        let mut v = raidz(blocks);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        // All chunks but one or two, the last ones for data, and all of them full.
        let mut at = 0;
        while v.store.growable() > 2048 || v.store.test_data_room() > 2 {
            v.write_at(f, at, &[1; 2 * BLOCK]).unwrap();
            at += 2 * B;
        }
        // Then names, until one more chunk would take what deletions need.
        let mut n = 0;
        let cost = v.write_cost(f.ino, at / B, at / B + 3).unwrap().0;
        let cost = Cost { data: 0, ..cost };
        while v.store.has_room(Class::Giving, &v.store.with_group(&cost)) {
            let name: String = format!("{n:0200}");
            let any = Cost::NONE.guessed();
            v.grouped(Class::Giving, any, |v| {
                v.create(root, name.as_bytes(), 0o644)
            })
            .unwrap();
            n += 1;
        }
        assert!(v.store.has_room(Class::Giving, &cost), "{blocks} blocks");
        let before = v.store.test_room();
        let r = v.write_cached(f, at, &[2; 3 * BLOCK], &SetAttr::default(), true);
        assert!(v.store.test_room() > before, "{blocks} blocks: {r:?}");
        match r {
            Ok(_) => both += 1,
            r => assert_eq!(r, Err(NxfsError::NoSpace)),
        }
        let r = v.check();
        assert!(r.ok(), "{:#?}", r.problems);
    }
    assert_eq!(both, 1);
}

/// Empty items of names that had the same hash stay in a folder. It can be removed also
/// while the field in the subvolume item is the mark of another inode.
#[test]
fn a_folder_with_leftover_items_is_removed_with_a_mark_of_its_own() {
    let mut v = vol(4096, 1024);
    v.set_hash_mask_for_tests(0);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let names: vec::Vec<String> = (0..200).map(|i| format!("{i:040}")).collect();
    for n in &names {
        v.create(d, n.as_bytes(), 0o644).unwrap();
    }
    for n in &names {
        v.unlink(d, n.as_bytes()).unwrap();
    }
    v.reclaim(u64::MAX).unwrap();
    v.reclaim_on_request = true;
    v.rmdir(root, b"d").unwrap();
    let sv = v.store.selected();
    assert_eq!(
        v.store.pending_ino(sv),
        Ok(0),
        "the field is for a full volume"
    );
    let mark = Key::new(0, T_PENDING, d.ino);
    assert!(v.store.get(sv, &mark).unwrap().is_some());
    v.reclaim(u64::MAX).unwrap();
    clean(&mut v);
}

/// `exchange` looks at both folders that it was given, also if they have one number.
#[test]
fn exchange_refuses_an_old_name_of_the_same_folder() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for n in ["a", "b"] {
        v.create(root, n.as_bytes(), 0o644).unwrap();
    }
    let old = InodeRef {
        generation: root.generation + 1,
        ..root
    };
    let r = v.rename(root, b"a", old, b"b", RENAME_EXCHANGE);
    assert_eq!(r.map(|_| ()), Err(NxfsError::Stale));
}
