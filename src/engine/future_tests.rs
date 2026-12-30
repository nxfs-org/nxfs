// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A volume of a version that does not exist yet (COMPATIBILITY 7, point 2). This one
//! works on it, checks it and repairs it, and the later one finds all that it had.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::crypt::CRYPT_FLAG_LZ4;
use super::crypt_store_tests::{create_enc_root, create_enc_root_flags, tamper, vol_features};
use super::format::*;
use super::fs::*;
use super::model_ops::{Model, apply, execute, generate, matches_model, setup_model};
use super::relink::change_slots;
use super::send::SendOptions;
use super::store::{BackRef, ExtentItem};
use super::tests::Rng;
use crate::error::NxfsError;
use crate::format::feature::FeatureSet;
use crate::format::items::subvol::SubvolMut;
use crate::storage::{BlockDevice, MemoryDisk, crc32c};

type Vol = Volume<MemoryDisk>;
type Items = BTreeMap<(u64, Key), Vec<u8>>;

const T: (u64, u32) = (7, 0);
const TOTAL: u64 = 32_768;
/// Where a slot has the features that anybody may ignore.
const COMPAT: usize = 112;
const LATER_FEATURE: u8 = 77;
const LATER_RECORD: u16 = 900;
const LATER_TREE: u64 = 20;
const LATER_ITEM: u8 = 200;
/// One that anybody may ignore.
const LATER_FLAG: u32 = 1 << 8;
const INODE_TAIL: [u8; 48] = [0xa7; 48];

fn at(tree: u64, id: u64, offset: u64) -> (u64, Key) {
    (tree, Key::new(id, LATER_ITEM, offset))
}

/// Items of types that are not known, a tree, and a longer item.
fn later_items(subvols: &[u64]) -> Items {
    let mut out = Items::new();
    for i in 0..700u64 {
        out.insert(at(LATER_TREE, i, i * 3), vec![i as u8; 40]);
    }
    let default = [&FIRST_SUBVOL.to_le_bytes()[..], b"new part"].concat();
    let key = Key::new(0, T_DEFAULT_SUBVOL, 0);
    out.insert((ROOT_TREE, key), default);
    for &id in subvols {
        out.insert(at(ROOT_TREE, id, 9), b"of a subvolume".to_vec());
        for offset in 0..3 {
            out.insert(at(id, ROOT_INO, offset), b"of the root folder".to_vec());
        }
    }
    out
}

fn all_inodes(v: &mut Vol, id: u64) -> Vec<(Key, Vec<u8>)> {
    let items = v.store.range(id, Key::MIN, Key::MAX, usize::MAX).unwrap();
    items.into_iter().filter(|i| i.0.ty == T_INODE).collect()
}

/// What the later version does.
fn write_as_later(v: &mut Vol, subvols: &[u64], items: &Items) {
    for &id in subvols {
        let inodes = all_inodes(v, id);
        tamper(v, |v| {
            for (k, mut b) in inodes {
                b.truncate(INODE_KNOWN);
                b.extend_from_slice(&INODE_TAIL);
                v.store.insert(id, k, &b).unwrap();
            }
            let k = Key::new(id, T_SUBVOL, 0);
            let mut b = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
            b.splice(176..176, *b"new part");
            b[104] = 184;
            let flags = get_u32(&b, 84);
            put_u32(&mut b, 84, flags | LATER_FLAG);
            v.store.insert(ROOT_TREE, k, &b).unwrap();
        });
    }
    tamper(v, |v| v.store.test_add_tree(LATER_TREE).unwrap());
    tamper(v, |v| {
        for ((tree, k), b) in items {
            v.store.insert(*tree, *k, b).unwrap();
        }
    });
}

/// Data of the tree of the later version: blocks of its own, and those of file `shared`.
struct Data {
    own: Vec<u64>,
    shared: Vec<u64>,
}

const OWN: [u8; BLOCK] = [0x5a; BLOCK];
const SHARED: [u8; BLOCK] = [0xc3; BLOCK];

fn references(v: &mut Vol, block: u64) -> u64 {
    let (k, item) = v.store.extent_containing(block).unwrap();
    assert!(block < k.objectid + k.offset);
    ExtentItem::decode(&k, &item).unwrap().refcount
}

