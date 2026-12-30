// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Repair and salvage of everything else while an encrypted subvolume is locked, or is
//! being deleted (REPAIR 6, test 8): nobody can read what it has, so none of its blocks
//! may become free or be written over, and with the key all of it is there.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_repair_tests::{Fixture, fixture};
use super::format::*;
use super::fs::*;
use super::repair_io_tests::Flaky;
use super::repair_lost_tests::{Cut, assert_idle, leaves, scattered};
use super::space_tests::down_to_the_floor;
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: true,
    trust_data: true,
    salvage: true,
    drop_tree: None,
};
const B: u64 = BLOCK as u64;

struct Sample {
    disk: MemoryDisk,
    enc: u64,
    /// Every block of the encrypted subvolume, and what is in it.
    secret: Vec<(u64, [u8; BLOCK])>,
    f: Fixture,
}

fn get<D: BlockDevice>(dev: &D, b: u64) -> [u8; BLOCK] {
    let mut buf = [0; BLOCK];
    dev.read_block(b, &mut buf).unwrap();
    buf
}

fn mount<D: BlockDevice>(dev: D) -> Result<Volume<D>> {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    Volume::mount_with(dev, false, (5000, 0), &opts)
}

/// `begun`: the subvolume is being deleted, and a part of it has gone.
fn sample(begun: bool) -> Sample {
    let mut f = fixture(0x31);
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    scattered(&mut f.v, "scattered", 200);
    f.write_more(60);
    f.v.sync().unwrap();
    let enc = f.enc;
    f.v.crypt_lock(enc).unwrap();
    if begun {
        f.v.reclaim_on_request = true;
        f.v.delete_subvol(enc).unwrap();
        f.v.set_reclaim_items_per_txn(8).unwrap();
        f.v.reclaim(1).unwrap();
    }
    let owned = f.owned();
    assert!(owned.len() > 10);
    let disk = f.v.store.dev.clone();
    let blocks = owned.iter().flat_map(|r| r.0..r.0 + r.1);
    let secret = blocks.map(|b| (b, get(&disk, b))).collect();
    Sample {
        disk,
        enc,
        secret,
        f,
    }
}

impl Sample {
    /// No block of the subvolume is free, and none was written over.
    fn assert_untouched<D: BlockDevice>(&self, v: &mut Volume<D>, ctx: &str) {
        let free = v.store.free_runs().unwrap();
        let is_free = |b: u64| free.iter().any(|r| (r.0..r.0 + r.1).contains(&b));
        for (b, was) in &self.secret {
            assert!(!is_free(*b), "{ctx}: block {b} is free");
            assert!(get(&v.store.dev, *b) == *was, "{ctx}: block {b}");
        }
    }

    /// Each file of the fixture is as it was, or cannot be read. How many can.
    fn read<D: BlockDevice>(&self, v: &mut Volume<D>, of: u64, ctx: &str) -> usize {
        let mut whole = 0;
        if v.select_subvol(of).is_err() {
            return 0;
        }
        for (_, f, data, _) in self.f.files.iter().filter(|x| x.0 == of) {
            let mut got = alloc::vec![0; data.len()];
            if v.read_at(*f, 0, &mut got) == Ok(got.len()) {
                assert!(got == *data, "{ctx}: wrong data in {f:?} of {of}");
                whole += 1;
            }
        }
        let _ = v.select_subvol(FIRST_SUBVOL);
        whole
    }
}

/// Take free space, as much as there is, but for some.
fn use_space<D: BlockDevice>(v: &mut Volume<D>, round: usize) {
    let Ok(root) = v.root() else { return };
    for i in 0..400 {
        let name = format!("use{round}-{i}");
        let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
            break;
        };
        if v.write_at(f, 0, &[0xaa; 11 * BLOCK]).is_err() {
            break;
        }
    }
    let _ = v.sync();
}

/// Delete the files in the root whose names begin with `with`. Only errors in `but` may
/// stop one of them. How many went.
fn delete_files<D: BlockDevice>(
    v: &mut Volume<D>,
    with: &str,
    but: &[NxfsError],
    ctx: &str,
) -> usize {
    let mut gone = 0;
    let root = v.root().unwrap();
    // (One by one: what comes before damaged names can be listed.)
    let (mut names, mut at) = (Vec::new(), 0);
    loop {
        match v.readdir(root, at, 1) {
            Ok(mut one) => match one.pop() {
                Some(e) => {
                    at = e.next;
                    names.push(e);
                }
                None => break,
            },
            Err(why) if but.contains(&why) => break,
            Err(why) => panic!("{ctx}: {why:?}"),
        }
    }
    names.retain(|e| e.name.starts_with(with.as_bytes()));
    names.retain(|e| ![&b"."[..], b"..", b"lost+found"].contains(&&e.name[..]));
    for e in names {
        match v.unlink(root, &e.name) {
            Ok(()) => gone += 1,
            Err(why) => {
                let name = String::from_utf8_lossy(&e.name);
                assert!(but.contains(&why), "{ctx}: {name}: {why:?}");
            }
        }
    }
    gone
}

