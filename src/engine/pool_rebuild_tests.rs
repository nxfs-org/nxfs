// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A rebuild goes on past blocks that have no good copy left, and says which
//! (POOLS.md 8).

use super::super::super::crypt::MasterKey;
use super::super::super::crypt_store_tests::create_enc_root;
use super::super::super::crypt_tests::{test_keyfile_slot, test_recovery_slot};
use super::super::super::format::{EXTENT_TREE, FIRST_SUBVOL, Key, ROOT_TREE, T_EXTENT, T_SUBVOL};
use super::super::super::fs::{FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, InodeRef, RepairOptions};
use super::super::super::node::Body;
use super::super::super::pool_test_help::without;
use super::super::super::store::{BackRef, ExtentItem};
use super::*;
use crate::format::node::seal_node;
use crate::storage::crc32c;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};
const FOREVER: u32 = u32::MAX;

/// How a block is damaged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Harm {
    None,
    Wrong,
    Unreadable,
}
const HARMS: [Harm; 3] = [Harm::None, Harm::Wrong, Harm::Unreadable];

fn harm(d: &FaultDisk, at: u64, how: Harm) {
    match how {
        Harm::None => {}
        Harm::Wrong => {
            let mut d = d.clone();
            d.write_block(at, &[0xaa ^ at as u8; BLOCK_SIZE]).unwrap();
            d.flush().unwrap();
        }
        Harm::Unreadable => {
            d.bad.borrow_mut().insert(at, FOREVER);
        }
    }
}

fn save(v: &mut Vol, name: &str, data: &[u8]) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    assert_eq!(v.write_at(f, 0, data).unwrap(), data.len());
    f
}

fn load(v: &mut Vol, name: &str) -> Result<Vec<u8>> {
    let root = v.root()?;
    let f = v.lookup(root, name.as_bytes())?;
    let mut b = vec![0u8; v.getattr(f)?.size as usize];
    let n = v.read_at(f, 0, &mut b)?;
    assert_eq!(n, b.len());
    Ok(b)
}

/// The blocks that hold the data of `f`, with those of its extents that are
/// padding.
fn data_blocks(v: &mut Vol, f: InodeRef) -> Vec<u64> {
    let maps = v.extent_maps();
    let mine = |br: &BackRef| matches!(br, BackRef::Data { ino, .. } if *ino == f.ino);
    let mine = maps.data_extents.iter().filter(|(_, (_, br))| mine(br));
    mine.flat_map(|(&s, &(l, _))| s..s + l).collect()
}

/// Every block with a checksum, and its checksum.
fn checksummed(v: &mut Vol) -> Vec<(u64, u32)> {
    let maps = v.extent_maps();
    let all = maps.data_extents.iter().flat_map(|(&s, &(l, _))| s..s + l);
    all.filter_map(|b| v.csum_get(b).unwrap().map(|c| (b, c)))
        .collect()
}

fn leaves(v: &mut Vol, tree: u64) -> Vec<u64> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            if let Body::Leaf(_) = &n.body {
                out.push(b);
            }
            Ok(())
        })
        .unwrap();
    out
}

/// The blocks without a good copy, as the volume tells them.
fn lost_of(v: &Vol) -> Vec<u64> {
    let all = v.lost_blocks();
    all.into_iter().flat_map(|(s, l)| s..s + l).collect()
}

/// Put a new disk in member `m`'s place, which is dead.
fn replaced(disks: &[FaultDisk], m: usize) -> (Vec<FaultDisk>, Vol) {
    let mut after = disks.to_vec();
    after[m] = FaultDisk::new_with_cut(disks[m].total_blocks() as usize, Rc::clone(&disks[m].cut));
    // (It had another use before.)
    for b in 0..after[m].total_blocks() {
        after[m].write_block(b, &[0x5a; BLOCK_SIZE]).unwrap();
    }
    let mut devs = some(disks);
    devs[m] = None;
    let mut v = open(&devs, true);
    v.replace_member(m as u16, after[m].clone(), [0x21; 16])
        .unwrap();
    (after, v)
}

/// The members without `m`, only to be read.
fn read_without(disks: &[FaultDisk], m: usize) -> Vol {
    let mut devs = some(disks);
    devs[m] = None;
    Volume::mount_pool(here(&devs), true, T0).unwrap()
}

/// Every block allocated for a node, and the tree it is for.
fn nodes(v: &mut Vol) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut key = Key::new(0, 0, 0);
    while let Some((k, item)) = v.store.seek_ge(EXTENT_TREE, &key).unwrap() {
        key = Key::new(k.objectid, k.ty, k.offset + 1);
        if k.ty == T_EXTENT
            && let BackRef::Meta { owner, .. } = ExtentItem::decode(&k, &item).unwrap().backref
        {
            out.extend((k.objectid..k.objectid + k.offset).map(|b| (b, owner)));
        }
    }
    out
}

fn rebuild(v: &mut Vol) -> Result<()> {
    for _ in 0..10_000 {
        if v.rebuild(64)?.done {
            return Ok(());
        }
    }
    panic!("the rebuild does not end");
}

/// All that is on the members is right, but for the rows, or copies, of the blocks in
/// `lost`.
fn right_but(v: &mut Vol, lost: &[u64], context: &str) {
    let row = |&b: &u64| match v.store.dev.rz_pos(b) {
        Some(z) => v.store.dev.rz_row_blocks(&z),
        None => vec![b],
    };
    let lost: Vec<u64> = lost.iter().flat_map(row).collect();
    right_but_for(v, &lost, "", context);
}

fn right_but_for(v: &mut Vol, lost: &[u64], at_most: &str, context: &str) {
    let mut bad = bad_copies(v);
    let is = |p: &String, b: &u64| p.contains(&alloc::format!("block {b} {at_most}"));
    bad.retain(|p| !lost.iter().any(|b| is(p, b)));
    assert!(bad.is_empty(), "{context}: {bad:#?}");
}

/// A pool with one member more, which has nothing. (The chunks are not wider for it, so
/// each of the others can go.)
fn with_a_spare(p: &Profile) -> (Vec<FaultDisk>, Vol) {
    let disks = FaultDisk::group(p.members + 1, MEMBER_BLOCKS);
    let mut v = setup_volume(p, false, &disks[..p.members]);
    save(&mut v, "first", &[1; BLOCK_SIZE]);
    v.sync().unwrap();
    v.add_member(disks[p.members].clone(), [0x80; 16]).unwrap();
    (disks, v)
}

