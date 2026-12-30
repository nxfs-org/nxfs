// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Things that hide something from a repair, alone and in pairs, beside a locked
//! encrypted subvolume (REPAIR 6, test 9). The volume is repaired, used, and
//! repaired again. Then the damage is taken back, and everything must be there.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_repair_tests::{Fixture, assert_ok, fixture};
use super::crypt_store_tests::{assert_clean, tamper};
use super::format::*;
use super::fs::{InodeRef, RepairOptions, SUBVOL_DELETING, Volume};
use super::store::{BackRef, ExtentItem};
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

/// An item as it was, `None` if there was none, and as the damage made it.
struct Hurt {
    tree: u64,
    key: Key,
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
}

struct Sample {
    f: Fixture,
    snap: u64,
    /// A node of the encrypted subvolume.
    node: u64,
}

impl Sample {
    fn file(&self, n: usize) -> InodeRef {
        let (sv, file, ..) = self.f.files[n];
        assert_eq!(sv, FIRST_SUBVOL);
        file
    }

    fn item(&mut self, tree: u64, key: Key, change: impl FnOnce(&mut Vec<u8>)) -> Vec<Hurt> {
        let old = self.f.v.store.get(tree, &key).unwrap().unwrap();
        let mut new = old.clone();
        change(&mut new);
        assert_ne!(old, new);
        [Hurt {
            tree,
            key,
            old: Some(old),
            new: Some(new),
        }]
        .into()
    }

    fn mapping(&mut self, n: usize) -> Key {
        Key::new(self.file(n).ino, T_EXTENT_DATA, 0)
    }
}