/// Every node that can be read without the key: tree, block.
fn nodes(v: &mut Volume<MemoryDisk>) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for tree in [ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE, FIRST_SUBVOL] {
        let each = &mut |b, _: &_| {
            out.push((tree, b));
            Ok(())
        };
        v.store.walk(tree, each).unwrap();
    }
    out
}

/// REPAIR 6, tests 3 and 7: each node in turn is damaged, then come a repair, a salvage,
/// and much new data after both.
#[test]
fn each_node_damaged_beside_a_locked_subvolume() {
    let mut s = sample(false);
    let all = nodes(&mut s.f.v);
    let (mut opened, mut whole) = (0, 0);
    for &(tree, node) in &all {
        let ctx = format!("node {node} of tree {tree}");
        let mut dev = s.disk.clone();
        dev.write_block(node, &[0; BLOCK]).unwrap();
        let Ok(mut v) = mount(dev) else {
            assert!(tree < FIRST_SUBVOL, "{ctx}: no mount");
            continue;
        };
        opened += 1;
        for (round, opts) in [RepairOptions::default(), SALVAGE].into_iter().enumerate() {
            let _ = v.repair(opts);
            use_space(&mut v, round);
            s.assert_untouched(&mut v, &ctx);
            s.read(&mut v, FIRST_SUBVOL, &ctx);
        }
        let mut v = mount(v.into_dev()).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        s.assert_untouched(&mut v, &ctx);
        // (The item of the subvolume can have been in this node.)
        if v.crypt_unlock(s.enc, &s.f.key).is_ok() {
            whole += 1;
            assert_eq!(s.read(&mut v, s.enc, &ctx), 12, "{ctx}");
        } else {
            assert_eq!(tree, ROOT_TREE, "{ctx}: cannot be unlocked");
        }
    }
    std::println!(
        "{} nodes, {opened} mounts, {whole} times unlocked",
        all.len()
    );
    assert!(all.len() > 20 && opened + 10 > all.len() && whole + 3 > opened);
}

/// The same beside one that is being deleted: here nothing has to stay, but the deletion
/// must take nothing with it, and all space comes back.
#[test]
fn each_node_damaged_beside_a_half_deleted_encrypted_subvolume() {
    let mut s = sample(true);
    let all = nodes(&mut s.f.v);
    let mut opened = 0;
    for &(tree, node) in &all {
        let ctx = format!("node {node} of tree {tree}");
        let mut dev = s.disk.clone();
        dev.write_block(node, &[0; BLOCK]).unwrap();
        let Ok(mut v) = mount(dev) else {
            continue;
        };
        opened += 1;
        for (round, opts) in [RepairOptions::default(), SALVAGE].into_iter().enumerate() {
            let before = s.read(&mut v, FIRST_SUBVOL, &ctx);
            let _ = v.repair(opts);
            use_space(&mut v, round);
            let _ = v.reclaim(u64::MAX);
            use_space(&mut v, 2 + round);
            let after = s.read(&mut v, FIRST_SUBVOL, &ctx);
            assert!(
                after >= before,
                "{ctx}: {before} files before, {after} after"
            );
        }
        if tree == FIRST_SUBVOL {
            assert!(v.list_subvols().unwrap().iter().all(|l| l.id != s.enc));
            // (The new files have left no room for a copy.)
            delete_files(&mut v, "use", &[], &ctx);
            v.reclaim(u64::MAX).unwrap();
            v.repair(SALVAGE).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            assert_idle(&v.repair(SALVAGE).unwrap(), &ctx);
        }
    }
    assert!(opened + 10 > all.len(), "{opened} of {}", all.len());
}

/// REPAIR 6, test 4: the power goes at each write of a salvage, then the volume is used,
/// and the salvage is done again.
#[test]
fn a_cut_salvage_beside_a_locked_subvolume() {
    let mut s = sample(false);
    let hit = leaves(&mut s.f.v, FIRST_SUBVOL);
    let hit = hit[hit.len() / 2].0;
    let mut hurt = s.disk.clone();
    hurt.write_block(hit, &[0; BLOCK]).unwrap();
    let run = |left: u64| {
        let dev = Cut {
            inner: hurt.clone(),
            left: u64::MAX,
        };
        let mut v = mount(dev).unwrap();
        v.store.dev.left = left;
        Volume::<MemoryDisk>::test_set_salvage_batch_items(100);
        let _ = v.repair(SALVAGE);
        Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
        let used = left - v.store.dev.left;
        (v.into_dev().inner, used)
    };
    let (_, writes) = run(1 << 40);
    let step = if cfg!(debug_assertions) { 9 } else { 1 };
    for n in (0..=writes).step_by(step) {
        let ctx = format!("cut after {n} of {writes} writes");
        let mut v = mount(run(n).0).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        s.assert_untouched(&mut v, &ctx);
        use_space(&mut v, 0);
        s.assert_untouched(&mut v, &ctx);
        v.repair(SALVAGE).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        use_space(&mut v, 1);
        s.assert_untouched(&mut v, &ctx);
        v.crypt_unlock(s.enc, &s.f.key).unwrap();
        assert_eq!(s.read(&mut v, s.enc, &ctx), 12, "{ctx}");
        s.read(&mut v, FIRST_SUBVOL, &ctx);
    }
}