/// One block that is lost anyway must not keep all the others from getting their
/// redundancy back: data and nodes, wrong and unreadable, in each profile.
#[test]
fn a_rebuild_goes_on_past_a_block_without_a_good_copy() {
    for (p, lost) in redundant() {
        for how in [Harm::Wrong, Harm::Unreadable] {
            for node in [false, true] {
                let context = alloc::format!("{} {how:?} node {node}", p.name);
                let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
                let mut v = setup_volume(&p, false, &disks);
                let mut want = Namespace::new();
                for i in 0..80 {
                    // (No two blocks alike: the parity of two that are is zeros,
                    // and then even a parity that was cleared is right.)
                    let data = bytes(&mut Rng(i + 1), 3 * BLOCK_SIZE + i as usize);
                    put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
                }
                v.sync().unwrap();
                let root = v.root().unwrap();
                let f = v.lookup(root, b"f2").unwrap();
                let hit = if node {
                    leaves(&mut v, FIRST_SUBVOL)[1]
                } else {
                    data_blocks(&mut v, f)[0]
                };
                // The first holder dies, and with the harm there is one more
                // failure than the profile survives.
                let mut others = v.store.dev.holders(hit);
                let (dead, place) = others.remove(0);
                if let Some(z) = v.store.dev.rz_pos(hit) {
                    // (That was a parity. The block's own column comes first.)
                    others.swap(0, z.p + z.col - 1);
                }
                others.truncate(lost);
                let hurt = others;
                v.unmount().unwrap();
                for &(m, at) in &hurt {
                    harm(&disks[m], at, how);
                }
                let (disks, mut v) = replaced(&disks, dead);
                rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                assert_eq!(state(&v, dead), MemberState::Online, "{context}");
                assert_eq!(lost_of(&v), [hit], "{context}");
                // What the new disk had there from its other use is gone.
                let mut now = [0u8; BLOCK_SIZE];
                disks[dead].read_block(place, &mut now).unwrap();
                assert!(now != [0x5a; BLOCK_SIZE], "{context}");
                assert_eq!(v.rebuild(1).unwrap().lost, 1, "{context}");
                right_but(&mut v, &[hit], &context);
                drop(v);
                // Then the member goes that has the damage.
                let mut v = read_without(&disks, hurt[0].0);
                let mut bad = 0;
                for (name, data) in &want {
                    let name = core::str::from_utf8(name).unwrap();
                    match load(&mut v, name) {
                        Ok(got) => assert!(got == *data, "{context}: {name} is wrong"),
                        Err(_) => bad += 1,
                    }
                }
                let most = if node { want.len() - 1 } else { 2 };
                assert!((1..=most).contains(&bad), "{context}: {bad} files are bad");
            }
        }
    }
}

/// What can be told of a RAID-Z row in which some positions are damaged, and one
/// is not there: the blocks that are lost. (Padding is zeros: what is lost of it costs
/// nothing.)
fn lost_of_row(harms: &[Harm], gone: Option<usize>, p: usize, crcs: &[Option<u32>]) -> Vec<usize> {
    let bad = |k: usize| harms[k] != Harm::None || gone == Some(k);
    let cols = (0..crcs.len()).filter(|&c| bad(p + c) && crcs[c].is_some());
    let cols: Vec<usize> = cols.collect();
    let parity = (0..p).filter(|&k| !bad(k)).count();
    if cols.len() <= parity {
        return Vec::new();
    }
    cols
}

fn combinations(n: usize) -> impl Iterator<Item = Vec<Harm>> {
    (0..HARMS.len().pow(n as u32)).map(move |mut x| {
        let next = |_| {
            let h = HARMS[x % HARMS.len()];
            x /= HARMS.len();
            h
        };
        (0..n).map(next).collect()
    })
}

/// Every combination of damage in a row, with and without padding, and each
/// position on the member that is rebuilt (or, with `moved`, removed).
fn rows(moved: bool) {
    let raidz = |p: &Profile| matches!(p.profile, PROFILE_RAIDZ1 | PROFILE_RAIDZ2);
    let (mut runs, mut losses, mut padding, mut checked) = (0, 0, 0, 0);
    for p in profiles().into_iter().filter(raidz) {
        for len in [BLOCK_SIZE, 2 * BLOCK_SIZE] {
            let (disks, mut v) = if moved {
                with_a_spare(&p)
            } else {
                grown(&p, 0)
            };
            let data: Vec<u8> = (0..len).map(|i| (i * 7 + i / 256) as u8).collect();
            let f = save(&mut v, "a", &data);
            let other = vec![0x33u8; 5 * BLOCK_SIZE];
            save(&mut v, "b", &other);
            v.sync().unwrap();
            let b = data_blocks(&mut v, f)[0];
            let z = v.store.dev.rz_pos(b).unwrap();
            let places = v.store.dev.holders(b);
            let row = v.store.dev.rz_row_blocks(&z);
            assert_eq!(row[0], b);
            let crcs: Vec<_> = row.iter().map(|&b| v.csum_get(b).unwrap()).collect();
            assert_eq!(crcs[1].is_none(), len == BLOCK_SIZE);
            let all = checksummed(&mut v);
            v.unmount().unwrap();
            for to in 0..places.len() {
                for (i, harms) in combinations(places.len()).enumerate() {
                    if !moved && harms[to] != Harm::None {
                        continue; // it is dead
                    }
                    if moved && places.len() > 3 && i % 5 != to {
                        continue; // (some of the many)
                    }
                    let context = alloc::format!("{} {len} position {to}: {harms:?}", p.name);
                    let disks: Vec<FaultDisk> = disks.iter().map(FaultDisk::fork).collect();
                    for (&(m, at), &how) in places.iter().zip(&harms) {
                        harm(&disks[m], at, how);
                    }
                    let m = places[to].0;
                    let (disks, mut v) = if moved {
                        let mut v = open(&restarted(&disks), false);
                        remove(&mut v, m as u16).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                        (without(&disks, m), v)
                    } else {
                        let (disks, mut v) = replaced(&disks, m);
                        rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                        (disks, v)
                    };
                    let gone = (!moved).then_some(to);
                    let lost = lost_of_row(&harms, gone, z.p, &crcs);
                    let lost: Vec<u64> = lost.iter().map(|&c| row[c]).collect();
                    assert_eq!(lost_of(&v), lost, "{context}");
                    runs += 1;
                    losses += usize::from(!lost.is_empty());
                    padding += usize::from(crcs[1].is_none() && harms[z.p + 1] == Harm::Unreadable);
                    let good = |v: &mut Vol, what: &str| {
                        for &(b, c) in &all {
                            let got = v.store.read_verified(b, c);
                            assert_eq!(
                                got.is_err(),
                                lost.contains(&b),
                                "{context}, {what}: block {b}"
                            );
                        }
                    };
                    good(&mut v, "after");
                    assert!(load(&mut v, "b") == Ok(other.clone()), "{context}");
                    if lost.is_empty() {
                        assert!(load(&mut v, "a") == Ok(data.clone()), "{context}");
                        // All redundancy is there again.
                        right_but(&mut v, &[], &context);
                        drop(v);
                        for k in 0..disks.len() {
                            let mut v = read_without(&disks, k);
                            good(&mut v, &alloc::format!("without {k}"));
                        }
                        checked += 1;
                        continue;
                    }
                    // A scrub heals nothing from what is lost. If everything can be read,
                    // it makes parity that fits, so that the other blocks are safe.
                    v.scrub().unwrap();
                    good(&mut v, "after a scrub");
                    if !harms.contains(&Harm::Unreadable) {
                        right_but_for(&mut v, &lost, "on member", &context);
                    }
                }
            }
        }
    }
    assert!(
        runs > 100 && losses > 20 && padding > 20 && checked > 20,
        "{runs} {losses} {padding} {checked}"
    );
}