fn later_data(v: &mut Vol, shared: InodeRef) -> Data {
    let mut out = Data {
        own: Vec::new(),
        shared: Vec::new(),
    };
    let (lo, hi) = (T_EXTENT_DATA, T_EXTENT_DATA + 1);
    let maps = v.store.range(
        FIRST_SUBVOL,
        Key::new(shared.ino, lo, 0),
        Key::new(shared.ino, hi, 0),
        usize::MAX,
    );
    tamper(v, |v| {
        let owner = BackRef::Data {
            subvol: LATER_TREE,
            ino: 1,
            offset: 0,
        };
        let (start, len) = v.store.alloc_data(3, None, owner).unwrap();
        for b in start..start + len {
            v.store.dev.write_block(b, &OWN).unwrap();
            v.store.csum_insert(b, &[crc32c(&OWN)]).unwrap();
            out.own.push(b);
        }
        for (_, b) in maps.unwrap() {
            let e = FileExtent::decode(&b).unwrap();
            let refs = references(v, e.disk_start);
            v.store.set_extent_refcount(e.disk_start, refs + 1).unwrap();
            out.shared.extend(e.disk_start..e.disk_start + e.disk_len);
        }
    });
    assert!(!out.own.is_empty() && !out.shared.is_empty());
    out
}

fn data_is_there(v: &mut Vol, data: &Data) {
    for (blocks, what) in [(&data.own, OWN), (&data.shared, SHARED)] {
        for &b in blocks {
            let crc = v.store.csum_get(b).unwrap().expect("a checksum");
            assert!(v.store.read_verified(b, crc).unwrap() == what);
            assert_eq!(references(v, b), 1);
        }
    }
}

fn change_as_later(dev: &mut MemoryDisk) {
    change_slots(dev, TOTAL, &|b| {
        let mut set = FeatureSet(b[COMPAT..COMPAT + 32].try_into().unwrap());
        set.insert(LATER_FEATURE);
        b[COMPAT..COMPAT + 32].copy_from_slice(&set.0);
        let mut at = usize::from(get_u16(b, 10));
        while get_u16(b, at) != 0 {
            at += 8 + (get_u32(b, at + 4) as usize).next_multiple_of(8);
        }
        put_u16(b, at, LATER_RECORD);
        (b[at + 2], b[at + 3]) = (0, 1);
        put_u32(b, at + 4, 5);
        b[at + 8..at + 13].copy_from_slice(b"later");
    });
}

/// The item of a subvolume has the part of the later version; its flags.
fn later_part(v: &mut Vol, id: u64) -> u32 {
    let k = Key::new(id, T_SUBVOL, 0);
    let b = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
    assert_eq!((b[104], &b[176..184]), (184, &b"new part"[..]), "{id}");
    get_u32(&b, 84)
}

/// What the later version finds. `old` are the inodes that it had written.
fn all_is_there(v: &mut Vol, subvols: &[u64], items: &Items, old: &BTreeMap<u64, Vec<u64>>) {
    for ((tree, k), b) in items {
        let now = v.store.get(*tree, k).unwrap();
        assert_eq!(now.as_ref(), Some(b), "{k:?} in tree {tree}");
    }
    let n = v.store.range(LATER_TREE, Key::MIN, Key::MAX, usize::MAX);
    assert_eq!(n.unwrap().len(), 700);
    for id in subvols {
        assert_ne!(later_part(v, *id) & LATER_FLAG, 0);
        let mut left = 0;
        for (k, b) in all_inodes(v, *id) {
            if old[id].contains(&k.objectid) {
                assert_eq!(b[INODE_KNOWN..], INODE_TAIL, "{k:?} in {id}");
                left += 1;
            }
        }
        assert!(left > 0, "no old file is left");
    }
    assert_eq!(v.store.record(LATER_RECORD).unwrap(), b"later");
    let slot = &v.store.slot_bytes;
    let set = FeatureSet(slot[COMPAT..COMPAT + 32].try_into().unwrap());
    assert!(set.has(LATER_FEATURE));
}

