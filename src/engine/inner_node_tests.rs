// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A damaged inner node is built again from its children (REPAIR 4.1).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::node::Body;
use super::repair_lost_tests::{Cut, assert_idle, hurt};
use super::tests::Rng;
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// What a file has: the byte that its data and its attribute are made of.
type Files = BTreeMap<u64, u8>;

fn name(i: u64) -> String {
    alloc::format!("file{i:04}")
}

/// Files with an attribute of 900 bytes each, so that few of them fill a leaf.
fn write(v: &mut Vol, files: &mut Files, i: u64, byte: u8) {
    let root = v.root().unwrap();
    let f = match files.contains_key(&i) {
        true => v.lookup(root, name(i).as_bytes()).unwrap(),
        false => v.create(root, name(i).as_bytes(), 0o644).unwrap(),
    };
    v.write_at(f, 0, &[byte; BLOCK]).unwrap();
    v.set_xattr(f, b"user.v", &[byte; 900], 0).unwrap();
    files.insert(i, byte);
}

fn sample(n: u64) -> (Vol, Files) {
    let mut v = vol(8192, 1024);
    let mut files = Files::new();
    for i in 0..n {
        write(&mut v, &mut files, i, i as u8);
    }
    clean(&mut v);
    (v, files)
}

/// The nodes of `tree`: block, level, and the children.
fn nodes(v: &mut Vol, tree: u64) -> Vec<(u64, u8, Vec<u64>)> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            let children = match &n.body {
                Body::Internal(c) => c.iter().map(|(_, p)| p.block).collect(),
                Body::Leaf(_) => Vec::new(),
            };
            out.push((b, n.level, children));
            Ok(())
        })
        .unwrap();
    out
}

fn block(d: &MemoryDisk, b: u64) -> [u8; BLOCK] {
    let mut buf = [0; BLOCK];
    d.read_block(b, &mut buf).unwrap();
    buf
}

fn mount(d: &MemoryDisk) -> Vol {
    Volume::mount(d.clone(), false, (6, 0)).unwrap()
}

/// Every file of `tree` has what it had, or `said` tells that it does not. Returns how
/// many are whole.
fn whole_files(v: &mut Vol, tree: u64, files: &Files, said: &[String], ctx: &str) -> usize {
    let mut whole = 0;
    v.select_subvol(tree).unwrap();
    let root = v.root().unwrap();
    for (&i, &byte) in files {
        let name = name(i);
        let told = said.iter().any(|l| l.contains(&name));
        let f = match v.lookup(root, name.as_bytes()) {
            Ok(f) => f,
            Err(e) => {
                assert_eq!(e, NxfsError::NotFound, "{ctx}: {name}");
                let all = alloc::format!("subvolume {tree}: nothing of it could be read");
                let lines = ["may have held", "name could not be read", &all];
                let hidden = said.iter().any(|l| lines.iter().any(|x| l.contains(x)));
                assert!(told || hidden, "{ctx}: {name} is gone: {said:#?}");
                continue;
            }
        };
        let mut b = [!byte; BLOCK];
        let data = v.read_at(f, 0, &mut b);
        assert!(data.is_err() || b == [byte; BLOCK], "{ctx}: {name}: data");
        let xattr = v.get_xattr(f, b"user.v");
        if let Ok(x) = &xattr {
            assert_eq!(x, &[byte; 900], "{ctx}: {name}: attribute");
        }
        let good = data.is_ok() && xattr.is_ok();
        assert!(good || told, "{ctx}: {name}: {said:#?}");
        whole += usize::from(good);
    }
    whole
}

/// Any one inner node can go: the same bytes stand there again after a plain repair, and
/// nothing is lost.
#[test]
fn one_lost_inner_node_costs_nothing() {
    let (mut v, files) = sample(450);
    let all = nodes(&mut v, FIRST_SUBVOL);
    let good = v.into_dev();
    let inner: Vec<_> = all.iter().filter(|n| n.1 > 0).collect();
    assert!(inner.len() > 2 && inner[0].1 == 2, "{inner:?}");
    for (b, level, _) in inner {
        let ctx = alloc::format!("node {b} (level {level})");
        let mut v = hurt(mount(&good), &[*b]);
        assert!(!v.check().ok(), "{ctx}");
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{ctx}: {log:#?}");
        assert!(
            log.lost.is_empty() && log.refused.is_empty(),
            "{ctx}: {log:#?}"
        );
        assert!(log.actions[0].contains("its checksum proves it"), "{ctx}");
        assert_idle(&v.repair(RepairOptions::default()).unwrap(), &ctx);
        let d = v.into_dev();
        assert!(block(&d, *b) == block(&good, *b), "{ctx}: other bytes");
        let n = whole_files(&mut mount(&d), FIRST_SUBVOL, &files, &[], &ctx);
        assert_eq!(n, files.len(), "{ctx}");
    }
}

/// All inner nodes of one level together: what each has shows in its children.
#[test]
fn all_inner_nodes_below_the_root_can_go_at_once() {
    let (mut v, files) = sample(450);
    let all = nodes(&mut v, FIRST_SUBVOL);
    let lost: Vec<u64> = all.iter().filter(|n| n.1 == 1).map(|n| n.0).collect();
    let mut v = hurt(v, &lost);
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok() && log.lost.is_empty(), "{log:#?}");
    assert_eq!(
        whole_files(&mut v, FIRST_SUBVOL, &files, &[], ""),
        files.len()
    );
}