#[test]
fn a_rebuilt_row_is_right_or_known_to_be_lost() {
    rows(false);
}

#[test]
fn a_moved_row_is_right_or_known_to_be_lost() {
    rows(true);
}

/// Nor does the parity of an outdated member say what was in padding: nothing
/// shows that it is right.
#[test]
fn outdated_parity_does_not_fill_padding() {
    let raidz1 = |p: &Profile| p.profile == PROFILE_RAIDZ1;
    for p in profiles().into_iter().filter(raidz1) {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let f = save(&mut v, "a", &[9u8; BLOCK_SIZE]);
        v.sync().unwrap();
        let b = data_blocks(&mut v, f)[0];
        let places = v.store.dev.holders(b);
        let ((away, parity), (m, pad)) = (places[0], places[2]);
        v.unmount().unwrap();
        let mut some = restarted(&disks);
        some[away] = None;
        let mut v = open(&some, true);
        save(&mut v, "later", &[1; 100]);
        v.unmount().unwrap();
        harm(&disks[away], parity, Harm::Wrong);
        harm(&disks[m], pad, Harm::Unreadable);
        let mut v = open(&restarted(&disks), false);
        assert!(is_behind(state(&v, away)), "{}", p.name);
        rebuild(&mut v).unwrap();
        assert_eq!(lost_of(&v), [], "{}", p.name);
        for (m, at, want) in [(m, pad, 0), (away, parity, 9)] {
            let mut got = [1u8; BLOCK_SIZE];
            disks[m].read_block(at, &mut got).unwrap();
            assert!(got == [want; BLOCK_SIZE], "{}: {want} {}", p.name, got[0]);
        }
    }
}

/// Nodes that no tree has: a salvage leaves the old tree's while an encrypted
/// subvolume is locked. A pool with them must still get its second copy back,
/// and no file is lost with them.
#[test]
fn a_rebuild_goes_on_past_nodes_that_no_tree_has() {
    let p = profiles()[1].clone();
    for how in [Harm::Wrong, Harm::Unreadable] {
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        // (Without data: a salvage marks what is lost of it, which is damage.)
        for i in 0..60 {
            save(&mut v, &alloc::format!("f{i}"), &[]);
        }
        let slots = [test_recovery_slot(1), test_keyfile_slot(2)];
        v.crypt_create(b"vault", &MasterKey::from_bytes(&[3; 32]).unwrap(), &slots)
            .unwrap();
        let b = leaves(&mut v, FIRST_SUBVOL)[1];
        let places = v.store.dev.holders(b);
        v.unmount().unwrap();
        for &(m, at) in &places {
            harm(&disks[m], at, Harm::Wrong);
        }
        let mut v = open(&restarted(&disks), false);
        let log = v.repair(SALVAGE).unwrap();
        // Of the old tree only the damaged node is left: nobody can tell what
        // it was.
        let leaks = log.after.problems.iter().map(|p| p.to_string());
        let leaks: Vec<_> = leaks.filter(|p| p.contains("no live node")).collect();
        let kept = alloc::format!("meta extent {b}: no live node (leak)");
        assert_eq!(leaks, [kept], "{log:#?}");
        assert_eq!(log.after.problems.len(), 1, "{log:#?}");
        assert_eq!(log.after.count(crate::engine::fsck::Severity::Leak), 1);
        v.unmount().unwrap();
        harm(&disks[places[0].0], places[0].1, how);
        let (disks, mut v) = replaced(&disks, 1);
        assert_eq!(rebuild(&mut v), Ok(()), "{how:?}: {:#?}", log.actions);
        assert_eq!(lost_of(&v), [b]);
        assert_eq!(v.scrub().unwrap().unrecoverable, 1);
        right_but(&mut v, &[b], "after it");
        v.unmount().unwrap();
        let mut v = read_without(&disks, 0);
        let there = (0..60).filter(|i| load(&mut v, &alloc::format!("f{i}")).is_ok());
        assert!(there.count() > 20);
    }
}