fn work(v: &mut Vol, model: &mut Model, rng: &mut Rng, steps: core::ops::Range<usize>) {
    for step in steps {
        let op = generate(model, rng, step);
        let r = execute(v, &op);
        if let Ok(effect) = r {
            apply(model, &op, effect);
        }
    }
    v.sync().unwrap();
    assert!(matches_model(v, model));
}

fn is_clean(v: &mut Vol, when: &str) {
    let r = v.check();
    assert!(r.ok(), "{when}: {:#?}", r.problems);
}

#[test]
fn a_volume_of_a_later_version_keeps_all_that_it_has() {
    for seed in 1..=3 {
        let mut rng = Rng(seed * 2 + 1);
        let mut v = vol_features(TOTAL, 4096, WITH_INLINE | WITH_LZ4);
        let batched = Durability::Batched {
            max_dirty_nodes: 50_000,
        };
        v.set_durability(batched).unwrap();
        let (enc, key) = create_enc_root_flags(&mut v, b"enc", 0x31, 0x32, CRYPT_FLAG_LZ4);
        let subvols = [FIRST_SUBVOL, enc];
        let mut snap = None;
        let mut models = Vec::new();
        v.crypt_unlock(enc, &key).unwrap();
        for &id in &subvols {
            v.select_subvol(id).unwrap();
            let mut m = setup_model(&mut v);
            work(&mut v, &mut m, &mut rng, 0..250);
            models.push(m);
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
        let root = v.root().unwrap();
        let doomed = v.create(root, b"doomed", 0o644).unwrap();
        let shared = v.create(root, b"shared", 0o644).unwrap();
        v.write_at(shared, 0, &[SHARED; 5].concat()).unwrap();
        v.sync().unwrap();

        let items = later_items(&subvols);
        write_as_later(&mut v, &subvols, &items);
        let data = later_data(&mut v, shared);
        let of_doomed = Key::new(doomed.ino, LATER_ITEM, 5);
        tamper(&mut v, |v| {
            v.store.insert(FIRST_SUBVOL, of_doomed, b"goes").unwrap();
        });
        let old: BTreeMap<u64, Vec<u64>> = subvols
            .iter()
            .map(|&id| {
                let inodes = all_inodes(&mut v, id);
                (id, inodes.iter().map(|i| i.0.objectid).collect())
            })
            .collect();
        let mut dev = v.unmount().unwrap();
        change_as_later(&mut dev);

        for round in 0..3 {
            v = Volume::mount(dev, false, T).unwrap();
            assert_eq!(v.why_read_only(), None);
            v.set_durability(batched).unwrap();
            is_clean(&mut v, &format!("{seed}, {round}: after work"));
            if round == 0 {
                // An item of an inode goes with it.
                let root = v.root().unwrap();
                v.unlink(root, b"doomed").unwrap();
                v.unlink(root, b"shared").unwrap();
                v.sync().unwrap();
                v.reclaim(u64::MAX).unwrap();
                assert_eq!(v.store.get(FIRST_SUBVOL, &of_doomed).unwrap(), None);
            }
            v.crypt_unlock(enc, &key).unwrap();
            for (i, id) in [FIRST_SUBVOL, enc].into_iter().enumerate() {
                v.select_subvol(id).unwrap();
                let from = 1000 * (round + 1);
                work(&mut v, &mut models[i], &mut rng, from..from + 250);
            }
            v.select_subvol(FIRST_SUBVOL).unwrap();
            if round == 1 {
                snap = Some(v.snapshot(b"snap", false).unwrap());
                v.set_default_subvol(FIRST_SUBVOL).unwrap();
            }
            v.sync().unwrap();
            is_clean(&mut v, &format!("{seed}, {round}: after work"));
            all_is_there(&mut v, &subvols, &items, &old);
            data_is_there(&mut v, &data);
            if let Some(snap) = snap {
                assert_ne!(later_part(&mut v, snap) & LATER_FLAG, 0);
                let (_, k) = at(snap, ROOT_INO, 1);
                assert!(v.store.get(snap, &k).unwrap().is_some());
            }
            // Repair finds nothing to do, with the key and without.
            for locked in [false, true] {
                if locked {
                    v.crypt_lock(enc).unwrap();
                }
                let mut log = v.repair(RepairOptions::default()).unwrap();
                // (That is always done.)
                log.actions
                    .retain(|a| !a.starts_with("bitmaps and numbers of used blocks"));
                assert_eq!(log.actions, Vec::<String>::new(), "locked: {locked}");
            }
            v.crypt_unlock(enc, &key).unwrap();
            all_is_there(&mut v, &subvols, &items, &old);
            data_is_there(&mut v, &data);
            dev = v.unmount().unwrap();
        }
    }
}

/// Where a slot has the features without which nothing is read.
const INCOMPAT: usize = 48;
/// A local one.
const LOCAL_FEATURE: u8 = 200;

fn with_local_feature(dev: &mut MemoryDisk, on: bool) {
    change_slots(dev, TOTAL, &|b| {
        let mut set = FeatureSet(b[INCOMPAT..INCOMPAT + 32].try_into().unwrap());
        set.0[usize::from(LOCAL_FEATURE / 8)] = u8::from(on) << (LOCAL_FEATURE % 8);
        b[INCOMPAT..INCOMPAT + 32].copy_from_slice(&set.0);
    });
}

fn set_inode_flag(v: &mut Vol, ino: u64, bit: u32) {
    let k = Key::new(ino, T_INODE, 0);
    let mut b = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
    let flags = get_u64(&b, 56);
    put_u64(&mut b, 56, flags | 1 << bit);
    v.store.insert(FIRST_SUBVOL, k, &b).unwrap();
}

fn set_subvol_flag(v: &mut Vol, id: u64, bit: u32) {
    let k = Key::new(id, T_SUBVOL, 0);
    let mut b = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
    let flags = get_u32(&b, 84);
    put_u32(&mut b, 84, flags | 1 << bit);
    v.store.insert(ROOT_TREE, k, &b).unwrap();
}

/// A folder, a file and a link of which a flag says that only a later version knows what
/// is in them, and two such subvolumes.
struct Needs {
    dev: MemoryDisk,
    other: u64,
    snap: u64,
}

fn needs_a_later_version() -> Needs {
    let mut v = vol_features(TOTAL, 4096, WITH_LZ4);
    let root = v.root().unwrap();
    let folder = v.mkdir(root, b"folder", 0o755).unwrap();
    let below = v.mkdir(folder, b"below", 0o755).unwrap();
    for (dir, name) in [(root, &b"plain"[..]), (folder, b"in"), (below, b"deep")] {
        let f = v.create(dir, name, 0o644).unwrap();
        v.write_at(f, 0, &[SHARED; 3].concat()).unwrap();
    }
    let file = v.create(root, b"file", 0o644).unwrap();
    v.write_at(file, 0, &[OWN; 9].concat()).unwrap();
    v.set_xattr(file, b"user.a", &[7; 6000], 0).unwrap();
    let link = v.symlink(root, b"link", b"plain").unwrap();
    let other = v.snapshot(b"other", false).unwrap();
    v.write_at(file, 0, &[SHARED; 2].concat()).unwrap();
    v.sync().unwrap();
    tamper(&mut v, |v| {
        for (ino, bit) in [(folder.ino, 40), (file.ino, 32), (link.ino, 63)] {
            set_inode_flag(v, ino, bit);
        }
        set_subvol_flag(v, other, 20);
    });
    let snap = v.snapshot(b"snap", true).unwrap();
    v.sync().unwrap();
    Needs {
        dev: v.unmount().unwrap(),
        other,
        snap,
    }
}

const NOT: Result<()> = Err(NxfsError::NotSupported);

/// The kinds of a file whose content cannot be read are still told, and all else works.
fn only_the_inside_is_closed(v: &mut Vol, n: &(u64, u64)) {
    let (other, snap) = *n;
    let root = v.root().unwrap();
    let names = v.readdir(root, 0, 100).unwrap();
    assert_eq!(names.iter().filter(|e| e.name[0] != b'.').count(), 4);
    let folder = v.lookup(root, b"folder").unwrap();
    assert!(v.getattr(folder).unwrap().is_dir());
    assert_eq!(v.lookup(folder, b"in").map(|_| ()), NOT);
    assert_eq!(v.readdir(folder, 0, 100).map(|_| ()), NOT);
    let file = v.lookup(root, b"file").unwrap();
    assert_eq!(v.getattr(file).unwrap().size, 9 * BLOCK as u64);
    assert_eq!(v.read_at(file, 0, &mut [0; 10]).map(|_| ()), NOT);
    assert_eq!(v.seek_hole(file, 0).map(|_| ()), NOT);
    assert_eq!(v.list_xattr(file).map(|_| ()), NOT);
    assert_eq!(v.get_xattr(file, b"user.a").map(|_| ()), NOT);
    assert_eq!(v.open(file), NOT);
    let link = v.lookup(root, b"link").unwrap();
    assert_eq!(v.readlink(link).map(|_| ()), NOT);
    let plain = v.lookup(root, b"plain").unwrap();
    let mut got = [0; BLOCK];
    assert_eq!(v.read_at(plain, 0, &mut got), Ok(BLOCK));
    assert!(got == SHARED);

    let list = v.list_subvols().unwrap();
    let there = list.iter().find(|s| s.id == other).unwrap();
    assert!(there.name == b"other" && !there.damaged);
    assert_eq!(v.select_subvol(other), NOT);
    assert_eq!(v.root_in(other).map(|_| ()), NOT);
    assert_eq!(v.selected_subvol(), FIRST_SUBVOL);
    let mut out = Vec::new();
    let sent = v.send(snap, None, &SendOptions::default(), &mut out);
    assert_eq!(sent.map(|_| ()), NOT);
}

/// A snapshot with the keys of its origin, as a later version may make one: nobody calls it
/// damaged if a feature says that there is something.
#[test]
fn an_encrypted_snapshot_of_a_later_version_is_not_called_damaged() {
    for later in [false, true] {
        let mut v = vol_features(TOTAL, 4096, 0);
        let (id, _) = create_enc_root(&mut v, b"closed", 1, 2);
        let k = Key::new(id, T_SUBVOL, 0);
        tamper(&mut v, |v| {
            let mut b = v.store.get(ROOT_TREE, &k).unwrap().unwrap();
            let mut item = SubvolMut::over(&mut b).unwrap();
            item.set_crypt_root(id + 1);
            v.store.insert(ROOT_TREE, k, &b).unwrap();
        });
        let mut dev = v.into_dev();
        with_local_feature(&mut dev, later);
        let mut v = Volume::mount(dev, true, T).unwrap();
        let list = v.list_subvols().unwrap();
        let there = list.iter().find(|s| s.id == id).unwrap();
        assert_eq!(there.damaged, !later);
        let why = match later {
            true => NxfsError::NotSupported,
            false => NxfsError::Corrupted,
        };
        assert_eq!(v.select_subvol(id), Err(why));
        let r = v.check();
        assert_eq!(r.ok(), later, "{r:#?}");
        let mut sc = BootScratch::new();
        let mut b = BootVolume::open(&v.store.dev, &mut sc).unwrap();
        assert_eq!(b.select(id, &mut sc).err(), Some(why));
    }
}

fn boot(dev: &MemoryDisk, path: &[u8]) -> Result<usize> {
    let mut sc = BootScratch::new();
    let b = BootVolume::open(dev, &mut sc)?;
    let f = b.lookup(path, &mut sc)?;
    b.read(&f, 0, &mut [0; 10], &mut sc)
}

#[test]
fn what_a_flag_closes_is_read_by_a_later_version_only() {
    let Needs {
        mut dev,
        other,
        snap,
    } = needs_a_later_version();
    with_local_feature(&mut dev, true);
    assert_eq!(boot(&dev, b"/plain"), Ok(10));
    for path in [&b"/folder/in"[..], b"/file", b"/link"] {
        assert_eq!(boot(&dev, path).map(|_| ()), NOT);
    }
    let mut v = Volume::mount(dev, true, T).unwrap();
    only_the_inside_is_closed(&mut v, &(other, snap));
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
    let told = r.notes.iter().filter(|n| n.contains("flag of a"));
    let told: Vec<_> = told.collect();
    // Three in the subvolume, three in its snapshot, and the other subvolume.
    assert_eq!(told.len(), 7, "{told:#?}");
    assert!(told.iter().all(|n| n.contains("unknown feature")));
}

/// The later version keeps other rules there: `check` does not judge it.
#[test]
fn check_does_not_judge_what_a_flag_closes() {
    let Needs { dev, other, .. } = needs_a_later_version();
    let mut v = Volume::mount(dev, false, T).unwrap();
    let root = v.root().unwrap();
    let folder = v.lookup(root, b"folder").unwrap().ino;
    let file = v.lookup(root, b"file").unwrap().ino;
    tamper(&mut v, |v| {
        for (tree, dir) in [(FIRST_SUBVOL, folder), (other, ROOT_INO)] {
            // Another hash of the names.
            let (lo, hi) = (Key::new(dir, T_DIR_HASH, 0), Key::new(dir, T_DIR_INDEX, 0));
            for (k, b) in v.store.range(tree, lo, hi, usize::MAX).unwrap() {
                v.store.delete(tree, &k).unwrap();
                let k = Key::new(dir, T_DIR_HASH, k.offset / 2);
                v.store.insert(tree, k, &b).unwrap();
            }
        }
        // Numbers that mean something else.
        let k = Key::new(file, T_INODE, 0);
        let mut b = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
        put_u64(&mut b, 24, 1);
        put_u64(&mut b, 120, 5);
        v.store.insert(FIRST_SUBVOL, k, &b).unwrap();
    });
    let mut dev = v.unmount().unwrap();
    with_local_feature(&mut dev, true);
    let mut v = Volume::mount(dev, true, T).unwrap();
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
    let mut dev = v.unmount().unwrap();
    with_local_feature(&mut dev, false);
    // (Without it all of that is damage, not only the seven flags.)
    let r = Volume::mount(dev, true, T).unwrap().check();
    let other = r.problems.iter().filter(|p| !p.contains("no feature of"));
    assert!(other.count() >= 6, "{:#?}", r.problems);
}

/// Without a feature such a flag is a fault, and repair takes it away.
#[test]
fn a_flag_that_no_feature_explains_is_damage() {
    let Needs { dev, other, snap } = needs_a_later_version();
    let mut v = Volume::mount(dev, false, T).unwrap();
    only_the_inside_is_closed(&mut v, &(other, snap));
    let r = v.check();
    let told = r.problems.iter().filter(|p| p.contains("no feature of"));
    assert_eq!(told.count(), 7, "{:#?}", r.problems);
    assert_eq!(r.problems.len(), 7, "{:#?}", r.problems);
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.refused.is_empty(), "{log:#?}");
    is_clean(&mut v, "after repair");
    let root = v.root().unwrap();
    let mut path = root;
    for name in [&b"folder"[..], b"below", b"deep"] {
        path = v.lookup(path, name).unwrap();
    }
    let mut got = [0; BLOCK];
    assert_eq!(v.read_at(path, 0, &mut got), Ok(BLOCK));
    assert!(got == SHARED);
    let file = v.lookup(root, b"file").unwrap();
    assert_eq!(v.get_xattr(file, b"user.a").unwrap(), [7; 6000]);
    let link = v.lookup(root, b"link").unwrap();
    assert_eq!(v.readlink(link).unwrap(), b"plain");
    v.select_subvol(other).unwrap();
    let dev = v.unmount().unwrap();
    assert_eq!(boot(&dev, b"/file"), Ok(10));
}

#[test]
fn a_default_subvolume_that_a_flag_closes_is_not_opened() {
    let Needs { dev, .. } = needs_a_later_version();
    let mut v = Volume::mount(dev, false, T).unwrap();
    tamper(&mut v, |v| set_subvol_flag(v, FIRST_SUBVOL, 31));
    let mut dev = v.unmount().unwrap();
    with_local_feature(&mut dev, true);
    assert_eq!(boot(&dev, b"/plain").map(|_| ()), NOT);
    let mut v = Volume::mount(dev, true, T).unwrap();
    assert!(!v.is_any_selected());
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}