/// REPAIR 6, test 5: the volume is full. Afterwards the plain files and the locked
/// subvolume can be deleted, and nothing is left.
#[test]
fn a_salvage_of_a_full_volume_beside_a_locked_subvolume() {
    let s = sample(false);
    let mut v = mount(s.disk.clone()).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"full", 0o644).unwrap();
    let mut at = 0;
    while v.write_at(f, at, &[1; BLOCK]).is_ok() {
        at += 2 * B;
    }
    down_to_the_floor(&mut v, f);
    v.sync().unwrap();
    let all: Vec<u64> = leaves(&mut v, FIRST_SUBVOL).iter().map(|l| l.0).collect();
    let disk = v.into_dev();
    let step = if cfg!(debug_assertions) {
        all.len() / 6
    } else {
        1
    };
    let (mut no_room, mut stuck) = (0, 0);
    for hit in all.iter().step_by(step) {
        let ctx = format!("leaf {hit}");
        let mut dev = disk.clone();
        dev.write_block(*hit, &[0; BLOCK]).unwrap();
        let mut v = mount(dev).unwrap();
        // (There can be too little room for the copy. Then it says so.)
        let done = v.repair(SALVAGE);
        assert!(
            done.is_ok() || done.as_ref().err() == Some(&NxfsError::NoSpace),
            "{ctx}: {done:?}"
        );
        s.assert_untouched(&mut v, &ctx);
        // Without room, whatever can be deleted goes first: the locked one and each file
        // that has nothing in the damaged leaf. That must be enough.
        if done.is_err() {
            no_room += 1;
            v.delete_subvol(s.enc)
                .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            v.reclaim(u64::MAX).unwrap();
            if v.root().is_err() || delete_files(&mut v, "", &[NxfsError::Corrupted], &ctx) == 0 {
                // The root folder itself is damaged. Then no file can be deleted, and all
                // that REPAIR 4 says is that the volume stays as it is.
                stuck += 1;
                continue;
            }
            let _ = v.reclaim(u64::MAX);
            v.repair(SALVAGE).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
        }
        delete_files(&mut v, "", &[], &ctx);
        v.reclaim(u64::MAX).unwrap();
        if done.is_ok() {
            s.assert_untouched(&mut v, &ctx);
            v.delete_subvol(s.enc).unwrap();
            v.reclaim(u64::MAX).unwrap();
        }
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.after.ok(), "{ctx}: {log:#?}");
        assert!(v.statfs().1 < 200, "{ctx}: {:?}", v.statfs());
    }
    std::println!("{no_room} salvages without room, {stuck} without a root folder");
    assert!(no_room > stuck && no_room > 2);
}

/// REPAIR 6, test 6: a node cannot be read once, twice or for a while. Nothing is given
/// up for that, neither of the plain subvolume nor of the locked one.
#[test]
fn read_errors_beside_a_locked_subvolume() {
    let mut s = sample(false);
    let all = nodes(&mut s.f.v);
    for &(tree, node) in &all {
        for times in [1, 2, 1000] {
            let ctx = format!("node {node} of tree {tree}, {times} errors");
            let dev = Flaky::new(s.disk.clone());
            let faults = dev.faults.clone();
            let Ok(mut v) = mount(dev) else {
                panic!("{ctx}: no mount");
            };
            faults.borrow_mut().blocks.push((node, times));
            for opts in [RepairOptions::default(), SALVAGE] {
                if let Ok(log) = v.repair(opts) {
                    assert!(log.lost.is_empty(), "{ctx}: {log:#?}");
                }
            }
            faults.borrow_mut().blocks.clear();
            s.assert_untouched(&mut v, &ctx);
            let mut v = mount(v.into_dev()).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            assert_eq!(s.read(&mut v, FIRST_SUBVOL, &ctx), 12, "{ctx}");
            v.crypt_unlock(s.enc, &s.f.key).unwrap();
            assert_eq!(s.read(&mut v, s.enc, &ctx), 12, "{ctx}");
        }
    }
}