/// The same with nodes that are whole: what a salvage left that was cut off, and
/// a tree that nothing refers to any more. They are copied, and a scrub finds
/// nothing wrong. A repair frees them, but not while an encrypted subvolume is locked.
#[test]
fn leftover_nodes_are_rebuilt_and_freed() {
    let mirrored = |p: &(Profile, usize)| p.0.profile == PROFILE_MIRROR2;
    for (p, _) in redundant().into_iter().filter(mirrored) {
        for cut_off in [false, true] {
            let context = alloc::format!("{} {cut_off}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let sv = v.snapshot(b"gone", false).unwrap();
            for (id, c) in [(sv, 'g'), (FIRST_SUBVOL, 'f')] {
                v.select_subvol(id).unwrap();
                for i in 0..60u8 {
                    save(&mut v, &alloc::format!("{c}{i}"), &[i + 1; 100]);
                }
            }
            let slots = [test_recovery_slot(1), test_keyfile_slot(2)];
            let vault = v
                .crypt_create(b"vault", &MasterKey::from_bytes(&[3; 32]).unwrap(), &slots)
                .unwrap();
            let mut old = Vec::new();
            let mut dead = p.members - 1;
            if cut_off {
                let b = leaves(&mut v, FIRST_SUBVOL)[1];
                let places = v.store.dev.holders(b);
                v.unmount().unwrap();
                for &(m, at) in &places {
                    harm(&disks[m], at, Harm::Wrong);
                }
                let mut v = open(&restarted(&disks), false);
                Vol::test_stop_salvage_after_batch(true);
                assert!(v.repair(SALVAGE).is_err());
                Vol::test_stop_salvage_after_batch(false);
                dead = places[1].0;
            } else {
                v.sync().unwrap();
                old = leaves(&mut v, sv);
                assert!(old.len() > 1);
                v.store.begin().unwrap();
                let key = Key::new(sv, T_SUBVOL, 0);
                assert!(v.store.delete(ROOT_TREE, &key).unwrap());
                v.store.commit((1, 0)).unwrap();
            }
            let (disks, mut v) = replaced(&disks, dead);
            assert_eq!(rebuild(&mut v), Ok(()), "{context}");
            assert_eq!(lost_of(&v).len(), usize::from(cut_off), "{context}");
            let scrub = v.scrub().unwrap();
            assert_eq!(scrub.unrecoverable, u64::from(cut_off), "{context}");
            for &b in &old {
                let mut got = Vec::new();
                for (m, at) in v.store.dev.holders(b) {
                    let mut buf = [0u8; BLOCK_SIZE];
                    disks[m].read_block(at, &mut buf).unwrap();
                    got.push(buf);
                }
                assert_eq!(got[0], got[1], "{context}");
            }
            if !cut_off {
                for locked in [true, false] {
                    if !locked {
                        v.crypt_unlock(vault, &slots[0].slot_key).unwrap();
                    }
                    let log = v.repair(RepairOptions::default()).unwrap();
                    for &b in &old {
                        let freed = alloc::format!("freed leaked extent ({b}, 1)");
                        let freed = log.actions.contains(&freed);
                        assert_eq!(freed, !locked, "{context}: {log:#?}");
                    }
                }
                let after = v.check().problems;
                let node = after.iter().map(|p| p.to_string());
                let left: Vec<_> = node.filter(|p| p.contains("no live node")).collect();
                assert!(left.is_empty(), "{context}: {left:#?}");
            }
        }
    }
}

/// An error that goes away is no damage. A rebuild can miss a block by it, and says so;
/// then a scrub finds it.
#[test]
fn a_transient_error_loses_nothing() {
    let mut rng = Rng(31);
    for (p, lost) in redundant() {
        for fails in [1, 2, 5, 24] {
            for moved in [false, true] {
                let context = alloc::format!("{} {fails} {moved}", p.name);
                let (disks, mut v) = if moved {
                    with_a_spare(&p)
                } else {
                    grown(&p, 0)
                };
                let mut want = Namespace::new();
                for i in 0..10 {
                    let data = bytes(&mut rng, 30_000);
                    put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
                }
                v.sync().unwrap();
                let root = v.root().unwrap();
                let f = v.lookup(root, b"f3").unwrap();
                let hits = [data_blocks(&mut v, f)[0], leaves(&mut v, FIRST_SUBVOL)[0]];
                let places = hits.map(|b| v.store.dev.holders(b));
                let dead = places[0][0].0;
                let limit = if moved { usize::MAX } else { lost };
                v.unmount().unwrap();
                let fail = |disks: &[FaultDisk]| {
                    for place in &places {
                        let others = place.iter().filter(|x| moved || x.0 != dead);
                        for &(m, at) in others.take(limit) {
                            disks[m].bad.borrow_mut().insert(at, fails);
                        }
                    }
                };
                let mut v = if moved {
                    let mut v = open(&restarted(&disks), false);
                    fail(&disks);
                    remove(&mut v, dead as u16).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                    v
                } else {
                    let (disks, mut v) = replaced(&disks, dead);
                    fail(&disks);
                    rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                    v
                };
                let told = lost_of(&v);
                for d in &disks {
                    d.bad.borrow_mut().clear();
                }
                same(&mut v, &want, &context);
                let scrub = v.scrub().unwrap();
                assert!(
                    scrub.bad == 0 || !told.is_empty(),
                    "{context}: {scrub:?} {told:?}"
                );
                assert_eq!(scrub.unrecoverable, 0, "{context}");
                same(&mut v, &want, &context);
                right_but(&mut v, &[], &context);
            }
        }
    }
}

/// The same without redundancy: one read that fails once must not cost a block that is
/// good a moment later. Of a member that is removed nothing is left to repair it from.
#[test]
fn a_read_that_fails_once_loses_nothing_in_a_removal() {
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(&profiles()[0], false, &disks[..1]);
    let data = bytes(&mut Rng(32), 4 * BLOCK_SIZE);
    let f = save(&mut v, "a", &data);
    v.sync().unwrap();
    let b = data_blocks(&mut v, f)[1];
    let (m, at) = v.store.dev.holders(b)[0];
    v.add_member(disks[1].clone(), [0x80; 16]).unwrap();
    disks[m].bad.borrow_mut().insert(at, 1);
    remove(&mut v, 0).unwrap();
    assert_eq!(lost_of(&v), []);
    assert_eq!(load(&mut v, "a"), Ok(data));
}

/// A device that does not read at all any more has no damaged blocks: the
/// rebuild stops, and goes on when it is back.
#[test]
fn a_device_that_is_gone_is_no_damage() {
    let mut rng = Rng(37);
    let mut gone = 0;
    for (p, lost) in redundant() {
        for at in [0, 10, 40, 100] {
            let context = alloc::format!("{} at {at}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut want = Namespace::new();
            for i in 0..10 {
                let data = bytes(&mut rng, 60_000);
                put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
            }
            v.unmount().unwrap();
            let (disks, mut v) = replaced(&disks, 0);
            // All but one too few.
            for d in &disks[1..=lost] {
                d.arm(Fault::Vanish, at);
            }
            let r = rebuild(&mut v);
            assert!(r.is_err() || !disks[1].fired(), "{context}");
            gone += usize::from(r.is_err());
            drop(v);
            let mut v = open(&restarted(&disks), false);
            finish_rebuild(&mut v, &context);
            assert_eq!(lost_of(&v), [], "{context}");
            same(&mut v, &want, &context);
            assert_eq!(v.scrub().unwrap().bad, 0, "{context}");
        }
    }
    assert!(gone > 10, "{gone}");
}

/// The same in a removal, whose member is the one that is gone: what could not be read
/// was not copied, and is when the member is back.
#[test]
fn a_member_that_is_gone_during_its_removal_is_no_damage() {
    let mut rng = Rng(38);
    let mut gone = 0;
    let single = (profiles()[0].clone(), 0);
    for (p, _) in redundant().into_iter().chain([single]) {
        for at in [0, 10, 40, 60, 80, 100, 150] {
            let context = alloc::format!("{} at {at}", p.name);
            let (disks, mut v) = with_a_spare(&p);
            let mut want = Namespace::new();
            for i in 0..10 {
                let data = bytes(&mut rng, 60_000);
                put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
            }
            v.sync().unwrap();
            disks[0].arm(Fault::Vanish, at);
            let r = remove(&mut v, 0);
            gone += usize::from(disks[0].fired());
            drop(v);
            let mut v = open(&restarted(&disks), false);
            if r.is_ok() {
                assert_eq!(v.members().len(), p.members, "{context}");
            } else {
                finish_rebuild(&mut v, &context);
                remove(&mut v, 0).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            }
            assert_eq!(lost_of(&v), [], "{context}");
            same(&mut v, &want, &context);
            right_but(&mut v, &[], &context);
        }
    }
    assert!(gone > 20, "{gone}");
}

/// The new member fails near the end of its rebuild, also in the commit that
/// makes it current: no later call says that the rebuild is done.
#[test]
fn a_rebuild_whose_member_failed_is_never_done() {
    for (p, _) in redundant() {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut Rng(5), 60_000)).unwrap();
        v.unmount().unwrap();
        let start = || {
            let run: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            let (run, v) = replaced(&run, 0);
            (run[0].clone(), v)
        };
        let mut met = 0;
        for fault in [Fault::Write, Fault::Flush, Fault::Vanish] {
            let (new, mut v) = start();
            new.reset_counts();
            rebuild(&mut v).unwrap();
            let all = new.io_count(fault);
            for at in all.saturating_sub(40)..all {
                let context = alloc::format!("{} {fault:?} {at} of {all}", p.name);
                let (new, mut v) = start();
                new.arm(fault, at);
                let first = rebuild(&mut v);
                assert!(new.fired(), "{context}");
                if state(&v, 0) == MemberState::Online {
                    continue; // it got its slot another way
                }
                assert!(first.is_err(), "{context}");
                for _ in 0..3 {
                    let r = v.rebuild(64);
                    assert!(r.is_err(), "{context}: {r:?}");
                }
                same(&mut v, &want, &context);
                met += 1;
            }
        }
        assert!(met > 10, "{}: {met}", p.name);
    }
}

