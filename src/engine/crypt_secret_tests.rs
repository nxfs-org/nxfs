// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encryption against somebody who has the disk: parts of a subvolume in the place of
//! others, and what every write shows (docs/v1/ENCRYPTION.md 14, tests 3 to 5).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::crypt::{CRYPT_FLAG_LZ4, TAG_LEN};
use super::crypt_store_tests::{
    assert_clean, create_enc_root, create_enc_root_flags, data_refs, enc_vol, has_work,
    keyfile_spec, put_subvol_item, tamper, vol_inline,
};
use super::format::{
    BLOCK, FIRST_SUBVOL, Key, NODE_ENCRYPTED, ROOT_TREE, T_CRYPT_META, T_CRYPT_ROOT, T_SUBVOL,
    TreePtr, WITH_INLINE, WITH_LZ4,
};
use super::fs::{
    CryptMetaItem, Durability, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, MountOptions, RepairOptions,
    SUBVOL_WORK, Volume,
};
use super::store::tag_tree_id;
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::format::node::{OPEN_HEAD, seal_node};
use crate::storage::{BlockDevice, MemoryDisk};

type Raw = [u8; BLOCK];

fn raw(v: &Volume<MemoryDisk>, block: u64) -> Raw {
    let mut b = [0; BLOCK];
    v.store.dev.read_block(block, &mut b).unwrap();
    b
}

/// The nodes of `tree`: block and level.
fn nodes(v: &mut Volume<MemoryDisk>, tree: u64) -> Vec<(u64, u8)> {
    let mut out = Vec::new();
    v.store
        .walk(tree, &mut |b, n| {
            out.push((b, n.level));
            Ok(())
        })
        .unwrap();
    out
}

/// Files that fill several leaves, and one with blocks of data.
fn fill(v: &mut Volume<MemoryDisk>) -> Vec<(String, Vec<u8>)> {
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..16u8 {
        let len = if i == 7 { 3 * BLOCK } else { 1500 };
        files.push((format!("file{i:02}"), vec![i + 1; len]));
    }
    for (name, data) in &files {
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, data).unwrap();
    }
    v.sync().unwrap();
    files
}

/// No file has another content than its own. How many cannot be read.
fn unreadable(v: &mut Volume<MemoryDisk>, files: &[(String, Vec<u8>)], what: &str) -> usize {
    let Ok(root) = v.root() else {
        return files.len();
    };
    let mut bad = 0;
    for (name, data) in files {
        let mut out = vec![0; data.len()];
        let read = v
            .lookup(root, name.as_bytes())
            .and_then(|f| v.read_at(f, 0, &mut out));
        match read {
            Ok(n) => assert!(n == data.len() && out == *data, "{what}: {name}"),
            Err(e) => {
                assert_eq!(e, NxfsError::Corrupted, "{what}: {name}");
                bad += 1;
            }
        }
    }
    bad
}

/// Test 3: two leaves of one subvolume change places, as they are and with all that
/// stands in the open put right.
#[test]
fn two_nodes_of_one_level_do_not_change_places() {
    let (mut v, enc, key) = enc_vol(0xd1);
    let files = fill(&mut v);
    let leaves: Vec<u64> = nodes(&mut v, enc)
        .iter()
        .filter(|n| n.1 == 0)
        .map(|n| n.0)
        .collect();
    assert!(leaves.len() > 3);
    let disk = v.into_dev();
    for how in ["as they are", "with their own heads", "heads and tags"] {
        for pair in leaves.windows(2) {
            let mut v = Volume::mount(disk.clone(), false, (2000, 0)).unwrap();
            let there = [raw(&v, pair[0]), raw(&v, pair[1])];
            for (at, other) in [(0, 1), (1, 0)] {
                let mut b = there[other];
                let own = match how {
                    "as they are" => 0,
                    "with their own heads" => OPEN_HEAD,
                    _ => OPEN_HEAD + TAG_LEN,
                };
                b[..own].copy_from_slice(&there[at][..own]);
                seal_node(&mut b);
                v.store.dev.write_block(pair[at], &b).unwrap();
            }
            v.crypt_unlock(enc, &key).unwrap();
            v.select_subvol(enc).unwrap();
            let what = format!("{how}, {pair:?}");
            assert!(unreadable(&mut v, &files, &what) > 0, "{what}");
            assert!(!v.check().ok(), "{what}");
        }
    }
}