/// With one of its leaves: that is all that is lost then.
#[test]
fn an_inner_node_and_one_leaf() {
    let (mut v, files) = sample(450);
    let all = nodes(&mut v, FIRST_SUBVOL);
    let good = v.into_dev();
    let (b, _, children) = all.iter().find(|n| n.1 == 1 && n.2.len() > 20).unwrap();
    for i in [0, 1, 9, children.len() - 1] {
        let ctx = alloc::format!("leaf {i}");
        let mut v = hurt(mount(&good), &[*b, children[i]]);
        let e = v.repair(RepairOptions::default()).err();
        assert_eq!(e, Some(NxfsError::Corrupted), "{ctx}");
        let log = v.repair(SALVAGE).unwrap();
        assert!(!log.lost.is_empty(), "{ctx}");
        let d = v.into_dev();
        let n = whole_files(&mut mount(&d), FIRST_SUBVOL, &files, &log.lost, &ctx);
        assert!(n + 8 >= files.len(), "{ctx}: {n} of {}", files.len());
    }
}

/// With leaves next to each other, which leaves nothing that a CRC could prove: the
/// others are found all the same, also those of a root.
#[test]
fn an_inner_node_and_neighbouring_leaves() {
    let (mut v, files) = sample(450);
    let all = nodes(&mut v, FIRST_SUBVOL);
    let good = v.into_dev();
    let (b, _, children) = all.iter().find(|n| n.1 == 1 && n.2.len() > 20).unwrap();
    let mut v = hurt(mount(&good), &[*b, children[7], children[8], children[9]]);
    let log = v.repair(SALVAGE).unwrap();
    let told = |l: &String| l.contains("children were found without it");
    assert!(log.actions.iter().any(told), "{log:#?}");
    let n = whole_files(&mut v, FIRST_SUBVOL, &files, &log.lost, "");
    assert!(n + 20 >= files.len(), "{n} of {}", files.len());

    let (mut v, files) = sample(60);
    let all = nodes(&mut v, FIRST_SUBVOL);
    let (b, level, children) = &all[0];
    assert!(*level == 1 && children.len() > 9);
    let mut v = hurt(v, &[*b, children[7], children[8]]);
    let log = v.repair(SALVAGE).unwrap();
    let n = whole_files(&mut v, FIRST_SUBVOL, &files, &log.lost, "root");
    assert!(n + 14 >= files.len(), "{n} of {}", files.len());
}