/// `remove` goes on past data and nodes without a good copy.
#[test]
fn a_removal_goes_on_past_a_block_without_a_good_copy() {
    for (p, lost) in redundant() {
        for how in [Harm::Wrong, Harm::Unreadable] {
            for node in [false, true] {
                let context = alloc::format!("{} {how:?} node {node}", p.name);
                let (disks, mut v) = with_a_spare(&p);
                for i in 0..80u8 {
                    let data = vec![i + 1; 3 * BLOCK_SIZE];
                    save(&mut v, &alloc::format!("f{i}"), &data);
                }
                v.sync().unwrap();
                let root = v.root().unwrap();
                let f = v.lookup(root, b"f2").unwrap();
                let hit = if node {
                    leaves(&mut v, FIRST_SUBVOL)[1]
                } else {
                    data_blocks(&mut v, f)[0]
                };
                let places = v.store.dev.holders(hit);
                // (In a row, what is in its other columns can go with them.)
                let row = v.store.dev.rz_pos(hit);
                let row = row.map_or(vec![hit], |z| v.store.dev.rz_row_blocks(&z));
                let near: Vec<u8> = (0..80u8)
                    .filter(|i| {
                        let f = v.lookup(root, alloc::format!("f{i}").as_bytes()).unwrap();
                        data_blocks(&mut v, f).iter().any(|b| row.contains(b))
                    })
                    .collect();
                assert!(near.len() < 4);
                v.unmount().unwrap();
                // (On RAID-Z, from the last column down.)
                for &(m, at) in places.iter().rev().take(lost + 1) {
                    harm(&disks[m], at, how);
                }
                let mut v = open(&restarted(&disks), false);
                let gone = places[places.len() - 1].0;
                remove(&mut v, gone as u16).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                assert_eq!(lost_of(&v), row[row.len().saturating_sub(2)..], "{context}");
                v.unmount().unwrap();
                let left = without(&disks, gone);
                for m in 0..left.len() {
                    let mut v = read_without(&left, m);
                    let mut bad = Vec::new();
                    for i in 0..80u8 {
                        match load(&mut v, &alloc::format!("f{i}")) {
                            Ok(d) => assert!(d == vec![i + 1; 3 * BLOCK_SIZE], "{context}"),
                            Err(_) => bad.push(i),
                        }
                    }
                    if node {
                        assert!(bad.len() < 60, "{context}: {bad:?}");
                    } else {
                        assert!(bad.contains(&2), "{context} without {m}: {bad:?}");
                        let all = bad.iter().all(|i| near.contains(i));
                        assert!(all, "{context} without {m}: {bad:?} of {near:?}");
                    }
                }
            }
        }
    }
}

