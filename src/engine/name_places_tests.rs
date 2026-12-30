// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A name stands in three places. With one of them wrong the other two agree, and a repair
//! with `--salvage` keeps the name, whatever the wrong one says (REPAIR 3, step 6).

use alloc::vec::Vec;

use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::vol;
use super::mount_slot_tests::save;
use crate::storage::MemoryDisk;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// `/folder/inside`, and files beside the folder.
fn sample() -> (MemoryDisk, u64, u64) {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    save(&mut v, "before", b"1");
    let folder = v.mkdir(root, b"folder", 0o755).unwrap();
    let inside = v.create(folder, b"inside", 0o644).unwrap();
    v.write_at(inside, 0, b"data").unwrap();
    save(&mut v, "behind", b"2");
    (v.unmount().unwrap(), folder.ino, inside.ino)
}

/// The items in which the name of `child` in `dir` stands.
fn places(v: &mut Volume<MemoryDisk>, dir: u64, child: u64, name: &[u8]) -> Vec<Key> {
    let all = v
        .store
        .range(FIRST_SUBVOL, Key::MIN, Key::MAX, usize::MAX)
        .unwrap();
    let has = |v: &[u8]| v.windows(name.len()).any(|w| w == name);
    let there = |k: &Key, v: &[u8]| match k.ty {
        T_DIR_INDEX | T_DIR_HASH => k.objectid == dir && has(v),
        T_INODE_REF => k.objectid == child,
        _ => false,
    };
    let found = all.iter().filter(|(k, v)| there(k, v));
    found.map(|(k, _)| *k).collect()
}

#[test]
fn two_places_of_a_name_win_over_a_wrong_one() {
    let (dev, folder, inside) = sample();
    let mount = |d: MemoryDisk| Volume::mount(d, false, (5000, 0)).unwrap();
    let mut wrong = Vec::new();
    for (dir, child, name) in [
        (ROOT_INO, folder, &b"folder"[..]),
        (folder, inside, b"inside"),
    ] {
        let keys = places(&mut mount(dev.clone()), dir, child, name);
        assert_eq!(keys.len(), 3);
        for key in keys {
            let value = mount(dev.clone()).store.get(FIRST_SUBVOL, &key);
            let value = value.unwrap().unwrap();
            // The value, then the number behind the type in the key.
            for bit in 0..value.len() * 8 + 64 {
                let (mut to, mut b) = (key, value.clone());
                match b.get_mut(bit / 8) {
                    Some(b) => *b ^= 1 << (bit % 8),
                    None => to.offset ^= 1 << (bit - value.len() * 8),
                }
                let mut v = mount(dev.clone());
                tamper(&mut v, |v| {
                    v.store.delete(FIRST_SUBVOL, &key).unwrap();
                    v.store.insert(FIRST_SUBVOL, to, &b).unwrap();
                });
                let mut v = mount(v.into_dev());
                let log = v.repair(SALVAGE);
                let mut there = || -> Result<Vec<u8>> {
                    let root = v.root()?;
                    let folder = v.lookup(root, b"folder")?;
                    let inside = v.lookup(folder, b"inside")?;
                    let mut b = vec![0; 4];
                    v.read_at(inside, 0, &mut b)?;
                    Ok(b)
                };
                let got = there();
                let ok = log.as_ref().is_ok_and(|l| l.after.ok());
                if got != Ok(b"data".to_vec()) || !ok {
                    let log = log.map(|l| (l.actions, l.refused, l.lost, l.after.problems));
                    wrong.push(format!("{key:?} bit {bit}: {got:?} {log:?}"));
                }
            }
        }
    }
    let shown = wrong
        .iter()
        .take(12)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(wrong.is_empty(), "{} cases:\n{shown}", wrong.len());
}