/// All that hides something: a name, and the items to change.
type Thing = (&'static str, fn(&mut Sample) -> Vec<Hurt>);

const THINGS: [Thing; 9] = [
    ("nothing else", |_| Vec::new()),
    ("flag 1 of the locked subvolume", |s| {
        let key = Key::new(s.f.enc, T_SUBVOL, 0);
        s.item(ROOT_TREE, key, |v| v[84] |= SUBVOL_DELETING as u8)
    }),
    ("the kind of the root pointer of a snapshot", |s| {
        let key = Key::new(s.snap, T_SUBVOL, 0);
        s.item(ROOT_TREE, key, |v| v[21] = 9)
    }),
    ("the root item of an unknown tree", |_| {
        let key = Key::new(200, T_ROOT_ITEM, 0);
        [Hurt {
            tree: ROOT_TREE,
            key,
            old: None,
            new: Some(b"junk".to_vec()),
        }]
        .into()
    }),
    ("the kind of a mapping", |s| {
        let key = s.mapping(1);
        s.item(FIRST_SUBVOL, key, |v| v[0] = 77)
    }),
    ("the type of a mapping", |s| {
        let key = s.mapping(2);
        let mut out = s.item(FIRST_SUBVOL, key, |v| v.clear());
        let old = out[0].old.clone();
        out[0].new = None;
        out.push(Hurt {
            tree: FIRST_SUBVOL,
            key: Key::new(key.objectid, 100, 0),
            old: None,
            new: old,
        });
        out
    }),
    ("the kind of the owner of an extent", |s| {
        let key = s.mapping(4);
        let e = s.f.v.store.get(FIRST_SUBVOL, &key).unwrap().unwrap();
        let start = super::fs::FileExtent::decode(&e).unwrap().disk_start;
        let (key, _) = s.f.v.store.extent_containing(start).unwrap();
        s.item(EXTENT_TREE, key, |v| v[24] = 99)
    }),
    ("the item of an inode", |s| {
        let key = Key::new(s.file(5).ino, T_INODE, 0);
        s.item(FIRST_SUBVOL, key, |v| v.truncate(5))
    }),
    ("the item of an attribute", |s| {
        let ino = s.file(8).ino;
        let from = Key::new(ino, T_XATTR, 0);
        let (key, _) = s.f.v.store.seek_ge(FIRST_SUBVOL, &from).unwrap().unwrap();
        assert_eq!((key.objectid, key.ty), (ino, T_XATTR));
        s.item(FIRST_SUBVOL, key, |v| v.truncate(3))
    }),
];

fn sample() -> Sample {
    let mut f = fixture(0xb7);
    let snap = f.v.snapshot(b"snap", true).unwrap();
    // It has nodes and data of its own.
    let root = f.v.root().unwrap();
    f.v.unlink(root, b"f3").unwrap();
    f.files.retain(|x| x.0 != FIRST_SUBVOL || x.1.ino != 0);
    let gone = f
        .files
        .iter()
        .position(|x| x.0 == FIRST_SUBVOL && f.v.getattr(x.1).is_err());
    assert_eq!(gone, Some(3));
    let old = f.files[3].clone();
    let again = f.v.create(root, b"f3", 0o644).unwrap();
    f.v.write_at(again, 0, &old.2).unwrap();
    f.files[3] = (FIRST_SUBVOL, again, old.2, Vec::new());
    let node = f.enc_nodes()[0];
    f.remount();
    Sample { f, snap, node }
}

/// The blocks that something uses, but for nodes that a repair may write again.
fn protected(s: &mut Sample) -> Vec<u64> {
    let enc = s.f.enc;
    let all =
        s.f.v
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let mut out = BTreeSet::new();
    for (k, v) in all.unwrap() {
        let its = match ExtentItem::decode(&k, &v).unwrap().backref {
            BackRef::Meta { owner, .. } => owner == enc,
            _ => true,
        };
        if its {
            out.extend(k.objectid..k.objectid + k.offset);
        }
    }
    s.f.v
        .store
        .walk(s.snap, &mut |b, _| {
            out.insert(b);
            Ok(())
        })
        .unwrap();
    out.into_iter().collect()
}

fn contents(v: &Vol, blocks: &[u64]) -> Vec<[u8; BLOCK]> {
    let read = |&b| {
        let mut buf = [0; BLOCK];
        v.store.dev.read_block(b, &mut buf).unwrap();
        buf
    };
    blocks.iter().map(read).collect()
}

/// The group in which the encrypted subvolume has a node: its bitmap is lost, and
/// `used` in its item is one too many.
fn lose_a_bitmap(s: &mut Sample) -> (u64, u64) {
    let node = s.node;
    let groups = s.f.v.store.block_groups().unwrap();
    let here = groups.iter().find(|g| (g.0..g.0 + g.1).contains(&node));
    let (start, len) = *here.unwrap();
    let counts = s.f.v.store.test_counts();
    let used = counts.iter().find(|g| g.0 == start).unwrap().2;
    s.f.v.store.test_count(&[(start, used + 1)]).unwrap();
    let (bitmap, _) = s.f.v.store.valid_bitmaps(start, start + len).unwrap()[0];
    s.f.v.store.dev.write_block(bitmap, &[0x77; BLOCK]).unwrap();
    s.f.remount();
    (start, len)
}

fn put(v: &mut Vol, tree: u64, key: Key, val: Option<&Vec<u8>>) {
    tamper(v, |v| match val {
        Some(val) => v.store.insert(tree, key, val).unwrap(),
        None => assert!(v.store.delete(tree, &key).unwrap()),
    });
}

fn hide(a: usize, b: usize, bitmap: bool) {
    let ctx = format!("{} + {}, bitmap {bitmap}", THINGS[a].0, THINGS[b].0);
    let mut s = sample();
    let blocks = protected(&mut s);
    let before = contents(&s.f.v, &blocks);
    let mut hurt: Vec<Hurt> = THINGS[a].1(&mut s);
    if a != b {
        hurt.extend(THINGS[b].1(&mut s));
    }
    for h in &hurt {
        put(&mut s.f.v, h.tree, h.key, h.new.as_ref());
    }
    let closed = bitmap.then(|| lose_a_bitmap(&mut s));
    s.f.remount();
    for round in 0..3 {
        let log = s.f.v.repair(RepairOptions::default());
        let log = log.unwrap_or_else(|e| panic!("{ctx}, round {round}: {e:?}"));
        // (The first two contradict other fields, and that can be put right.)
        assert_eq!(log.after.ok(), a.max(b) < 3 && !bitmap, "{ctx} {log:#?}");
        if let Some(group) = closed {
            let now = s.f.v.store.closed_groups().unwrap();
            assert!(now.contains(&group), "{ctx}, round {round}: {log:#?}");
        }
        let free = s.f.v.store.free_runs().unwrap();
        let is_free = |b: u64| free.iter().any(|r| (r.0..r.0 + r.1).contains(&b));
        let freed: Vec<u64> = blocks.iter().copied().filter(|&b| is_free(b)).collect();
        assert!(freed.is_empty(), "{ctx}, round {round}: {freed:?} {log:#?}");
        // New files take all kinds of places, and some go again.
        s.f.write_more(60);
        let root = s.f.v.root().unwrap();
        let names = s.f.v.readdir(root, 0, usize::MAX).unwrap();
        let more: Vec<Vec<u8>> = names
            .into_iter()
            .map(|e| e.name)
            .filter(|n| n.starts_with(b"more"))
            .collect();
        for name in more.iter().step_by(2) {
            s.f.v.unlink(root, name).unwrap();
        }
        let now = contents(&s.f.v, &blocks);
        let other: Vec<u64> = (0..blocks.len())
            .filter(|&i| now[i] != before[i])
            .map(|i| blocks[i])
            .collect();
        assert!(other.is_empty(), "{ctx}, round {round}: {other:?}");
        s.f.remount();
    }
    // The damage is taken back.
    for h in hurt.iter().rev() {
        let now = s.f.v.store.get(h.tree, &h.key).unwrap();
        let corrected = h.key.ty == T_SUBVOL && now == h.old;
        assert!(now == h.new || corrected, "{ctx}: {:?} changed", h.key);
        put(&mut s.f.v, h.tree, h.key, h.old.as_ref());
    }
    s.f.unlock();
    let log = s.f.v.repair(RepairOptions::default()).unwrap();
    assert_ok(&log);
    assert!(s.f.v.store.closed_groups().unwrap().is_empty(), "{ctx}");
    s.f.assert_data();
    assert_clean(&mut s.f.v);
    let told: Vec<&String> = log.lost.iter().collect();
    assert!(told.is_empty(), "{ctx}: {told:?}");
}

#[test]
fn what_hides_alone_protects_all() {
    for a in 0..THINGS.len() {
        for bitmap in [false, true] {
            hide(a, a, bitmap);
        }
    }
}

#[test]
fn what_hides_in_pairs_protects_all() {
    for a in 1..THINGS.len() {
        for b in a + 1..THINGS.len() {
            hide(a, b, (a + b) % 2 == 0);
        }
    }
}