/// Nothing of an older state comes back, whatever is damaged: files that were written
/// again, deleted ones, and those of snapshots stay apart.
#[test]
fn random_damage_never_brings_back_what_is_old() {
    let rounds = std::env::var("NXFS_HISTORIES").map_or(12u64, |n| n.parse().unwrap());
    let first = std::env::var("NXFS_FIRST").map_or(1u64, |n| n.parse().unwrap());
    let (mut proven, mut found) = (0, 0);
    for seed in first..first + rounds {
        let ctx = alloc::format!("seed {seed}");
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let n = 40 + rng.below(300);
        let (mut v, mut files) = sample(n);
        let mut states: Vec<(u64, Files)> = Vec::new();
        for _ in 0..rng.below(4) {
            if rng.below(2) == 0 {
                let name = alloc::format!("snap{}", states.len());
                let id = v.snapshot(name.as_bytes(), false).unwrap();
                states.push((id, files.clone()));
            }
            let from = rng.below(n);
            for i in from..(from + rng.below(60)).min(n) {
                if rng.below(3) > 0 {
                    write(&mut v, &mut files, i, rng.next() as u8);
                } else if files.remove(&i).is_some() {
                    let root = v.root().unwrap();
                    v.unlink(root, name(i).as_bytes()).unwrap();
                }
            }
            v.sync().unwrap();
        }
        if !states.is_empty() && rng.below(3) == 0 {
            v.delete_subvol(states.remove(0).0).unwrap();
            if rng.below(2) == 0 {
                v.reclaim(u64::MAX).unwrap();
            }
        }
        states.push((FIRST_SUBVOL, files));
        // One place that is damaged is as a rule larger than a block.
        let mut inner = BTreeSet::new();
        for (id, _) in &states {
            let all = nodes(&mut v, *id);
            inner.extend(all.iter().filter(|n| n.1 > 0).map(|n| n.0));
        }
        let inner: Vec<u64> = inner.into_iter().collect();
        let mut used = BTreeSet::new();
        for (id, _) in &states {
            used.extend(nodes(&mut v, *id).iter().map(|n| n.0));
        }
        let mut lost = BTreeSet::new();
        for _ in 0..=rng.below(2) {
            let at = inner[rng.below(inner.len() as u64) as usize];
            let len = 1 + rng.below(3) * rng.below(6);
            let from = at - rng.below(len);
            lost.extend((from..from + len).filter(|b| used.contains(b)));
        }
        let lost: Vec<u64> = lost.into_iter().collect();
        let mut v = hurt(v, &lost);
        let log = v.repair(SALVAGE).unwrap();
        let said = |what: &str| log.actions.iter().filter(|l| l.contains(what)).count();
        proven += said("its checksum proves it");
        found += said("children were found without it");
        for p in &log.after.problems {
            assert!(p.contains(": lost data, bytes "), "{ctx}: {log:#?}");
        }
        assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
        assert!(v.in_use_but_free().unwrap().is_empty(), "{ctx}");
        for (id, files) in &states {
            let ctx = alloc::format!("{ctx}, subvolume {id}, lost {lost:?}");
            let root = {
                v.select_subvol(*id).unwrap();
                v.root().unwrap()
            };
            whole_files(&mut v, *id, files, &log.lost, &ctx);
            for i in (0..n).filter(|i| !files.contains_key(i)) {
                let r = v.lookup(root, name(i).as_bytes());
                assert_eq!(
                    r.err(),
                    Some(NxfsError::NotFound),
                    "{ctx}: file {i} is back"
                );
            }
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
    }
    assert!(proven > 0 && found > 0 || rounds < 12, "{proven}, {found}");
}

/// Wherever the power goes, the next repair ends the work, and nothing is lost.
#[test]
fn a_cut_while_an_inner_node_is_written() {
    let (mut v, files) = sample(150);
    let top = nodes(&mut v, FIRST_SUBVOL)[0].0;
    let d = hurt(v, &[top]).into_dev();
    let run = |left: u64| {
        let dev = Cut {
            inner: d.clone(),
            left: u64::MAX,
        };
        let mut v = Volume::mount(dev, false, (6, 0)).unwrap();
        v.store.dev.left = left;
        let _ = v.repair(RepairOptions::default());
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used)
    };
    let (_, writes) = run(1 << 40);
    for n in 0..=writes {
        let ctx = alloc::format!("cut after {n} of {writes} writes");
        let mut v = mount(&run(n).0);
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok() && log.lost.is_empty(), "{ctx}: {log:#?}");
        let n = whole_files(&mut v, FIRST_SUBVOL, &files, &[], &ctx);
        assert_eq!(n, files.len(), "{ctx}");
    }
}

/// An old leaf that something left behind, with the keys of one that is damaged now: it
/// is never taken for the newer one without a word.
#[test]
fn a_leaf_of_an_older_state_is_not_taken() {
    for (n, k) in [(450, 200), (60, 30)] {
        let (mut v, mut files) = sample(n);
        let snap = v.snapshot(b"snap", false).unwrap();
        let leaf_of = |v: &mut Vol| {
            let root = v.root().unwrap();
            let ino = v.lookup(root, name(k).as_bytes()).unwrap().ino;
            let all = super::repair_lost_tests::leaves(v, FIRST_SUBVOL);
            let key = Key::new(ino, T_XATTR, 0);
            let i = all.iter().rposition(|l| l.1 <= key).unwrap();
            (all[i].0, all[i + 1].0)
        };
        let old = leaf_of(&mut v).0;
        // (With a count that is too high it stays.)
        v.store.begin().unwrap();
        v.store.set_extent_refcount(old, 3).unwrap();
        v.store.commit((1, 0)).unwrap();
        write(&mut v, &mut files, k, 0xee);
        v.delete_subvol(snap).unwrap();
        v.reclaim(u64::MAX).unwrap();
        let (new, next) = leaf_of(&mut v);
        assert_ne!(old, new);
        let all = nodes(&mut v, FIRST_SUBVOL);
        let parent = all.iter().find(|n| n.2.contains(&new)).unwrap();
        let root = parent.0 == all[0].0;
        assert_eq!(root, n == 60);
        let parent = parent.0;
        let good = v.into_dev();
        for lost in [
            alloc::vec![parent],
            alloc::vec![parent, new],
            alloc::vec![parent, new, next],
        ] {
            let ctx = alloc::format!("{n} files, lost {lost:?}");
            let mut v = hurt(mount(&good), &lost);
            let log = v.repair(SALVAGE).unwrap();
            let unsure = |l: &String| l.contains("nothing proves that what was found");
            let warned = log.lost.iter().any(unsure);
            // (Of the two the newer one is right, and the CRC proves it.)
            assert_eq!(log.lost.is_empty(), lost.len() == 1, "{ctx}: {log:#?}");
            assert!(warned || !root || lost.len() < 3, "{ctx}: {log:#?}");
            if !warned {
                whole_files(&mut v, FIRST_SUBVOL, &files, &log.lost, &ctx);
            }
        }
    }
}