/// Copies that differ and have no checksum: a member that is rebuilt gets one of those
/// that the current members have, whatever it had itself. Nothing is lost by that.
#[test]
fn copies_that_differ_stay_what_they_are() {
    let p = profiles()[2].clone();
    assert_eq!(p.profile, PROFILE_MIRROR3);
    for away in [false, true] {
        for file_data in [false, true] {
            let disks = FaultDisk::group(3, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let root = v.root().unwrap();
            let f = save(&mut v, "a", &[7; BLOCK_SIZE]);
            if !file_data {
                v.fallocate(f, 0, 0, 4 * BLOCK_SIZE as u64).unwrap();
            }
            v.sync().unwrap();
            let all = data_blocks(&mut v, f);
            let b = if file_data {
                v.store.begin().unwrap();
                v.store.csum_clear(all[0], 1).unwrap();
                v.store.commit((1, 0)).unwrap();
                all[0]
            } else {
                *all.last().unwrap()
            };
            assert_eq!(v.csum_get(b), Ok(None));
            let places = v.store.dev.holders(b);
            v.unmount().unwrap();
            let (dead, at) = places[0];
            for (i, &(m, at)) in places.iter().enumerate() {
                let mut d = disks[m].clone();
                d.write_block(at, &[1 + (i as u8).min(1); BLOCK_SIZE])
                    .unwrap();
                d.flush().unwrap();
            }
            // Places 1 and 2 have 2, or 2 and 3.
            let mut d = disks[places[2].0].clone();
            d.write_block(places[2].1, &[3; BLOCK_SIZE]).unwrap();
            d.flush().unwrap();
            let (now, mut v) = if away {
                let mut d = disks[dead].clone();
                d.write_block(at, &[3; BLOCK_SIZE]).unwrap();
                d.flush().unwrap();
                let mut left = some(&disks);
                left[dead] = None;
                let mut v = open(&left, true);
                v.create(root, b"later", 0o644).unwrap();
                v.unmount().unwrap();
                (disks.clone(), open(&some(&disks), false))
            } else {
                replaced(&disks, dead)
            };
            rebuild(&mut v).unwrap();
            assert_eq!(lost_of(&v), [], "{away} {file_data}");
            let mut got = [0u8; BLOCK_SIZE];
            now[dead].read_block(at, &mut got).unwrap();
            assert_eq!(got, [2; BLOCK_SIZE]);
            assert_eq!(v.csum_get(b), Ok(None), "no checksum is made up");
        }
    }
}

/// A member that was away has the only good copy of a block: it is used.
#[test]
fn the_good_copy_of_an_outdated_member_is_kept() {
    for (p, lost) in redundant() {
        for how in [Harm::Wrong, Harm::Unreadable] {
            let context = alloc::format!("{} {how:?}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let data = vec![5u8; 2 * BLOCK_SIZE];
            let f = save(&mut v, "a", &data);
            v.sync().unwrap();
            let hit = data_blocks(&mut v, f)[0];
            let places = v.store.dev.holders(hit);
            v.unmount().unwrap();
            for k in 0..places.len() {
                let disks: Vec<FaultDisk> = disks.iter().map(FaultDisk::fork).collect();
                let away = places[k].0;
                let mut some = restarted(&disks);
                some[away] = None;
                let mut v = open(&some, true);
                save(&mut v, "later", &[1; 100]);
                v.unmount().unwrap();
                let others = places.iter().enumerate().filter(|x| x.0 != k);
                for (_, &(m, at)) in others.take(lost) {
                    harm(&disks[m], at, how);
                }
                let mut v = open(&restarted(&disks), false);
                assert!(is_behind(state(&v, away)));
                rebuild(&mut v).unwrap_or_else(|e| panic!("{context} {k}: {e:?}"));
                assert!(lost_of(&v).is_empty(), "{context} {k}");
                assert!(load(&mut v, "a") == Ok(data.clone()), "{context} {k}");
                let crc = v.csum_get(hit).unwrap().unwrap();
                assert!(
                    v.store
                        .read_verified(hit, crc)
                        .is_ok_and(|d| crc32c(&d) == crc)
                );
            }
        }
    }
}

/// The current members cannot read a node that is older than the absence of the
/// member that comes back: its copy is the pool's own, and is the last one. Also
/// when the rebuild goes on after another mount, when the stripe moves to another
/// member, and long after its last slot has gone from the others.
#[test]
fn an_old_node_that_only_the_returning_member_has_is_kept() {
    let mut met = 0;
    for name in ["mirror2", "mirror3"] {
        let p = profiles().into_iter().find(|p| p.name == name).unwrap();
        for (away, encrypted, how) in
            (0..p.members * 12).map(|i| (i % p.members, i / p.members % 2 == 1, i / p.members / 2))
        {
            let (harm_as, how) = (HARMS[1 + how % 2], how / 2);
            let moved = how == 2;
            let context = alloc::format!("{name} {away} {encrypted} {harm_as:?} {how}");
            let (disks, mut v) = grown(&p, usize::from(moved));
            for i in 0..200u8 {
                save(&mut v, &alloc::format!("f{i:03}"), &[i; 100]);
            }
            let (vault, key) = create_enc_root(&mut v, b"vault", 0x51, 3);
            v.sync().unwrap();
            let before = nodes(&mut v);
            // (One more commit that counts the member.)
            save(&mut v, "a", b"x");
            v.sync().unwrap();
            v.unmount().unwrap();
            let mut some = restarted(&disks);
            some[away] = None;
            let mut v = open(&some, true);
            for i in 0..if how == 1 { 80 } else { 1 } {
                save(&mut v, &alloc::format!("b{i}"), b"y");
                v.sync().unwrap();
            }
            let owner = if encrypted { vault } else { FIRST_SUBVOL };
            let mut old = nodes(&mut v);
            old.retain(|n| n.1 == owner && before.contains(n));
            let old = old[old.len() / 2].0;
            let places = v.store.dev.holders(old);
            v.unmount().unwrap();
            if !places.iter().any(|h| h.0 == away) {
                continue;
            }
            for &(m, at) in places.iter().filter(|h| h.0 != away) {
                harm(&disks[m], at, harm_as);
            }
            let mut v = open(&restarted(&disks), false);
            assert!(is_behind(state(&v, away)), "{context}");
            if moved {
                remove(&mut v, away as u16).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            } else {
                if !v.rebuild(8).unwrap().done {
                    drop(v);
                    v = open(&restarted(&disks), false);
                }
                rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            }
            assert!(lost_of(&v).is_empty(), "{context}");
            right_but(&mut v, &[], &context);
            for i in 0..200u8 {
                let have = load(&mut v, &alloc::format!("f{i:03}"));
                assert_eq!(have, Ok(vec![i; 100]), "{context}");
            }
            v.crypt_unlock(vault, &key).unwrap();
            assert_eq!(v.scrub().unwrap().unrecoverable, 0, "{context}");
            met += 1;
        }
    }
    assert!(met > 40, "{met}");
}

/// An outdated member has another node with the block, generation, owner and
/// level that the parent wants, plain or encrypted, from after the last commit that
/// it shares with the pool. It is never taken: the good one is copied, also if a
/// removal goes on, and if there is none, the node is lost, and does not look good
/// afterwards.
#[test]
fn a_node_of_an_outdated_member_is_never_taken() {
    let mirrored = |p: &Profile| matches!(p.profile, PROFILE_MIRROR2 | PROFILE_MIRROR3);
    for (p, _) in redundant().into_iter().filter(|x| mirrored(&x.0)) {
        let mut met = 0;
        for (away, moved, encrypted, how) in (0..p.members * 12).map(|i| {
            let x = i / p.members;
            (i % p.members, x % 2 == 1, x / 2 % 2 == 1, HARMS[x / 4])
        }) {
            let context = alloc::format!("{} {away} {moved} {encrypted} {how:?}", p.name);
            let (disks, mut v) = grown(&p, usize::from(moved));
            for i in 0..60u8 {
                save(&mut v, &alloc::format!("f{i}"), &[i + 1; 100]);
            }
            let (vault, key) = create_enc_root(&mut v, b"vault", 0x51, 3);
            v.unmount().unwrap();
            let mut some = restarted(&disks);
            some[away] = None;
            let mut v = open(&some, true);
            let before = nodes(&mut v);
            let root = v.root().unwrap();
            let f = v.lookup(root, b"f0").unwrap();
            v.setattr(f, Some(0o600), None, None, None, None).unwrap();
            if encrypted {
                v.crypt_unlock(vault, &key).unwrap();
                v.select_subvol(vault).unwrap();
                save(&mut v, "secret", b"x");
                v.select_subvol(FIRST_SUBVOL).unwrap();
            }
            v.sync().unwrap();
            let b = if encrypted {
                nodes(&mut v).iter().find(|n| n.1 == vault).unwrap().0
            } else {
                let all = leaves(&mut v, FIRST_SUBVOL);
                let new = |b: &u64| before.iter().all(|n| n.0 != *b);
                all.into_iter().find(new).unwrap()
            };
            let places = v.store.dev.holders(b);
            let Some(&(_, at)) = places.iter().find(|h| h.0 == away) else {
                continue;
            };
            v.unmount().unwrap();

            let other = places.iter().find(|h| h.0 != away).unwrap();
            let (mut good, mut old) = ([0u8; BLOCK_SIZE], [0u8; BLOCK_SIZE]);
            disks[other.0].read_block(other.1, &mut good).unwrap();
            old.copy_from_slice(&good);
            old[BLOCK_SIZE - 100] ^= 1;
            seal_node(&mut old);
            let mut d = disks[away].clone();
            d.write_block(at, &old).unwrap();
            d.flush().unwrap();
            for &(m, at) in places.iter().filter(|h| h.0 != away) {
                harm(&disks[m], at, how);
            }

            let mut v = open(&restarted(&disks), false);
            assert!(is_behind(state(&v, away)), "{context}");
            if moved {
                remove(&mut v, away as u16).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            } else {
                rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            }
            let lost = if how == Harm::None { vec![] } else { vec![b] };
            assert_eq!(lost_of(&v), lost, "{context}");
            right_but(&mut v, &lost, &context);
            let disks = here(&devices(&v));
            let mut now = Vec::new();
            for (m, at) in v.store.dev.holders(b) {
                let mut buf = [0u8; BLOCK_SIZE];
                if disks[m].read_block(at, &mut buf).is_ok() {
                    now.push(buf);
                }
            }
            assert!(!now.is_empty(), "{context}");
            for buf in now {
                assert!(buf != old, "{context}: the old node is there");
                assert_eq!(buf == good, how == Harm::None, "{context}");
            }
            let scrub = v.scrub().unwrap();
            assert_eq!(scrub.unrecoverable, lost.len() as u64, "{context}");
            met += 1;
        }
        assert!(met > 10, "{}: {met}", p.name);
    }
}

/// The user replaces a disk that is still good, for example by a larger one. What it has
/// is used until the new one has everything: the others can have damage that nobody has
/// seen. Every block of `bad` is damaged on the members `on`, which is too much without it.
#[test]
fn a_disk_that_is_replaced_still_gives_its_good_copies() {
    let shapes: [(u8, usize, &[usize]); 4] = [
        (PROFILE_MIRROR2, 2, &[0]),
        (PROFILE_MIRROR3, 3, &[0, 2]),
        (PROFILE_RAIDZ1, 3, &[0]),
        (PROFILE_RAIDZ2, 4, &[0, 3]),
    ];
    for (profile, n, on) in shapes {
        for how in [Harm::Wrong, Harm::Unreadable] {
            for everything in [false, true] {
                let ctx = format!("profile {profile}, {how:?}, everything {everything}");
                let p = Profile {
                    name: "",
                    profile,
                    members: n,
                };
                let disks = FaultDisk::group(n, MEMBER_BLOCKS);
                let mut v = setup_volume(&p, false, &disks);
                let mut rng = Rng(5);
                let data = bytes(&mut rng, 900_000);
                let f = save(&mut v, "file", &data);
                v.sync().unwrap();
                // All that has a proof, or only the data of the file.
                let mut hit = Vec::new();
                for b in data_blocks(&mut v, f) {
                    hit.extend(v.store.dev.holders(b));
                }
                if everything {
                    let own = v.store.volume_nodes().unwrap();
                    let own: Vec<u64> = own.nodes.iter().map(|n| n.block).collect();
                    let mut nodes: Vec<u64> = nodes(&mut v).iter().map(|n| n.0).collect();
                    nodes.extend(own);
                    for b in nodes {
                        hit.extend(v.store.dev.holders(b));
                    }
                }
                v.unmount().unwrap();
                let hit = || hit.iter().filter(|(m, _)| on.contains(m));
                // Without the old disk the data is lost.
                if !everything {
                    let forks: Vec<FaultDisk> = disks.iter().map(FaultDisk::fork).collect();
                    hit().for_each(|&(m, at)| harm(&forks[m], at, how));
                    let (_, mut v) = replaced(&forks, 1);
                    while !v.rebuild(1000).unwrap().done {}
                    assert!(!lost_of(&v).is_empty(), "{ctx}");
                }
                let mut v = open(&some(&disks), true);
                hit().for_each(|&(m, at)| harm(&disks[m], at, how));
                let new = FaultDisk::new_with_cut(MEMBER_BLOCKS, Rc::clone(&disks[0].cut));
                v.replace_member(1, new.clone(), [0x21; 16])
                    .unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                assert!(load(&mut v, "file").as_ref() == Ok(&data), "{ctx}: reading");
                assert!(v.take_replaced().is_empty());
                while !v.rebuild(64).unwrap().done {}
                assert_eq!(lost_of(&v), [], "{ctx}");
                let old = v.take_replaced();
                assert_eq!(old.len(), 1, "{ctx}");
                assert!(Rc::ptr_eq(&old[0].image, &disks[1].image));
                assert!(load(&mut v, "file").as_ref() == Ok(&data), "{ctx}");
                // The others have their copies back; what is on none of the chunks of the new
                // one only a scrub sees.
                let r = v.scrub().unwrap();
                assert_eq!(r.unrecoverable, 0, "{ctx}");
                assert_eq!(bad_copies(&mut v), Vec::<String>::new(), "{ctx}");
                let r = v.check();
                assert!(r.ok(), "{ctx}: {:#?}", r.problems);
                v.unmount().unwrap();
                let mut after = disks.clone();
                after[1] = new;
                for m in 0..n {
                    let mut v = read_without(&after, m);
                    assert!(load(&mut v, "file").as_ref() == Ok(&data), "{ctx}, no {m}");
                }
            }
        }
    }
}

/// One bitmap block is bad on the disk that stays, and the other disk of the mirror is
/// replaced: that one has the good copy until the new one has everything.
#[test]
fn a_bad_bitmap_block_does_not_stop_a_replacement() {
    let mut tried = 0;
    for (p, _) in redundant().iter().filter(|p| p.0.members == 2) {
        for how in [Harm::Wrong, Harm::Unreadable] {
            for i in 0.. {
                let context = format!("{} {how:?} bitmap {i}", p.name);
                let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
                let mut v = setup_volume(p, false, &disks);
                save(&mut v, "a", &[1; 90_000]);
                save(&mut v, "b", &[2; 90_000]);
                v.sync().unwrap();
                let maps = v.store.valid_bitmaps(0, u64::MAX).unwrap();
                let Some(&(b, _)) = maps.get(i) else {
                    break;
                };
                let at = v.store.dev.holders(b);
                let at = at.iter().find(|h| h.0 == 0).unwrap().1;
                v.unmount().unwrap();
                harm(&disks[0], at, how);
                let mut v = open(&some(&disks), false);
                let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
                v.replace_member(1, new, [9; 16])
                    .unwrap_or_else(|e| panic!("{context}: {e:?}"));
                let root = v.root().unwrap();
                v.unlink(root, b"a").unwrap();
                v.sync().unwrap();
                rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
                v.scrub().unwrap();
                assert_eq!(load(&mut v, "b").unwrap(), [2; 90_000], "{context}");
                let r = v.check();
                assert!(r.ok(), "{context}: {:#?}", r.problems);
                let disks: Vec<_> = devices(&v);
                v.unmount().unwrap();
                let mut v = open(&disks, false);
                let r = v.check();
                assert!(r.ok(), "{context}, again: {:#?}", r.problems);
                tried += 1;
            }
        }
    }
    assert!(tried >= 4, "{tried}");
}

/// One disk is away, one is dead and gets replaced, and a third one has bad blocks. In a
/// row that also has blocks which nothing proves, nothing can be computed now. When the
/// first disk is back, everything is there.
#[test]
fn a_rebuild_leaves_what_a_disk_that_is_away_can_save() {
    let p = &Profile {
        name: "raidz2 on 5",
        profile: PROFILE_RAIDZ2,
        members: 5,
    };
    for how in [Harm::Wrong, Harm::Unreadable] {
        for n in 0..60 {
            let (away, dead) = (n % 5, n / 5 % 4);
            let dead = (away + 1 + dead) % 5;
            let mut rest = (0..5).filter(|d| *d != away && *d != dead);
            let bad = rest.nth(n / 20).unwrap();
            let context = format!("{how:?}: {away} is away, {dead} is dead, {bad} is bad");
            let disks = FaultDisk::group(5, MEMBER_BLOCKS);
            let mut v = setup_volume(p, false, &disks);
            let mut at = Vec::new();
            let len = |i: usize| 5000 + 3000 * (i % 5);
            for i in 0..12 {
                let f = save(&mut v, &format!("{i}"), &vec![i as u8 + 1; len(i)]);
                at.extend(data_blocks(&mut v, f));
            }
            // (Some rows are free in part.)
            let root = v.root().unwrap();
            v.unlink(root, b"3").unwrap();
            v.sync().unwrap();
            v.reclaim(u64::MAX).unwrap();
            let on_bad = |b: &u64| {
                let all = v.store.dev.rz_pos(*b)?;
                let (m, at) = v.store.dev.holders(*b)[all.p + all.col];
                (m == bad).then_some(at)
            };
            let harmed: Vec<u64> = at.iter().filter_map(on_bad).collect();
            v.unmount().unwrap();
            for at in harmed {
                harm(&disks[bad], at, how);
            }
            let mut there = some(&disks);
            there[away] = None;
            there[dead] = None;
            let mut v = open(&there, true);
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            v.replace_member(dead as u16, new.clone(), [9; 16]).unwrap();
            let _ = rebuild(&mut v);
            v.unmount().unwrap();
            there[dead] = Some(new);
            there[away] = Some(disks[away].clone());
            let mut v = open(&there, true);
            for i in (0..12).filter(|i| *i != 3) {
                let got = load(&mut v, &format!("{i}"));
                assert!(got == Ok(vec![i as u8 + 1; len(i)]), "{context}: file {i}");
            }
            rebuild(&mut v).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            let r = v.scrub().unwrap();
            assert_eq!(r.unrecoverable, 0, "{context}: {r:?}");
            let r = v.scrub().unwrap();
            assert_eq!((r.unrecoverable, r.bad), (0, 0), "{context}: {r:?}");
        }
    }
}

/// A block that no file has cannot be read for a while, and the block of a file in the same
/// row is on the disk that gets replaced. When it can be read again, the file is there.
#[test]
fn a_rebuild_leaves_a_block_that_cannot_be_read_now() {
    let p = &Profile {
        name: "raidz1 on 3",
        profile: PROFILE_RAIDZ1,
        members: 3,
    };
    let mut lost = 0;
    for dead in 0..3 {
        for bad in (0..3).filter(|b| *b != dead) {
            let context = format!("{dead} is dead, {bad} is bad");
            let disks = FaultDisk::group(3, MEMBER_BLOCKS);
            let mut v = setup_volume(p, false, &disks);
            let (mut before, mut old) = (Vec::new(), Vec::new());
            let mut data = vec![7; 12 * BLOCK_SIZE];
            for i in 0..12 {
                let f = save(&mut v, &format!("{i}"), &data);
                before.extend(data_blocks(&mut v, f));
            }
            v.sync().unwrap();
            // (Some rows are free in part.)
            for n in [0, 3, 6, 9] {
                let (at, len) = (n * BLOCK_SIZE, BLOCK_SIZE);
                data[at..at + len].fill(0);
                for i in 0..12 {
                    let root = v.root().unwrap();
                    let f = v.lookup(root, format!("{i}").as_bytes()).unwrap();
                    let how = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
                    v.fallocate(f, how, at as u64, len as u64).unwrap();
                }
            }
            v.sync().unwrap();
            let used: Vec<u64> = checksummed(&mut v).iter().map(|c| c.0).collect();
            old.extend(before.iter().filter(|b| !used.contains(b)));
            let on_bad = |b: &u64| {
                let all = v.store.dev.rz_pos(*b)?;
                let (m, at) = v.store.dev.holders(*b)[all.p + all.col];
                (m == bad).then_some(at)
            };
            assert!(!old.is_empty());
            let harmed: Vec<u64> = old.iter().filter_map(on_bad).collect();
            v.unmount().unwrap();
            for &at in &harmed {
                harm(&disks[bad], at, Harm::Unreadable);
            }
            let mut there = some(&disks);
            there[dead] = None;
            let mut v = open(&there, true);
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            v.replace_member(dead as u16, new.clone(), [9; 16]).unwrap();
            let _ = rebuild(&mut v);
            lost += v.lost_blocks().len();
            v.unmount().unwrap();
            disks[bad].bad.borrow_mut().clear();
            there[dead] = Some(new);
            let mut v = open(&there, true);
            let r = v.scrub().unwrap();
            assert_eq!(r.unrecoverable, 0, "{context}: {r:?}");
            for i in 0..12 {
                let right = load(&mut v, &format!("{i}")) == Ok(data.clone());
                assert!(right, "{context}: file {i}");
            }
        }
    }
    assert!(lost > 0);
}