/// Before the right entry in the item of a hash stands a wrong one with the same name, so
/// that no search finds the right one. The wrong one goes, and the name stays.
#[test]
fn a_wrong_entry_before_the_right_one_does_not_cost_the_name() {
    let (dev, folder, inside) = sample();
    for own_type in [1, 2] {
        for ino in [folder, inside, inside + 1, 5000] {
            for ty in [1, 2] {
                let mut v = Volume::mount(dev.clone(), false, (5000, 0)).unwrap();
                let keys = places(&mut v, folder, inside, b"inside");
                let key = *keys.iter().find(|k| k.ty == T_DIR_HASH).unwrap();
                let item = v.store.get(FIRST_SUBVOL, &key).unwrap().unwrap();
                let (chain, mut list) = decode_hash(&item).unwrap();
                let wrong = HashEntry {
                    ino,
                    ty,
                    index: 77,
                    name: b"inside".to_vec(),
                };
                list[0].ty = own_type;
                list.insert(0, wrong);
                tamper(&mut v, |v| {
                    let item = encode_hash(chain, &list);
                    v.store.insert(FIRST_SUBVOL, key, &item).unwrap();
                });
                let mut v = Volume::mount(v.into_dev(), false, (5000, 0)).unwrap();
                let log = v.repair(SALVAGE).unwrap();
                let what = format!(
                    "{ino}, type {ty}, own type {own_type}: {:?}, {:?}",
                    log.actions, log.refused
                );
                assert!(log.after.ok(), "{what}: {:?}", log.after.problems);
                // (The inode 5000 is said to be lost: nobody knows that it never was.)
                let lost = usize::from(ino == 5000);
                assert_eq!(log.lost.len(), lost, "{what}: {:?}", log.lost);
                assert!(log.refused.is_empty(), "{what}");
                let root = v.root().unwrap();
                let folder = v.lookup(root, b"folder").unwrap();
                assert_eq!(v.lookup(folder, b"inside").unwrap().ino, inside, "{what}");
                assert_eq!(v.readdir(folder, 0, 10).unwrap().len(), 1, "{what}");
            }
        }
    }
}

/// The content of a link or of a small file is in the tree, with its length. A wrong size in
/// the inode gets right again.
#[test]
fn a_wrong_size_is_corrected_from_the_content() {
    let o = MountOptions {
        inline_data: true,
        ..MountOptions::default()
    };
    let (dev, ..) = sample();
    let mut v = Volume::mount_with(dev, false, (5000, 0), &o).unwrap();
    let root = v.root().unwrap();
    let link = v.symlink(root, b"link", b"target").unwrap();
    let file = save(&mut v, "small", b"content");
    v.sync().unwrap();
    assert_eq!(v.getattr(file).unwrap().blocks, 0);
    let dev = v.unmount().unwrap();
    for ino in [link.ino, file.ino] {
        // (With the highest one the item of a file is not right in itself.)
        for bit in 0..63 {
            let mut v = Volume::mount(dev.clone(), false, (5000, 0)).unwrap();
            tamper(&mut v, |v| {
                let k = Key::new(ino, T_INODE, 0);
                let mut i = v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap();
                let size = InodeItem::decode(&i).unwrap().size.to_le_bytes();
                let at = i.windows(8).position(|w| w == size).unwrap();
                i[at + bit / 8] ^= 1 << (bit % 8);
                v.store.insert(FIRST_SUBVOL, k, &i).unwrap();
            });
            let mut v = Volume::mount(v.into_dev(), false, (5000, 0)).unwrap();
            let log = v.repair(RepairOptions::default()).unwrap();
            let what = format!("inode {ino}, bit {bit}: {:?}", log.actions);
            assert!(log.after.ok(), "{what}: {:?}", log.after.problems);
            let root = v.root().unwrap();
            let link = v.lookup(root, b"link").unwrap();
            assert_eq!(v.readlink(link).unwrap(), b"target", "{what}");
            let file = v.lookup(root, b"small").unwrap();
            assert_eq!(v.getattr(file).unwrap().size, 7, "{what}");
            let mut b = [0; 7];
            assert_eq!(v.read_at(file, 0, &mut b).unwrap(), 7, "{what}");
            assert_eq!(&b, b"content", "{what}");
        }
    }
}