/// Test 4: the pointer in the subvolume item stands in the open. It opens nothing but
/// the root of this subvolume, whatever node it is made to point to.
#[test]
fn no_other_node_takes_the_place_of_the_root() {
    let mut v = vol_inline(16_384, 4096);
    // The same key opens both, as the same passphrase would.
    let (enc, key) = create_enc_root(&mut v, b"one", 0xd2, 41);
    let (other, _) = create_enc_root(&mut v, b"two", 0xd3, 41);
    let mut places = Vec::new();
    for id in [enc, other] {
        v.crypt_unlock(id, &key).unwrap();
        v.select_subvol(id).unwrap();
        fill(&mut v);
        places.extend(nodes(&mut v, id));
        places.extend(nodes(&mut v, tag_tree_id(id)));
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let real = v.subvol_item(enc).unwrap();
    let disk = v.into_dev();
    assert!(places.iter().any(|p| p.1 > 0) && places.len() > 8);
    for (block, level) in places {
        let mut v = Volume::mount(disk.clone(), false, (2000, 0)).unwrap();
        let b = raw(&v, block);
        let mut item = v.subvol_item(enc).unwrap();
        item.root = TreePtr {
            block,
            generation: u64::from_le_bytes(b[40..48].try_into().unwrap()),
            crc: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            tag: b[OPEN_HEAD..OPEN_HEAD + TAG_LEN].try_into().unwrap(),
            level,
            fill: 0,
            kind: NODE_ENCRYPTED,
        };
        let same = item.root == real.root;
        put_subvol_item(&mut v, enc, &item);
        let r = v.crypt_unlock(enc, &key);
        assert_eq!(
            r.is_ok(),
            same,
            "level {level}: {r:?}\n{:?}\n{:?}",
            item.root,
            real.root
        );
        assert_eq!(v.crypt_is_unlocked(enc), same);
    }
    // Nor with the key slots of the other one.
    let mut v = Volume::mount(disk, false, (2000, 0)).unwrap();
    let mut item = v.subvol_item(enc).unwrap();
    item.root = v.subvol_item(other).unwrap().root;
    put_subvol_item(&mut v, enc, &item);
    let of = |id| {
        let from = Key::new(id, T_CRYPT_ROOT, 0);
        (from, Key::new(id, T_CRYPT_ROOT, u64::MAX))
    };
    let (from, to) = of(other);
    let theirs = v.store.range(ROOT_TREE, from, to, usize::MAX).unwrap();
    let (from, to) = of(enc);
    let mine = v.store.range(ROOT_TREE, from, to, usize::MAX).unwrap();
    assert!(theirs.len() > 1 && mine.len() > 1);
    tamper(&mut v, |v| {
        for (k, _) in &mine {
            v.store.delete(ROOT_TREE, k).unwrap();
        }
        for (k, val) in &theirs {
            let k = Key::new(enc, k.ty, k.offset);
            v.store.insert(ROOT_TREE, k, val).unwrap();
        }
    });
    assert!(v.crypt_unlock(enc, &key).is_err());
    assert!(!v.crypt_is_unlocked(enc));
}

/// Test 4: the flag that says that files wait to be freed is not protected, so whoever
/// has the key looks for them in any case (section 6).
#[test]
fn marks_are_found_without_the_flag_for_them() {
    for mounts in [false, true] {
        let (mut v, enc, key) = enc_vol(0xd4);
        v.reclaim_on_request = true;
        let root = v.root().unwrap();
        let f = v.create(root, b"gone", 0o644).unwrap();
        for i in 0..24u64 {
            v.write_at(f, i * 3 * BLOCK as u64, &[7; BLOCK]).unwrap();
        }
        v.unlink(root, b"gone").unwrap();
        v.sync().unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        assert!(has_work(&mut v, enc));
        let mut item = v.subvol_item(enc).unwrap();
        item.flags &= !SUBVOL_WORK;
        put_subvol_item(&mut v, enc, &item);

        let mut v = Volume::mount(v.into_dev(), false, (5000, 0)).unwrap();
        assert!(!has_work(&mut v, enc));
        assert_eq!(data_refs(&mut v, enc).len(), 24);
        let open = v.crypt_unlock_check(enc, &key).unwrap();
        if mounts {
            v.crypt_mount(&open).unwrap();
        } else {
            v.crypt_unlock_with(&open).unwrap();
            v.select_subvol(enc).unwrap();
        }
        while v.reclaim(1000).unwrap() > 0 || v.reclaim_pending().unwrap() {}
        assert!(v.store.marks(enc).is_empty(), "{mounts}");
        assert!(data_refs(&mut v, enc).is_empty(), "{mounts}");
        assert_clean(&mut v);
    }
}

/// The first five bytes of the numbers of all inodes but the root.
const INODES: u64 = 0x5AC7_93E1_6B00_0000;
/// In every name, target, attribute and block of data.
const SECRET: &[u8; 8] = b"!sEcReT?";

/// Looks for secrets in every block at the moment it is written. So it sees what is on
/// the disk after a power cut at any of the writes, too.
struct Watch {
    inner: MemoryDisk,
    found: RefCell<BTreeMap<&'static str, u64>>,
}

impl Watch {
    fn look(&self, b: &Raw) {
        let be = INODES.to_be_bytes();
        let le = INODES.to_le_bytes();
        for (what, needle) in [
            ("a secret", &SECRET[..]),
            ("a number of an inode", &be[..5]),
            ("a number of an inode, turned", &le[3..]),
        ] {
            let mut rest = &b[..];
            while let Some(at) = rest.iter().position(|&x| x == needle[0]) {
                rest = &rest[at..];
                if rest.starts_with(needle) {
                    *self.found.borrow_mut().entry(what).or_default() += 1;
                    break;
                }
                rest = &rest[1..];
            }
        }
    }
}

impl BlockDevice for Watch {
    fn read_block(&self, b: u64, buf: &mut Raw) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &Raw) -> core::result::Result<(), i32> {
        self.look(buf);
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

fn secret(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut b: Vec<u8> = SECRET.iter().copied().cycle().take(len).collect();
    // Some that LZ4 makes smaller, some that it does not.
    if rng.below(2) == 0 {
        for x in b.chunks_mut(16) {
            let n = rng.next().to_le_bytes();
            x.iter_mut().skip(8).zip(n).for_each(|(x, n)| *x = n);
        }
    }
    b
}

/// A random history in the selected subvolume. Every call may fail.
fn history(v: &mut Volume<Watch>, rng: &mut Rng, steps: u64) {
    let s = core::str::from_utf8(SECRET).unwrap();
    let block = BLOCK as u64;
    for step in 0..steps {
        let root = v.root().unwrap();
        let name = format!("{s}{}", rng.below(24));
        let name = name.as_bytes();
        let Ok(f) = v.lookup(root, name) else {
            let _ = match rng.below(8) {
                0 => v.mkdir(root, name, 0o755),
                1 => {
                    let len = [40, 3000][rng.below(2) as usize];
                    let to = secret(rng, len);
                    v.symlink(root, name, &to)
                }
                n => v.create(root, name, 0o644).and_then(|f| {
                    v.set_compression(f, n % 2 == 0)?;
                    Ok(f)
                }),
            };
            continue;
        };
        let at = rng.below(12 * block);
        let len = 1 + rng.below(3 * block);
        let _ = match rng.below(12) {
            0..4 => {
                let data = secret(rng, len as usize);
                v.write_at(f, at, &data).map(|_| ())
            }
            4 => v.truncate(f, at),
            5 => v.fallocate(f, FALLOC_KEEP_SIZE, at, len),
            6 => v.fallocate(f, FALLOC_KEEP_SIZE | FALLOC_PUNCH_HOLE, at, len),
            7 => {
                let len = [30, 9000][rng.below(2) as usize];
                let value = secret(rng, len);
                let key = format!("user.{s}{}", rng.below(3));
                v.set_xattr(f, key.as_bytes(), &value, 0)
            }
            8 => {
                let to = format!("{s}{}", rng.below(24));
                v.rename(root, name, root, to.as_bytes(), 0)
            }
            9 => {
                let to = format!("{s}{}", rng.below(24));
                v.link(f, root, to.as_bytes())
            }
            10 => v.unlink(root, name).or_else(|_| v.rmdir(root, name)),
            _ => v.reclaim(3).map(|_| ()),
        };
        if step % 40 == 39 {
            v.sync().unwrap();
        }
    }
    v.sync().unwrap();
}

/// A subvolume whose inodes have numbers that can be recognised.
fn watched(encrypted: bool, seed: u64) -> (Volume<Watch>, u64) {
    let dev = Watch {
        inner: MemoryDisk::new(8192),
        found: RefCell::default(),
    };
    let with = WITH_INLINE | WITH_LZ4;
    let mut v = Volume::format_features(dev, UUID, HKEY, (1000, 0), 2048, with).unwrap();
    let mut id = FIRST_SUBVOL;
    if encrypted {
        let seed = seed as u8;
        let key;
        (id, key) = create_enc_root_flags(&mut v, b"vault", seed, seed, CRYPT_FLAG_LZ4);
        v.crypt_unlock(id, &key).unwrap();
        v.select_subvol(id).unwrap();
    }
    v.store.begin().unwrap();
    if encrypted {
        let k = Key::new(0, T_CRYPT_META, 0);
        let mut meta = CryptMetaItem::decode(&v.store.get(id, &k).unwrap().unwrap()).unwrap();
        meta.next_ino = INODES;
        v.store.insert(id, k, &meta.encode()).unwrap();
    } else {
        let mut item = v.subvol_item(id).unwrap();
        item.next_ino = INODES;
        let k = Key::new(id, T_SUBVOL, 0);
        v.store.insert(ROOT_TREE, k, &item.encode()).unwrap();
    }
    v.store.commit((1001, 0)).unwrap();
    (v, id)
}

/// Test 5: no name, no content and no number of an inode ever gets to the disk, also
/// not by a repair with or without the key.
#[test]
fn no_write_shows_a_secret() {
    for seed in 1..=4u64 {
        let (mut v, enc) = watched(true, seed);
        let key = keyfile_spec(seed as u8).1;
        let mut rng = Rng(seed);
        for round in 0..3 {
            v.reclaim_on_request = round == 1;
            v.reclaim_items_per_txn = 4;
            v.set_durability(match seed % 2 {
                0 => Durability::PerCall,
                _ => Durability::Batched {
                    max_dirty_nodes: 64,
                },
            })
            .unwrap();
            history(&mut v, &mut rng, 300);
            assert_clean(&mut v);
            v = Volume::mount(v.into_dev(), false, (2000 + round, 0)).unwrap();
            v.crypt_unlock(enc, &key).unwrap();
            v.select_subvol(enc).unwrap();
        }
        // Without the key and with a damaged node, then with it and without some data.
        let mut leaves = Vec::new();
        v.store
            .walk(enc, &mut |b, n| {
                if n.is_leaf() {
                    leaves.push(b);
                }
                Ok(())
            })
            .unwrap();
        assert!(leaves.len() > 2, "{}", leaves.len());
        let lost: Vec<u64> = data_refs(&mut v, enc).iter().map(|r| r.0).collect();
        assert!(lost.len() > 9, "{}", lost.len());
        for (closed, hurt) in [(true, vec![leaves[leaves.len() / 2]]), (false, lost)] {
            let opts = MountOptions {
                reclaim_on_request: true,
                ..MountOptions::default()
            };
            let mut dev = v.into_dev();
            let mut before = Vec::new();
            for b in hurt.into_iter().step_by(3) {
                let mut old = [0; BLOCK];
                dev.read_block(b, &mut old).unwrap();
                before.push((b, old));
                dev.write_block(b, &[0x77; BLOCK]).unwrap();
            }
            v = Volume::mount_with(dev, false, (3000, 0), &opts).unwrap();
            if !closed {
                v.crypt_unlock(enc, &key).unwrap();
            }
            v.repair(RepairOptions {
                raise_refcounts: true,
                trust_data: true,
                salvage: true,
                drop_tree: None,
            })
            .unwrap();
            for (b, old) in before {
                v.store.dev.write_block(b, &old).unwrap();
            }
        }
        v.select_subvol(enc).unwrap();
        history(&mut v, &mut rng, 100);
        assert_clean(&mut v);
        v.select_subvol(FIRST_SUBVOL).unwrap();
        v.crypt_lock(enc).unwrap();
        v.delete_subvol(enc).unwrap();
        while v.reclaim(1000).unwrap() > 0 || v.reclaim_pending().unwrap() {}
        assert_clean(&mut v);
        let found = v.store.dev.found.borrow();
        assert!(found.is_empty(), "seed {seed}: {found:?}");
    }
}

/// `Watch` finds all of that in a subvolume that is not encrypted.
#[test]
fn the_same_history_shows_its_secrets_without_encryption() {
    let (mut v, _) = watched(false, 1);
    history(&mut v, &mut Rng(1), 200);
    assert_clean(&mut v);
    let found = v.store.dev.found.borrow();
    assert!(found.contains_key("a secret"), "{found:?}");
    assert!(found.len() > 1, "{found:?}");
}
