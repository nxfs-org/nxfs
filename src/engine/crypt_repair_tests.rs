// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `repair` on volumes with encrypted subvolumes
//! (`docs/v1/ENCRYPTION.md` 12).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt::{CRYPT_FLAG_LZ4, SlotKey, SlotType};
use super::crypt_store_tests::{
    assert_clean, create_enc_root_flags, data_refs, tamper, vol_features,
};
use super::format::{
    BLOCK, CSUM_TREE, EXTENT_TREE, FIRST_DATA_BLOCK, FIRST_SUBVOL, Key, PROFILE_MIRROR2, ROOT_INO,
    ROOT_TREE, T_CRYPT_META, T_CRYPT_ROOT, T_CRYPT_TAG, T_CSUM, T_EXTENT, T_EXTENT_DATA, T_INODE,
    T_ROOT_ITEM, T_SUBVOL, WITH_INLINE, WITH_LZ4,
};
use super::fs::{
    CryptMetaItem, FALLOC_KEEP_SIZE, FileExtent, InodeRef, RepairLog, RepairOptions,
    SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SV, Volume,
};
use super::pool_test_help::*;
use super::repair_io_tests::Flaky;
use super::store::{BackRef, EXT_META, ExtentItem, ToDrop, tag_tree_id};
use super::tests::Rng;
use crate::error::NxfsError;
use crate::format::items::subvol::{Cursor, SubvolMut, SubvolRef};
use crate::format::items::window::{Checksums, Tags};
use crate::format::ptr::Ptr40;
use crate::format::registry::{STATE_DELETED, STATE_RECEIVING};
use crate::storage::{BlockDevice, MemoryDisk};

const TRUST: RepairOptions = RepairOptions {
    raise_refcounts: true,
    trust_data: true,
    salvage: false,
    drop_tree: None,
};
const SALVAGE: RepairOptions = RepairOptions {
    salvage: true,
    ..TRUST
};
const XATTR: &[u8] = b"user.big";

pub(super) struct Fixture {
    pub(super) v: Volume<MemoryDisk>,
    pub(super) enc: u64,
    pub(super) key: SlotKey,
    /// Subvolume, file, contents, large xattr value.
    pub(super) files: Vec<(u64, InodeRef, Vec<u8>, Vec<u8>)>,
}

/// A plain and an unlocked encrypted subvolume with the same kinds of files:
/// random data, compressible data, large xattrs and unwritten space. The
/// plain one is selected.
pub(super) fn fixture(seed: u8) -> Fixture {
    let mut v = vol_features(8192, 2048, WITH_INLINE | WITH_LZ4);
    let (enc, key) = create_enc_root_flags(&mut v, b"vault", seed, 40, CRYPT_FLAG_LZ4);
    v.crypt_unlock(enc, &key).unwrap();
    let mut rng = Rng(u64::from(seed) + 1);
    let mut files = Vec::new();
    for sv in [FIRST_SUBVOL, enc] {
        v.select_subvol(sv).unwrap();
        let root = v.root().unwrap();
        for i in 0..12usize {
            let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
            let mut data = vec![b'a' + i as u8; (i + 1) * BLOCK + 100];
            if i % 3 != 0 {
                data.iter_mut().for_each(|b| *b = rng.next() as u8);
            }
            v.write_at(f, 0, &data).unwrap();
            let mut xattr = Vec::new();
            if i % 4 == 0 {
                xattr = (0..9000).map(|_| rng.next() as u8).collect();
                v.set_xattr(f, XATTR, &xattr, 0).unwrap();
            }
            if i % 5 == 0 {
                v.fallocate(f, FALLOC_KEEP_SIZE, 40 * BLOCK as u64, 4 * BLOCK as u64)
                    .unwrap();
            }
            files.push((sv, f, data, xattr));
        }
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert_clean(&mut v);
    Fixture { v, enc, key, files }
}

impl Fixture {
    pub(super) fn remount(&mut self) {
        let empty = vol_features(1024, 512, 0);
        let v = core::mem::replace(&mut self.v, empty);
        self.v = Volume::mount(v.into_dev(), false, (5000, 0)).unwrap();
    }

    /// Everything the encrypted root owns: data runs and nodes.
    pub(super) fn owned(&mut self) -> Vec<(u64, u64)> {
        let enc = self.enc;
        let data = data_refs(&mut self.v, enc);
        let mut out: Vec<(u64, u64)> = data.iter().map(|r| (r.0, r.1)).collect();
        out.extend(self.enc_nodes().iter().map(|&b| (b, 1)));
        out
    }

    /// Commits that move the ring on, with new files that need space.
    pub(super) fn write_more(&mut self, files: usize) {
        self.v.select_subvol(FIRST_SUBVOL).unwrap();
        let root = self.v.root().unwrap();
        for i in 0..files {
            let name = format!("more{i}-{}", self.v.store.generation());
            let f = self.v.create(root, name.as_bytes(), 0o644).unwrap();
            self.v.write_at(f, 0, &[7; 5 * BLOCK]).unwrap();
        }
    }

    pub(super) fn unlock(&mut self) {
        self.v.crypt_unlock(self.enc, &self.key).unwrap();
    }

    /// Every file still reads back as written (the root must be unlocked).
    pub(super) fn assert_data(&mut self) {
        for (sv, f, data, xattr) in &self.files {
            self.v.select_subvol(*sv).unwrap();
            let mut got = vec![0u8; data.len()];
            assert_eq!(self.v.read_at(*f, 0, &mut got).unwrap(), data.len());
            assert!(got == *data, "subvolume {sv} {f:?}: data differs");
            if !xattr.is_empty() {
                assert!(self.v.get_xattr(*f, XATTR).unwrap() == *xattr);
            }
        }
        self.v.select_subvol(FIRST_SUBVOL).unwrap();
    }

    /// An extent item of the encrypted root that starts at `start`.
    fn extent(&mut self, start: u64) -> (Key, ExtentItem) {
        let lo = Key::new(start, T_EXTENT, 0);
        let (k, val) = self.v.store.seek_ge(EXTENT_TREE, &lo).unwrap().unwrap();
        assert_eq!((k.objectid, k.ty), (start, T_EXTENT));
        (k, ExtentItem::decode(&k, &val).unwrap())
    }

    /// Metadata nodes the encrypted root owns.
    pub(super) fn enc_nodes(&mut self) -> Vec<u64> {
        let enc = self.enc;
        self.v
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
            .unwrap()
            .into_iter()
            .filter(|(k, val)| {
                k.ty == T_EXTENT
                    && matches!(ExtentItem::decode(k, val).unwrap().backref,
                        BackRef::Meta { owner, .. } if owner == enc)
            })
            .map(|(k, _)| k.objectid)
            .collect()
    }

    /// A node that only the extent tree shows while the root is locked.
    fn hidden_node(&mut self) -> u64 {
        let root = self.v.subvol_item(self.enc).unwrap().root.block;
        let nodes = self.enc_nodes();
        *nodes.iter().find(|&&b| b != root).unwrap()
    }

    fn drop_extent_items(&mut self, starts: &[u64]) {
        let keys: Vec<Key> = starts.iter().map(|&s| self.extent(s).0).collect();
        tamper(&mut self.v, |v| {
            for k in &keys {
                assert!(v.store.delete(EXTENT_TREE, k).unwrap());
            }
        });
    }

    /// Remove the checksums of `[start, start + len)`.
    fn drop_csums(&mut self, start: u64, len: u64) {
        tamper(&mut self.v, |v| {
            v.store.csum_clear(start, len).unwrap();
        });
    }

    /// No extent item starts at `start`.
    fn unrecorded(&mut self, start: u64) -> bool {
        let lo = Key::new(start, T_EXTENT, 0);
        let next = self.v.store.seek_ge(EXTENT_TREE, &lo).unwrap();
        next.is_none_or(|(k, _)| (k.objectid, k.ty) != (start, T_EXTENT))
    }

    fn free_overlap(&mut self, start: u64, len: u64) -> bool {
        let free = self.v.store.free_runs().unwrap();
        free.iter().any(|&(s, l)| s < start + len && start < s + l)
    }
}

fn mentions(list: &[String], words: &[&str]) -> bool {
    list.iter().any(|l| words.iter().all(|w| l.contains(w)))
}

pub(super) fn assert_ok(log: &RepairLog) {
    assert!(
        log.after.ok(),
        "after: {:#?}\nactions: {:#?}\nrefused: {:#?}",
        log.after.problems,
        log.actions,
        log.refused
    );
}

/// The image without its label and commit slots, which every commit moves.
fn blocks_of(f: &mut Fixture, runs: &[(u64, u64)]) -> Vec<[u8; BLOCK]> {
    let mut out = Vec::new();
    for b in runs.iter().flat_map(|&(s, l)| s..s + l) {
        let mut buf = [0u8; BLOCK];
        f.v.store.dev.read_block(b, &mut buf).unwrap();
        out.push(buf);
    }
    out
}

#[test]
fn repair_locked_refuses_encrypted_root_and_preserves_blocks() {
    let mut f = fixture(0xd1);
    let enc = f.enc;
    let mut owned: Vec<(u64, u64)> = data_refs(&mut f.v, enc)
        .iter()
        .map(|r| (r.0, r.1))
        .collect();
    let nodes = f.enc_nodes();
    assert!(owned.len() >= 12 && nodes.len() >= 3);
    // Nothing wrong: nothing done, and the root is named.
    f.v.crypt_lock(enc).unwrap();
    let log = f.v.repair(TRUST).unwrap();
    assert!(mentions(&log.refused, &[&format!("{enc}"), "locked"]));
    assert_ok(&log);

    // Lost extent items of the locked root (data and a tree node), and a
    // count in the plain part that is too high.
    f.drop_extent_items(&[owned[0].0, owned[5].0, nodes[1]]);
    let plain = data_refs(&mut f.v, FIRST_SUBVOL)[0];
    let (k, mut item) = f.extent(plain.0);
    item.refcount += 3;
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    owned.extend(nodes.iter().map(|&b| (b, 1)));
    let before = blocks_of(&mut f, &owned);
    let log = f.v.repair(TRUST).unwrap();
    assert!(mentions(&log.refused, &["kept allocated", "encrypted"]));
    // (The other tree could have these references.)
    assert!(mentions(&log.refused, &["not lowered"]));
    assert_eq!(f.extent(plain.0).1.refcount, item.refcount);
    assert!(!log.after.ok(), "the lost items cannot be fixed locked");
    for &(s, l) in &owned {
        assert!(!f.free_overlap(s, l), "({s}, {l}) was freed");
    }
    // Later writes must not land on them either.
    let root = f.v.root().unwrap();
    let filler = f.v.create(root, b"filler", 0o644).unwrap();
    let big = vec![0xeeu8; 512 * BLOCK];
    let mut off = 0;
    while f.v.write_at(filler, off, &big).is_ok() {
        off += big.len() as u64;
    }
    assert!(off > 0);
    assert_eq!(blocks_of(&mut f, &owned), before);

    f.v.unlink(root, b"filler").unwrap();
    f.unlock();
    f.assert_data();
    assert_ok(&f.v.repair(TRUST).unwrap());
    f.assert_data();
}

#[test]
fn repair_unlocked_rebuilds_extent_items_and_checksums() {
    let mut f = fixture(0xd2);
    let enc = f.enc;
    let refs = data_refs(&mut f.v, enc);
    let nodes = f.enc_nodes();
    // Every data extent (plain, compressed, xattr, unwritten), and a node of
    // each tree.
    let mut starts: Vec<u64> = refs.iter().map(|r| r.0).collect();
    starts.extend(&nodes);
    f.drop_extent_items(&starts);
    for &(s, l, _) in &refs {
        f.drop_csums(s, l);
    }
    assert!(!f.v.check().ok());

    // The tags prove the data, so this needs no `trust_data`.
    let log = f.v.repair(RepairOptions::default()).unwrap();
    assert!(mentions(&log.actions, &["tag proves the data"]));
    assert!(log.refused.is_empty(), "{:?}", log.refused);
    assert_ok(&log);
    let rebuilt = data_refs(&mut f.v, enc);
    assert_eq!(rebuilt.len(), refs.len());
    for (&(s, l, b), old) in rebuilt.iter().zip(&refs) {
        assert_eq!((s, l), (old.0, old.1));
        assert!(b == BackRef::Encrypted { subvol: enc });
    }
    // The generation is that of the mapping: it must not look younger.
    let (_, file, _, _) = f.files[13];
    f.v.select_subvol(enc).unwrap();
    let map = f.v.store.range(
        SV,
        Key::new(file.ino, T_EXTENT_DATA, 0),
        Key::new(file.ino, T_EXTENT_DATA + 1, 0),
        1,
    );
    let ext = super::fs::FileExtent::decode(&map.unwrap()[0].1).unwrap();
    let (_, item) = f.extent(ext.disk_start);
    assert_eq!(item.generation, ext.generation);
    f.v.select_subvol(FIRST_SUBVOL).unwrap();

    f.assert_data();
    // The repaired root survives a delete without a leak.
    for (sv, _, _, _) in &f.files {
        assert!([FIRST_SUBVOL, enc].contains(sv));
    }
    f.v.crypt_lock(enc).unwrap();
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    assert!(data_refs(&mut f.v, enc).is_empty());
    assert_clean(&mut f.v);
}

#[test]
fn repair_unlocked_refuses_tagless_crc_when_tag_missing() {
    let mut f = fixture(0xd3);
    let enc = f.enc;
    let (_, file, _, _) = f.files[14];
    f.v.select_subvol(enc).unwrap();
    let k = Key::new(file.ino, T_EXTENT_DATA, 0);
    let val = f.v.store.get(SV, &k).unwrap().unwrap();
    let b = super::fs::FileExtent::decode(&val).unwrap().disk_start;
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    f.drop_csums(b, 2);
    tamper(&mut f.v, |v| v.store.tag_remove_range(enc, b, 1).unwrap());
    // The second block has its tag, but no longer the data that matches it.
    let mut raw = [0u8; BLOCK];
    f.v.store.dev.read_block(b + 1, &mut raw).unwrap();
    raw[7] ^= 1;
    f.v.store.dev.write_block(b + 1, &raw).unwrap();
    let log = f.v.repair(TRUST).unwrap();
    assert!(mentions(
        &log.refused,
        &[&format!("block {b}:"), "without a usable tag"]
    ));
    assert!(mentions(
        &log.refused,
        &[&format!("block {}:", b + 1), "does not match its tag"]
    ));
    assert_eq!(f.v.csum_get(b).unwrap(), None);
    assert_eq!(f.v.csum_get(b + 1).unwrap(), None);
    assert!(!log.after.ok());
}

#[test]
fn salvage_refuses_encrypted_roots_locked_and_unlocked() {
    for tag_tree in [false, true] {
        for unlocked in [true, false] {
            let mut f = fixture(0xd4);
            let enc = f.enc;
            let mut leaves = Vec::new();
            let tree = if tag_tree { tag_tree_id(enc) } else { enc };
            f.v.store
                .walk(tree, &mut |b, n| {
                    if n.is_leaf() {
                        leaves.push(b);
                    }
                    Ok(())
                })
                .unwrap();
            let bad = leaves[leaves.len() - 1];
            if !unlocked {
                f.v.crypt_lock(enc).unwrap();
            }
            let owned: Vec<(u64, u64)> = data_refs(&mut f.v, enc)
                .iter()
                .map(|r| (r.0, r.1))
                .chain(f.enc_nodes().into_iter().map(|b| (b, 1)))
                .collect();
            let mut dev = f.v.into_dev();
            let mut raw = [0u8; BLOCK];
            dev.read_block(bad, &mut raw).unwrap();
            raw[2000] ^= 0x10;
            dev.write_block(bad, &raw).unwrap();
            f.v = Volume::mount(dev, false, (4000, 0)).unwrap();
            if unlocked && f.v.crypt_unlock(enc, &f.key).is_err() {
                // The damaged leaf is the root node itself.
                assert_eq!(leaves.len(), 1);
                continue;
            }
            // Something plain to repair at the same time.
            let (s, l, _) = data_refs(&mut f.v, FIRST_SUBVOL)[1];
            f.drop_csums(s, l);
            let before = blocks_of(&mut f, &owned);
            for opts in [SALVAGE, TRUST] {
                let log = f.v.repair(opts).unwrap();
                // A damaged root is left locked by the first repair.
                let first = opts.salvage;
                let why = if unlocked && first {
                    "damaged"
                } else {
                    "locked"
                };
                assert!(mentions(&log.refused, &[&format!("{enc}"), why]), "{log:?}");
                assert!(!mentions(
                    &log.actions,
                    &[&format!("rebuilt subvolume {enc}")]
                ));
                assert!(!log.after.ok(), "the damage is still reported");
                assert!(!f.v.crypt_is_unlocked(enc));
                assert_eq!(blocks_of(&mut f, &owned), before);
            }
            assert!(
                f.v.csum_get(s).unwrap().is_some(),
                "the plain part is repaired"
            );
            for &(s, l) in &owned {
                assert!(!f.free_overlap(s, l));
            }
        }
    }
}

#[test]
fn repair_frees_a_leaked_encrypted_extent_with_its_tags() {
    let mut f = fixture(0xd5);
    let enc = f.enc;
    // Lose the mapping of one extent, as a torn tool would.
    let (_, file, _, _) = f.files[14];
    f.v.select_subvol(enc).unwrap();
    let mut start = 0;
    tamper(&mut f.v, |v| {
        let k = Key::new(file.ino, T_EXTENT_DATA, 0);
        let e = super::fs::FileExtent::decode(&v.store.get(SV, &k).unwrap().unwrap()).unwrap();
        start = e.disk_start;
        assert!(v.store.delete(SV, &k).unwrap());
    });
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    assert!(f.v.store.tag_get_shared(enc, start).unwrap().is_some());
    let log = f.v.repair(TRUST).unwrap();
    assert!(mentions(
        &log.actions,
        &["freed leaked extent", &format!("{start}")]
    ));
    assert!(f.v.store.tag_get_shared(enc, start).unwrap().is_none());
    assert!(f.free_overlap(start, 1));
    // Only the inode's block count is left, which this step does not repair.
    assert!(
        log.after
            .problems
            .iter()
            .all(|p| p.contains(&format!("{}", file.ino))),
        "{:?}",
        log.after.problems
    );
}

#[test]
fn repair_finishes_an_interrupted_delete_of_an_encrypted_root() {
    let mut f = fixture(0xd6);
    let enc = f.enc;
    f.v.reclaim_on_request = true;
    f.v.reclaim_items_per_txn = 4;
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(1).unwrap();
    assert!(!data_refs(&mut f.v, enc).is_empty(), "still being deleted");
    let log = f.v.repair(TRUST).unwrap();
    assert_ok(&log);
    assert!(data_refs(&mut f.v, enc).is_empty());
    let k = Key::new(enc, T_SUBVOL, 0);
    assert!(f.v.store.get(ROOT_TREE, &k).unwrap().is_none());
}

/// The bitmaps show everything a locked root owns as free, and a
/// mount has queued it for discard.
#[test]
fn repair_keeps_a_locked_root_the_free_tree_lists_as_free() {
    for (locked, opts) in [(true, TRUST), (false, TRUST), (true, SALVAGE)] {
        let mut f = fixture(0xd7);
        let owned = f.owned();
        f.v.store.test_mark(&owned, false).unwrap();
        let before = blocks_of(&mut f, &owned);
        f.remount();
        if !locked {
            f.unlock();
        }
        let log = f.v.repair(opts).unwrap();
        assert_ok(&log);
        f.write_more(12);
        assert!(blocks_of(&mut f, &owned) == before, "{opts:?}");
        if locked {
            f.unlock();
        }
        f.assert_data();
        assert_clean(&mut f.v);
    }
}

/// A wrong owner in an extent item must not turn a locked root's block into
/// a leak.
#[test]
fn repair_locked_frees_nothing_with_a_wrong_owner() {
    type Change = fn(&mut ExtentItem);
    let cases: [(&str, bool, Change); 4] = [
        ("node of the plain subvolume", true, |e| {
            e.backref = BackRef::Meta {
                owner: FIRST_SUBVOL,
                level: 0,
            };
        }),
        ("node of nothing", true, |e| {
            e.backref = BackRef::Meta {
                owner: 999,
                level: 0,
            };
        }),
        ("plain data", false, |e| {
            e.backref = BackRef::Data {
                subvol: FIRST_SUBVOL,
                ino: 300,
                offset: 0,
            };
        }),
        ("data of another encrypted subvolume", false, |e| {
            e.backref = BackRef::Encrypted { subvol: 999 };
        }),
    ];
    for (what, node, change) in cases {
        let mut f = fixture(0xd8);
        let enc = f.enc;
        let owned = f.owned();
        let start = if node {
            f.v.store.root_of(enc).unwrap().block
        } else {
            data_refs(&mut f.v, enc)[3].0
        };
        let (k, mut item) = f.extent(start);
        change(&mut item);
        f.v.crypt_lock(enc).unwrap();
        tamper(&mut f.v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        });
        let before = blocks_of(&mut f, &owned);
        f.remount();
        let log = f.v.repair(TRUST).unwrap();
        assert!(
            !mentions(&log.actions, &["freed leaked"]),
            "{what}: {log:?}"
        );
        let why = [
            "look leaked",
            "its blocks are in use (not freed)",
            "traces of an encrypted subvolume 999",
        ];
        assert!(
            why.iter().any(|w| mentions(&log.refused, &[w]))
                || mentions(&log.actions, &["owner corrected to", &format!("{enc}")]),
            "{what}: {log:?}"
        );
        f.write_more(12);
        assert!(blocks_of(&mut f, &owned) == before, "{what}");
        f.unlock();
        f.assert_data();
    }
}

/// One wrong bit in the owner of an extent item of a locked subvolume: it is not said
/// that the number can be given up, nor is that done, until the subvolume is unlocked.
#[test]
fn repair_gives_up_no_number_that_a_locked_root_can_explain() {
    let mut f = fixture(0xd8);
    let enc = f.enc;
    let owned = f.owned();
    let wrong = enc ^ 64;
    let start = data_refs(&mut f.v, enc)[3].0;
    let (k, mut item) = f.extent(start);
    item.backref = BackRef::Encrypted { subvol: wrong };
    f.v.crypt_lock(enc).unwrap();
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    f.remount();
    let before = blocks_of(&mut f, &owned);
    let log = f.v.repair(TRUST).unwrap();
    let words = [
        &format!("subvolume {wrong},")[..],
        &format!("subvolume {enc}, with"),
        "unlock it",
    ];
    assert!(mentions(&log.refused, &words), "{log:?}");
    assert!(!mentions(&log.refused, &["gives it up"]), "{log:?}");
    let drop = RepairOptions {
        drop_tree: Some(wrong),
        ..TRUST
    };
    let log = f.v.repair(drop).unwrap();
    let words = ["not done", &format!("subvolume {enc}, with")];
    assert!(mentions(&log.refused, &words), "{log:?}");
    f.write_more(12);
    assert!(blocks_of(&mut f, &owned) == before);
    f.unlock();
    f.assert_data();
    let log = f.v.repair(TRUST).unwrap();
    assert!(!mentions(&log.refused, &["traces"]), "{log:?}");
    assert_clean(&mut f.v);
}

/// Key slots without a subvolume item, or beside one that is not marked as
/// encrypted, still mean that an encrypted root is there.
#[test]
fn repair_frees_nothing_of_a_root_without_its_subvolume_item() {
    let mut f = fixture(0xd9);
    let enc = f.enc;
    let owned = f.owned();
    f.v.crypt_lock(enc).unwrap();
    let k = Key::new(enc, T_SUBVOL, 0);
    let item = f.v.store.get(ROOT_TREE, &k).unwrap().unwrap();
    tamper(&mut f.v, |v| {
        assert!(v.store.delete(ROOT_TREE, &k).unwrap());
    });
    f.remount();
    let before = blocks_of(&mut f, &owned);
    let log = f.v.repair(TRUST).unwrap();
    assert!(mentions(
        &log.refused,
        &[&format!("{enc}"), "traces of an encrypted subvolume"]
    ));
    assert!(!mentions(&log.actions, &["freed leaked"]), "{log:?}");
    f.write_more(12);
    assert!(blocks_of(&mut f, &owned) == before);
    // With the item put back, nothing is lost.
    tamper(&mut f.v, |v| {
        v.store.insert(ROOT_TREE, k, &item).unwrap();
    });
    f.unlock();
    f.assert_data();
}

/// Damage in some other subvolume does not stop an encrypted one from being
/// mounted, and a mount that fails leaves nothing unlocked.
#[test]
fn mount_of_encrypted_root_survives_damage_elsewhere() {
    let mut f = fixture(0xda);
    let enc = f.enc;
    let snap = f.v.snapshot(b"snap", true).unwrap();
    f.write_more(1);
    f.v.reclaim_on_request = true;
    f.v.delete_subvol(snap).unwrap();
    let bad = f.v.store.root_of(snap).unwrap().block;
    let v = core::mem::replace(&mut f.v, vol_features(1024, 512, 0));
    let mut dev = v.into_dev();
    dev.write_block(bad, &[0; BLOCK]).unwrap();
    f.v = Volume::mount(dev, false, (5000, 0)).unwrap();
    // The deletion went on and left what it could not read.
    assert!(f.v.subvol_item(snap).is_err());
    let left = f.v.check().problems;
    assert!(mentions(&left, &["(leak)"]), "the damage is met: {left:?}");
    let key = f.v.crypt_unlock_check(enc, &f.key).unwrap();
    f.v.crypt_mount(&key).unwrap();
    assert_eq!(f.v.selected_subvol(), enc);
    // With a file open the selection cannot change: nothing is unlocked.
    f.v.select_inner(FIRST_SUBVOL).unwrap();
    f.v.crypt_lock(enc).unwrap();
    let (_, file, _, _) = f.files[0];
    f.v.open(file).unwrap();
    assert!(f.v.crypt_mount(&key).is_err());
    assert!(!f.v.crypt_is_unlocked(enc));
}

/// Random damage to the space accounting of both subvolumes, repaired first
/// with the encrypted root locked, then unlocked: no file ever changes, no
/// block in use is ever free, and the second repair leaves nothing to fix.
#[test]
fn repair_random_damage_never_loses_encrypted_data() {
    let mut hopeless = 0;
    for seed in 0..400u64 {
        let mut f = fixture(seed as u8);
        let enc = f.enc;
        let mut rng = Rng(seed * 7919 + 3);
        let locked = !seed.is_multiple_of(4);
        if locked {
            f.v.crypt_lock(enc).unwrap();
        }
        let owned = f.owned();
        for _ in 0..1 + rng.below(6) {
            damage(&mut f, &mut rng, &owned);
        }
        if rng.below(2) == 0 {
            f.remount();
            if !locked {
                f.unlock();
            }
        }
        // The one state nobody can see through without the key: the extent
        // item is lost, the bitmaps show the blocks as free, and there is no
        // checksum.
        let sums = f.v.checksummed().unwrap();
        if locked
            && owned.iter().any(|&(s, l)| {
                f.unrecorded(s)
                    && (s..s + l).any(|b| f.free_overlap(b, 1) && !sums.contains_any(b, b + 1))
            })
        {
            hopeless += 1;
            continue;
        }
        let before = blocks_of(&mut f, &owned);
        let opts = if rng.below(3) == 0 { SALVAGE } else { TRUST };
        let log = f.v.repair(opts).unwrap();
        if locked {
            assert!(mentions(&log.refused, &[&format!("{enc}"), "locked"]));
        }
        f.write_more(6);
        assert!(blocks_of(&mut f, &owned) == before, "seed {seed}: lost");
        if locked {
            f.unlock();
        }
        let lost = f.v.in_use_but_free().unwrap();
        assert!(lost.is_empty(), "seed {seed}: {lost:?} in use but free");
        let log = f.v.repair(TRUST).unwrap();
        assert!(log.after.ok(), "seed {seed}: {log:#?}");
        // Nor may the check without the key find anything.
        f.v.crypt_lock(enc).unwrap();
        assert_clean(&mut f.v);
        f.unlock();
        f.assert_data();
    }
    assert!(hopeless < 20, "{hopeless} of 400 volumes skipped");
}

fn damage(f: &mut Fixture, rng: &mut Rng, owned: &[(u64, u64)]) {
    let enc = f.enc;
    let kind = rng.below(8);
    let pick = |list: Vec<(Key, Vec<u8>)>, rng: &mut Rng| {
        let i = rng.below(list.len() as u64) as usize;
        list[i].clone()
    };
    let all = |v: &mut Volume<MemoryDisk>, tree, ty| -> Vec<(Key, Vec<u8>)> {
        let mut items = v.store.range(tree, Key::MIN, Key::MAX, usize::MAX).unwrap();
        items.retain(|(k, _)| k.ty == ty);
        items
    };
    // Extents of the core trees change in the damaging commit itself.
    let mut extents = all(&mut f.v, EXTENT_TREE, T_EXTENT);
    extents.retain(
        |(k, val)| match ExtentItem::decode(k, val).unwrap().backref {
            BackRef::Meta { owner, .. } => owner == enc || owner == FIRST_SUBVOL,
            _ => true,
        },
    );
    let extent = pick(extents, rng);
    let csums = all(&mut f.v, CSUM_TREE, T_CSUM);
    let csum = (!csums.is_empty()).then(|| pick(csums, rng));
    let free = f.v.store.free_runs().unwrap();
    let free = free[rng.below(free.len() as u64) as usize];
    let groups = f.v.store.test_counts();
    let group = groups[rng.below(groups.len() as u64) as usize];
    let bump = 1 + rng.below(5);
    let live = owned[rng.below(owned.len() as u64) as usize];
    let v = &mut f.v;
    let mut refused = false;
    v.store.begin().unwrap();
    match kind {
        0 | 1 => {
            assert!(v.store.delete(EXTENT_TREE, &extent.0).unwrap());
        }
        2 => {
            let mut item = ExtentItem::decode(&extent.0, &extent.1).unwrap();
            // A wrong reference count of a locked root's extent is out of
            // reach, so the second repair is the one that fixes it.
            item.refcount += bump;
            assert!(item.flags & EXT_META != 0 || item.backref.data_subvol().is_some());
            v.store
                .insert(EXTENT_TREE, extent.0, &item.encode())
                .unwrap();
        }
        5 | 6 => {
            // Show a live run of the encrypted root as free.
            v.store.abort();
            refused = v.store.test_mark(&[live], false).is_err();
        }
        7 => {
            // Give an extent to a wrong owner: none, the plain subvolume, or
            // the encrypted one.
            let mut item = ExtentItem::decode(&extent.0, &extent.1).unwrap();
            let to = [700, FIRST_SUBVOL, enc][bump as usize % 3];
            item.backref = match item.backref {
                BackRef::Meta { level, .. } => BackRef::Meta { owner: to, level },
                _ if bump > 2 => BackRef::Data {
                    subvol: to,
                    ino: 300,
                    offset: 0,
                },
                _ => BackRef::Encrypted { subvol: to },
            };
            v.store
                .insert(EXTENT_TREE, extent.0, &item.encode())
                .unwrap();
        }
        3 => {
            // (A few items hold them all: earlier damage can have taken the last.)
            if let Some(csum) = csum {
                assert!(v.store.delete(CSUM_TREE, &csum.0).unwrap());
            }
        }
        _ => {
            v.store.abort();
            refused = v.store.test_mark(&[free], true).is_err()
                || v.store.test_count(&[(group.0, group.2 ^ bump)]).is_err();
        }
    }
    // Earlier damage can make a commit refuse, with nothing written.
    let marked = matches!(kind, 4..=6);
    if refused || !marked && v.store.commit((3000, 0)).is_err() {
        v.store.abort();
        assert!(!v.store.needs_remount());
    }
    assert!(extent.0.objectid >= FIRST_DATA_BLOCK);
}

/// On a volume that never had an encrypted subvolume, one extent that claims
/// to be encrypted data must not stop the repair of the rest.
#[test]
fn repair_corrects_a_plain_extent_that_claims_to_be_encrypted() {
    for claimed in [FIRST_SUBVOL, 700] {
        let mut v = vol_features(8192, 2048, WITH_INLINE);
        let root = v.root().unwrap();
        let mut files = Vec::new();
        for i in 0..6u8 {
            let f = v.create(root, &[b'a' + i], 0o644).unwrap();
            v.write_at(f, 0, &[i + 1; 6 * BLOCK]).unwrap();
            files.push(f);
        }
        let refs = data_refs(&mut v, FIRST_SUBVOL);
        let get = |v: &mut Volume<MemoryDisk>, s, l| {
            let k = Key::new(s, T_EXTENT, l);
            let val = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
            (k, ExtentItem::decode(&k, &val).unwrap())
        };
        let (k0, mut item) = get(&mut v, refs[0].0, refs[0].1);
        item.backref = BackRef::Encrypted { subvol: claimed };
        let (k1, _) = get(&mut v, refs[1].0, refs[1].1);
        tamper(&mut v, |v| {
            v.store.insert(EXTENT_TREE, k0, &item.encode()).unwrap();
            // Another file's extent item is lost and its blocks are "free".
            assert!(v.store.delete(EXTENT_TREE, &k1).unwrap());
        });
        let lost = (k1.objectid, k1.offset);
        v.store.test_mark(&[lost], false).unwrap();
        let mut v = Volume::mount(v.into_dev(), false, (4000, 0)).unwrap();
        let log = v.repair(TRUST).unwrap();
        assert_ok(&log);
        assert!(log.refused.is_empty(), "{log:?}");
        assert!(mentions(&log.actions, &["owner corrected to 256"]));
        let root = v.root().unwrap();
        for i in 0..8 {
            let f = v.create(root, format!("n{i}").as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[99; 6 * BLOCK]).unwrap();
        }
        for (i, f) in files.iter().enumerate() {
            let mut b = vec![0u8; 6 * BLOCK];
            v.read_at(*f, 0, &mut b).unwrap();
            assert!(b.iter().all(|&x| x == i as u8 + 1), "file {i}");
        }
        assert_clean(&mut v);
    }
}

/// A recreated item of an encrypted node must satisfy the check, scrub and
/// resilver that run without the key.
#[test]
fn repair_keeps_node_generations_for_the_locked_check() {
    let mut f = fixture(0xdb);
    let enc = f.enc;
    f.write_more(3);
    let nodes = f.enc_nodes();
    let want: Vec<u64> = nodes.iter().map(|&b| f.extent(b).1.generation).collect();
    f.drop_extent_items(&nodes);
    assert_ok(&f.v.repair(TRUST).unwrap());
    let got: Vec<u64> = nodes.iter().map(|&b| f.extent(b).1.generation).collect();
    assert_eq!(got, want);
    f.v.crypt_lock(enc).unwrap();
    assert_clean(&mut f.v);
}

/// `--salvage` writes before the full rebuild: the locked root's top node is
/// safe then too, though its extent item is lost and it is listed as free.
#[test]
fn salvage_of_a_plain_tree_spares_the_locked_top_node() {
    let mut f = fixture(0xdc);
    let enc = f.enc;
    f.write_more(60);
    let top = f.v.store.root_of(enc).unwrap().block;
    let root = f.v.store.root_of(FIRST_SUBVOL).unwrap().block;
    let mut leaves = Vec::new();
    f.v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if n.is_leaf() && b != root {
                leaves.push(b);
            }
            Ok(())
        })
        .unwrap();
    f.drop_extent_items(&[top]);
    f.v.store.test_mark(&[(top, 1)], false).unwrap();
    let before = blocks_of(&mut f, &[(top, 1)]);
    let bad = *leaves.last().expect("several leaves");
    f.v.store.dev.write_block(bad, &[0; BLOCK]).unwrap();
    f.remount();
    super::fs::Volume::<MemoryDisk>::test_set_salvage_batch_items(8);
    let log = f.v.repair(SALVAGE).unwrap();
    super::fs::Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
    assert!(
        mentions(&log.actions, &["rebuilt subvolume 256"]),
        "{log:?}"
    );
    f.write_more(12);
    assert!(blocks_of(&mut f, &[(top, 1)]) == before);
    f.unlock();
}

/// Beside a damaged leaf nobody can say who uses an extent that names a subvolume which
/// does not exist. After the salvage everybody can: one run is enough.
#[test]
fn one_salvage_ends_the_trace_of_a_wrong_owner() {
    let mut f = fixture(0xd9);
    let enc = f.enc;
    f.write_more(60);
    let (start, ..) = *data_refs(&mut f.v, enc).last().unwrap();
    let (k, mut item) = f.extent(start);
    item.backref = BackRef::Encrypted { subvol: 999 };
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    let bad = super::repair_lost_tests::leaves(&mut f.v, FIRST_SUBVOL);
    let bad = bad.last().expect("a leaf").0;
    f.v.store.dev.write_block(bad, &[0; BLOCK]).unwrap();
    f.remount();
    f.unlock();
    let log = f.v.repair(SALVAGE).unwrap();
    assert!(
        mentions(&log.actions, &["rebuilt subvolume 256"]),
        "{log:?}"
    );
    assert!(!mentions(&log.refused, &["traces of"]), "{log:?}");
    assert_eq!(f.v.repair(TRUST).unwrap().actions.len(), 1);
    let (_, item) = f.extent(start);
    assert_eq!(item.backref, BackRef::Encrypted { subvol: enc });
    let left = f.v.check().problems;
    assert!(left.iter().all(|p| p.contains("lost data")), "{left:?}");
    f.files.retain(|x| x.0 == enc);
    f.assert_data();
}

/// A live extent that names a root being deleted is given back to the
/// subvolume that uses it before the delete goes on.
#[test]
fn repair_saves_live_data_from_an_interrupted_delete() {
    let mut f = fixture(0xdd);
    let enc = f.enc;
    f.v.reclaim_on_request = true;
    f.v.reclaim_items_per_txn = 4;
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(1).unwrap();
    let (last, ..) = *data_refs(&mut f.v, FIRST_SUBVOL).last().unwrap();
    let (k, mut item) = f.extent(last);
    item.backref = BackRef::Encrypted { subvol: enc };
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        // Let the scan pass over everything again.
        v.edit_subvol(enc, |sv| sv.cursor = Cursor::BEGIN).unwrap();
    });
    assert_ok(&f.v.repair(TRUST).unwrap());
    f.write_more(12);
    f.files.retain(|x| x.0 == FIRST_SUBVOL);
    f.assert_data();
    assert_clean(&mut f.v);
}

/// One mirror copy of an encrypted node is an older one with a valid
/// checksum, and the node's extent item is lost: the new item must name the
/// generation the tree uses, or scrub copies the old node over the good one.
#[test]
fn repair_and_scrub_keep_the_current_mirror_copy() {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let (enc, key) = create_enc_root_flags(&mut v, b"vault", 0xde, 40, 0);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..40u8 {
        let name = format!("file-{i:02}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 2 * BLOCK]).unwrap();
        files.push((f, i + 1));
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let mut leaf = 0;
    v.store
        .walk(enc, &mut |b, n| {
            if n.is_leaf() {
                leaf = b;
            }
            Ok(())
        })
        .unwrap();
    // The older copy: the same node with an earlier generation in its header.
    let mut old = [0u8; BLOCK];
    v.store.dev.read_block(leaf, &mut old).unwrap();
    let generation = super::format::get_u64(&old, 40);
    super::format::put_u64(&mut old, 40, generation - 1);
    crate::format::node::seal_node(&mut old);
    v.store.begin().unwrap();
    let k = Key::new(leaf, T_EXTENT, 1);
    assert!(v.store.delete(EXTENT_TREE, &k).unwrap());
    v.store.commit((3000, 0)).unwrap();
    let at = v.store.dev.place_on(0, leaf).unwrap();
    let mut members = closed(v);
    members[0].write_block(at, &old).unwrap();
    let mut v = mount(members, false);
    v.crypt_unlock(enc, &key).unwrap();
    let log = v.repair(TRUST).unwrap();
    assert_ok(&log);
    // The old copy is the bad one, and nothing else is.
    let bad = bad_copies(&mut v);
    assert_eq!(bad, [format!("block {leaf} on member 0 (block {at})")]);
    let scrub = v.scrub().unwrap();
    assert_eq!((scrub.healed, scrub.unrecoverable), (1, 0), "{scrub:?}");
    v.crypt_lock(enc).unwrap();
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    for (f, x) in files {
        let mut b = vec![0u8; 2 * BLOCK];
        assert_eq!(v.read_at(f, 0, &mut b).unwrap(), b.len());
        assert!(b.iter().all(|&y| y == x));
    }
}

/// A delete frees a node only if one of its copies says that it is a node of
/// this subvolume. If the good copy cannot be read, or its member is away, the
/// node stays, and the subvolume item too, so that a repair can go on later.
#[test]
fn a_node_that_nothing_proves_stays() {
    let mut v = new_pool(3, PROFILE_MIRROR2);
    let (enc, _) = create_enc_root_flags(&mut v, b"vault", 0xde, 40, 0);
    let top = v.subvol_item(enc).unwrap().root.block;
    let (k, val) = v.store.extent_containing(top).unwrap();
    let item = super::store::ExtentItem::decode(&k, &val).unwrap();
    let at: Vec<(usize, u64)> = (0..3)
        .filter_map(|m| v.store.dev.place_on(m, top).map(|p| (m, p)))
        .collect();
    let members = v.into_dev().into_devices();
    for (good, bad) in [(at[0], at[1]), (at[1], at[0])] {
        for away in [false, true] {
            let mut devs: Vec<Flaky> = members.iter().cloned().map(Flaky::new).collect();
            let d = &mut devs[bad.0].inner;
            d.write_block(bad.1, &[0; BLOCK]).unwrap();
            let faults = devs[good.0].faults.clone();
            if away {
                devs.remove(good.0);
            }
            let v = mount(devs, false);
            if !away {
                assert_eq!(v.store.node_to_drop(top, &item, enc), Ok(ToDrop::Its));
                // Not another subvolume's, and not of another commit or level.
                assert_eq!(v.store.node_to_drop(top, &item, enc + 1), Ok(ToDrop::Other));
                let mut other = item;
                other.generation += 1;
                assert_eq!(v.store.node_to_drop(top, &other, enc), Ok(ToDrop::Other));
                faults.borrow_mut().blocks = vec![(good.1, u64::MAX)];
            }
            assert_eq!(
                v.store.node_to_drop(top, &item, enc),
                Ok(ToDrop::Other),
                "away {away}"
            );
        }
    }
}

/// A node of a subvolume being deleted is damaged: everything else goes, the
/// node and the subvolume item stay, no mount tries again and again, and a
/// repair ends the deletion.
#[test]
fn a_damaged_node_keeps_the_subvolume_item() {
    let mut f = fixture(0xe4);
    let enc = f.enc;
    let nodes = f.enc_nodes();
    assert!(nodes.len() > 2);
    let bad = nodes[1];
    let empty = vol_features(1024, 512, 0);
    let mut dev = core::mem::replace(&mut f.v, empty).into_dev();
    dev.write_block(bad, &[0x77; BLOCK]).unwrap();
    f.v = Volume::mount(dev, false, (5000, 0)).unwrap();
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    assert!(!f.v.reclaim_pending().unwrap());
    let sv = f.v.subvol_item(enc).unwrap();
    assert_ne!(sv.flags & SUBVOL_DELETING, 0);
    assert_eq!(sv.cursor.key.offset, bad);
    assert!(data_refs(&mut f.v, enc).is_empty());
    for &b in &nodes {
        let k = Key::new(b, T_EXTENT, 1);
        let kept = f.v.store.get(EXTENT_TREE, &k).unwrap().is_some_and(|v| {
            let item = ExtentItem::decode(&k, &v).unwrap();
            matches!(item.backref, BackRef::Meta { owner, .. } if owner == enc)
        });
        assert_eq!(kept, b == bad, "{b}");
    }
    // The same after the next mount.
    let empty = vol_features(1024, 512, 0);
    let dev = core::mem::replace(&mut f.v, empty).into_dev();
    f.v = Volume::mount(dev, false, (6000, 0)).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    assert!(!f.v.reclaim_pending().unwrap());
    assert_eq!(f.v.subvol_item(enc).unwrap().cursor.key.offset, bad);

    assert_ok(&f.v.repair(TRUST).unwrap());
    assert!(f.v.subvol_item(enc).is_err());
    assert_clean(&mut f.v);
    f.files.retain(|x| x.0 == FIRST_SUBVOL);
    f.assert_data();
}

/// While one encrypted root is being deleted, a node of another, locked one
/// whose extent item names the first is not freed with it.
#[test]
fn delete_of_one_root_spares_the_nodes_of_another() {
    for readable in [true, false] {
        delete_beside_wrong_owners(readable);
    }
}

/// With `readable` false the device cannot read the nodes that would say
/// whose they are.
fn delete_beside_wrong_owners(readable: bool) {
    let mut f = fixture(0xdf);
    let enc = f.enc;
    let (other, other_key) = create_enc_root_flags(&mut f.v, b"other", 0x11, 60, 0);
    f.v.crypt_unlock(other, &other_key).unwrap();
    f.v.select_subvol(other).unwrap();
    let root = f.v.root().unwrap();
    for i in 0..60 {
        let name = format!("a rather long file name {i}");
        f.v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    let nodes = f.enc_nodes();
    f.v.crypt_lock(enc).unwrap();
    for &b in &nodes {
        let (k, mut item) = f.extent(b);
        let BackRef::Meta { level, .. } = item.backref else {
            panic!("{item:?}")
        };
        item.backref = BackRef::Meta {
            owner: other,
            level,
        };
        tamper(&mut f.v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        });
    }
    let runs: Vec<(u64, u64)> = nodes.iter().map(|&b| (b, 1)).collect();
    let before = blocks_of(&mut f, &runs);
    let empty = vol_features(1024, 512, 0);
    let dev = Flaky::new(core::mem::replace(&mut f.v, empty).into_dev());
    let faults = dev.faults.clone();
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    if !readable {
        faults.borrow_mut().blocks = nodes.iter().map(|&b| (b, u64::MAX)).collect();
    }
    v.delete_subvol(other).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    f.v = Volume::mount(v.into_dev().inner, false, (5000, 0)).unwrap();
    f.write_more(12);
    assert!(blocks_of(&mut f, &runs) == before);
    f.unlock();
    f.assert_data();
}

/// Deletion marks on live files and directories of an encrypted root: repair
/// and reclamation leave these alone.
#[test]
fn stray_marks_delete_nothing() {
    let mut f = fixture(0xe1);
    let enc = f.enc;
    let live: Vec<u64> = f
        .files
        .iter()
        .filter(|x| x.0 == enc)
        .map(|x| x.1.ino)
        .collect();
    f.v.select_subvol(enc).unwrap();
    let root = f.v.root().unwrap();
    let d = f.v.mkdir(root, b"dir", 0o755).unwrap();
    f.v.create(d, b"inside", 0o644).unwrap();
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    tamper(&mut f.v, |v| {
        for ino in [root.ino, d.ino, live[0], live[1]] {
            v.store.mark_set(enc, ino).unwrap();
        }
    });
    for opts in [TRUST, SALVAGE] {
        f.v.repair(opts).unwrap();
        f.v.reclaim(u64::MAX).unwrap();
        f.assert_data();
        f.v.select_subvol(enc).unwrap();
        let d = f.v.lookup(root, b"dir").unwrap();
        f.v.lookup(d, b"inside").unwrap();
        f.v.select_subvol(FIRST_SUBVOL).unwrap();
    }
}

/// A leaked extent that claims to be encrypted data of the plain subvolume
/// is just a leak: no key slots exist, and the tree can be read.
#[test]
fn repair_frees_a_leak_that_names_the_plain_subvolume() {
    let mut v = vol_features(8192, 2048, WITH_INLINE);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1; 6 * BLOCK]).unwrap();
    let (s, l, _) = data_refs(&mut v, FIRST_SUBVOL)[0];
    let k = Key::new(s, T_EXTENT, l);
    let val = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
    let mut item = ExtentItem::decode(&k, &val).unwrap();
    item.backref = BackRef::Encrypted {
        subvol: FIRST_SUBVOL,
    };
    tamper(&mut v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        let map = Key::new(f.ino, T_EXTENT_DATA, 0);
        assert!(v.store.delete(SV, &map).unwrap());
    });
    let log = v.repair(TRUST).unwrap();
    assert!(mentions(&log.actions, &["freed leaked extent"]), "{log:?}");
    assert_ok(&log);
}

/// The item of an extent names its first creator, which can be gone. One that no file can
/// be is corrected to a file that has the extent.
#[test]
fn repair_corrects_a_creator_that_cannot_be() {
    let bad = [
        (FIRST_SUBVOL, 0, 0),
        (FIRST_SUBVOL, u64::MAX, 0),
        (1 << 47, 257, 0),
        (FIRST_SUBVOL, 257, (1 << 63) + BLOCK as u64),
    ];
    for (subvol, ino, offset) in bad {
        let mut v = vol_features(8192, 2048, WITH_INLINE);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 6 * BLOCK]).unwrap();
        let (s, l, _) = data_refs(&mut v, FIRST_SUBVOL)[0];
        let k = Key::new(s, T_EXTENT, l);
        let val = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
        let good = ExtentItem::decode(&k, &val).unwrap();
        let mut item = good;
        item.backref = BackRef::Data {
            subvol,
            ino,
            offset,
        };
        tamper(&mut v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        });
        assert!(!v.check().ok(), "{subvol} {ino} {offset}");
        let log = v.repair(TRUST).unwrap();
        assert_ok(&log);
        let val = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
        assert_eq!(ExtentItem::decode(&k, &val), Ok(good));
    }
}

/// A leaked extent whose item names a number no subvolume can have is no trace of an
/// encrypted one: it is freed, and `--drop-tree` is not asked for.
#[test]
fn repair_frees_a_leak_that_names_an_impossible_subvolume() {
    for subvol in [5, 1 << 47] {
        let mut v = vol_features(8192, 2048, WITH_INLINE);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[1; 6 * BLOCK]).unwrap();
        let (s, l, _) = data_refs(&mut v, FIRST_SUBVOL)[0];
        let k = Key::new(s, T_EXTENT, l);
        let val = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
        let mut item = ExtentItem::decode(&k, &val).unwrap();
        item.backref = BackRef::Encrypted { subvol };
        tamper(&mut v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
            let map = Key::new(f.ino, T_EXTENT_DATA, 0);
            assert!(v.store.delete(SV, &map).unwrap());
        });
        let log = v.repair(TRUST).unwrap();
        assert!(mentions(&log.actions, &["freed leaked extent"]), "{log:?}");
        assert!(!mentions(&log.refused, &["encrypted"]), "{log:?}");
        assert_ok(&log);
    }
}

/// A node of an unlocked encrypted subvolume that the device cannot read now is not
/// damaged: repair ends with the read error, and works when the block can be read again.
#[test]
fn repair_does_not_call_an_unreadable_subvolume_damaged() {
    let mut f = fixture(0xe2);
    let nodes = f.enc_nodes();
    let empty = vol_features(1024, 512, 0);
    let dev = Flaky::new(core::mem::replace(&mut f.v, empty).into_dev());
    let faults = dev.faults.clone();
    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    v.crypt_unlock(f.enc, &f.key).unwrap();
    faults.borrow_mut().blocks = nodes.iter().map(|&b| (b, u64::MAX)).collect();
    let r = v.repair(TRUST);
    assert!(matches!(r, Err(NxfsError::Io)), "{r:?}");
    faults.borrow_mut().blocks.clear();
    let log = v.repair(TRUST).unwrap();
    assert!(!mentions(&log.refused, &["damaged"]), "{log:?}");
    assert_ok(&log);
    assert!(v.store.is_root_unlocked(f.enc));
    f.v = Volume::mount(v.into_dev().inner, false, (5000, 0)).unwrap();
    f.unlock();
    f.assert_data();
}

/// A leak that says it is plain data of an encrypted subvolume: its tags go with it, and
/// for that the trees of the subvolume must be right. So it is not among what is given
/// back early on a full volume.
#[test]
fn a_leak_that_names_an_encrypted_subvolume_waits() {
    let mut f = fixture(72);
    let backref = BackRef::Data {
        subvol: f.enc,
        ino: 9999,
        offset: 0,
    };
    let (mut at, enc) = (0, BackRef::Encrypted { subvol: f.enc });
    tamper(&mut f.v, |v| {
        at = v.store.alloc_data(1, None, enc).unwrap().0
    });
    let (k, item) = f.v.store.extent_containing(at).unwrap();
    let mut item = ExtentItem::decode(&k, &item).unwrap();
    item.backref = backref;
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    assert_eq!(f.v.test_free_leaks(), Ok(0));
    let log = f.v.repair(RepairOptions::default()).unwrap();
    let freed = format!("freed leaked extent ({at}, 1)");
    assert!(mentions(&log.actions, &[&freed]), "{log:#?}");
    assert_ok(&log);
    f.assert_data();
}

/// The counter for new inodes of an encrypted subvolume is in its own tree: a
/// low one overwrites nothing, and a repair with the key corrects it.
#[test]
fn a_low_inode_counter_overwrites_nothing() {
    let mut f = fixture(71);
    let k = Key::new(0, T_CRYPT_META, 0);
    f.v.select_subvol(f.enc).unwrap();
    let root = f.v.root().unwrap();
    let good = f.v.store.get(f.enc, &k).unwrap().unwrap();
    let mut meta = CryptMetaItem::decode(&good).unwrap();
    let next = meta.next_ino;
    meta.next_ino = f.files.iter().find(|x| x.0 == f.enc).unwrap().1.ino;
    f.v.store.begin().unwrap();
    f.v.store.insert(f.enc, k, &meta.encode()).unwrap();
    f.v.store.commit((1, 0)).unwrap();
    for _ in 0..2 {
        let r = f.v.create(root, b"new", 0o644);
        assert_eq!(r, Err(NxfsError::Corrupted));
    }
    // Locked, it is left alone.
    f.remount();
    f.v.repair(RepairOptions::default()).unwrap();
    f.unlock();
    let log = f.v.repair(RepairOptions::default()).unwrap();
    assert!(
        mentions(&log.actions, &["counter for new inodes"]),
        "{log:#?}"
    );
    assert!(log.after.ok(), "{log:#?}");
    f.v.select_subvol(f.enc).unwrap();
    assert_eq!(f.v.create(root, b"new", 0o644).unwrap().ino, next);
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    assert_clean(&mut f.v);
    f.assert_data();
}

/// A damaged deleted file in an encrypted subvolume stops no sync either.
#[test]
fn a_damaged_deleted_file_does_not_stop_a_sync() {
    let mut f = fixture(72);
    f.v.select_subvol(f.enc).unwrap();
    let root = f.v.root().unwrap();
    let gone = super::repair_lost_tests::scattered(&mut f.v, "gone", 300);
    f.v.open(gone).unwrap();
    f.v.unlink(root, b"gone").unwrap();
    let leaf = super::repair_lost_tests::extent_leaves(&mut f.v, f.enc, gone.ino)[1].0;
    f.v.store.dev.write_block(leaf, &[0; BLOCK]).unwrap();
    for unlock in [false, true] {
        f.remount();
        if unlock {
            f.unlock();
            f.v.select_subvol(f.enc).unwrap();
        }
        let root = f.v.root().unwrap();
        let g = f.v.create(root, b"more", 0o644).unwrap();
        f.v.write_at(g, 0, &[5; 9000]).unwrap();
        assert_eq!(f.v.fsync(g), Ok(()), "unlocked {unlock}");
        assert_eq!(f.v.sync(), Ok(()), "unlocked {unlock}");
    }
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    f.assert_data();
}

/// Deletes a new file and leaves its reclamation to do.
fn delete_later(v: &mut Volume<MemoryDisk>, name: &str) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    v.write_at(f, 0, &[9; 3 * BLOCK]).unwrap();
    v.open(f).unwrap();
    v.unlink(root, name.as_bytes()).unwrap();
    v.forget_handle(f.ino);
    f
}

/// A checksum item that cannot be decoded, over data that is deleted: it kept
/// the file, or the whole encrypted subvolume, from ever being freed.
#[test]
fn a_malformed_checksum_does_not_stop_a_deletion() {
    for whole in [false, true] {
        let mut f = fixture(77);
        let enc = f.enc;
        if !whole {
            f.v.select_subvol(enc).unwrap();
        }
        let start = if whole {
            data_refs(&mut f.v, enc)[0].0
        } else {
            let map = Key::new(f.files[13].1.ino, T_EXTENT_DATA, 0);
            let val = f.v.store.get(SV, &map).unwrap().unwrap();
            FileExtent::decode(&val).unwrap().disk_start
        };
        let k = Key::new(Checksums::start(start), T_CSUM, 0);
        let mut val = f.v.store.get(CSUM_TREE, &k).unwrap().unwrap();
        val.push(0);
        tamper(&mut f.v, |v| {
            v.store.insert(CSUM_TREE, k, &val).unwrap();
        });
        if whole {
            f.v.delete_subvol(enc).unwrap();
        } else {
            let root = f.v.root().unwrap();
            f.v.unlink(root, b"f1").unwrap();
        }
        f.v.sync().unwrap();
        while f.v.reclaim_pending().unwrap() {
            f.v.reclaim(8).unwrap();
        }
        assert_eq!(f.v.damaged_pending(), 0, "whole {whole}");
        assert!(f.unrecorded(start), "whole {whole}");
        f.v.select_subvol(FIRST_SUBVOL).unwrap();
        if whole {
            assert_eq!(f.enc_nodes(), [0u64; 0]);
        }
        // The item held nothing, so the rest of its window has no checksums.
        let r = f.v.check();
        assert!(!r.ok(), "the window has other data");
        assert!(
            r.problems.iter().all(|p| p.contains("no checksum")),
            "{:#?}",
            r.problems
        );
        assert_ok(&f.v.repair(TRUST).unwrap());
    }
}

/// With a budget of one transaction a call must get past a damaged file too. It
/// spent the budget on the failed try of several files, every time again.
#[test]
fn small_budgets_get_past_a_damaged_deleted_file() {
    for encrypted in [false, true] {
        for budget in [1, 2, 3, 16] {
            let mut f = fixture(79);
            let sv = if encrypted { f.enc } else { FIRST_SUBVOL };
            f.v.select_subvol(sv).unwrap();
            f.v.reclaim_on_request = true;
            let gone: Vec<InodeRef> = (0..12)
                .map(|i| delete_later(&mut f.v, &format!("x{i}")))
                .collect();
            let k = Key::new(gone[5].ino, T_INODE, 0);
            tamper(&mut f.v, |v| {
                v.store.insert(sv, k, &[9; 20]).unwrap();
            });
            let (mut calls, mut done) = (0, 0);
            while f.v.reclaim_pending().unwrap() {
                done += f.v.reclaim(budget).unwrap();
                calls += 1;
                assert!(calls < 50, "encrypted {encrypted} budget {budget}: {done}");
            }
            assert_eq!((done, f.v.damaged_pending()), (11, 1));
        }
    }
}

/// A damaged mapping in a plain subvolume leads to data of a locked encrypted
/// one, in an inode that is missing and in a deleted file. Nobody can count the
/// references of that data: it is not freed.
#[test]
fn a_plain_mapping_never_frees_encrypted_data() {
    for deleted in [false, true] {
        let mut f = fixture(0xe7);
        let enc = f.enc;
        let owned = f.owned();
        let start = data_refs(&mut f.v, enc)[3].0;
        f.v.crypt_lock(enc).unwrap();
        let root = f.v.root().unwrap();
        let mut ino = 9000;
        if deleted {
            let victim = f.v.create(root, b"victim", 0o644).unwrap();
            f.v.write_at(victim, 0, &[1; BLOCK]).unwrap();
            f.v.open(victim).unwrap();
            f.v.unlink(root, b"victim").unwrap();
            f.v.sync().unwrap();
            ino = victim.ino;
        }
        let e = FileExtent::written(start, 1, f.v.store.generation());
        tamper(&mut f.v, |v| {
            let k = Key::new(ino, T_EXTENT_DATA, 0);
            v.store.insert(FIRST_SUBVOL, k, &e.encode()).unwrap();
        });
        let before = blocks_of(&mut f, &owned);
        f.remount();
        for _ in 0..2 {
            let log = f.v.repair(RepairOptions::default()).unwrap();
            assert!(!f.unrecorded(start), "deleted {deleted}: {log:#?}");
            assert!(!f.free_overlap(start, 1), "deleted {deleted}: {log:#?}");
        }
        f.write_more(12);
        assert!(blocks_of(&mut f, &owned) == before, "deleted {deleted}");
        f.unlock();
        f.assert_data();
    }
}

/// The counter for new entries of a directory in an encrypted subvolume is too
/// low: no entry is overwritten, a check with the key says so, and a repair with
/// the key corrects it. Without the key both leave it alone.
#[test]
fn a_low_directory_counter_overwrites_nothing() {
    let mut f = fixture(73);
    let k = Key::new(ROOT_INO, T_INODE, 0);
    f.v.select_subvol(f.enc).unwrap();
    let root = f.v.root().unwrap();
    let mut i = f.v.getattr(root).unwrap();
    i.next_index = 5;
    f.v.store.begin().unwrap();
    f.v.store.insert(f.enc, k, &i.encode()).unwrap();
    f.v.store.commit((1, 0)).unwrap();
    assert_eq!(f.v.create(root, b"new", 0o644), Err(NxfsError::Corrupted));
    let counter = "the counter for new entries is 5";
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    assert!(mentions(&f.v.check().problems, &[counter]));
    f.remount();
    let log = f.v.repair(RepairOptions::default()).unwrap();
    assert!(!mentions(&log.actions, &["next_index"]), "{log:#?}");
    f.unlock();
    assert!(mentions(&f.v.check().problems, &[counter]));
    let log = f.v.repair(RepairOptions::default()).unwrap();
    assert!(mentions(&log.actions, &["raised next_index 5"]), "{log:#?}");
    assert!(log.after.ok(), "{log:#?}");
    f.v.select_subvol(f.enc).unwrap();
    f.v.create(root, b"new", 0o644).unwrap();
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    assert_clean(&mut f.v);
    f.assert_data();
}

/// The extent item of a node has the generation of another one. Scrub and a
/// rebuild know the current copies of an encrypted node by it.
#[test]
fn repair_corrects_the_generation_of_a_node() {
    // The node (top or a leaf, encrypted or plain), and how its item is wrong.
    for case in 0..8u32 {
        let (leaf, plain, copied) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
        let ctx = format!("leaf {leaf}, plain {plain}, copied {copied}");
        let mut v = new_pool(2, PROFILE_MIRROR2);
        let (enc, key) = create_enc_root_flags(&mut v, b"vault", 0xde, 40, 0);
        v.crypt_unlock(enc, &key).unwrap();
        for sv in [FIRST_SUBVOL, enc] {
            v.select_subvol(sv).unwrap();
            let root = v.root().unwrap();
            for i in 0..60u8 {
                let f = v
                    .create(root, format!("file-{i:02}").as_bytes(), 0o644)
                    .unwrap();
                v.write_at(f, 0, &[i + 1; 2 * BLOCK]).unwrap();
            }
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
        let tree = if plain { FIRST_SUBVOL } else { enc };
        let mut nodes = Vec::new();
        v.store
            .walk(tree, &mut |b, n| {
                nodes.push((b, n.level));
                Ok(())
            })
            .unwrap();
        let top = nodes.iter().map(|n| n.1).max().unwrap();
        let want = if leaf { 0 } else { top };
        assert!(top > 0, "{ctx}");
        let item = |v: &mut Volume<_>, b: u64| {
            let k = Key::new(b, T_EXTENT, 1);
            ExtentItem::decode(&k, &v.store.get(EXTENT_TREE, &k).unwrap().unwrap()).unwrap()
        };
        let hit = nodes.iter().find(|n| n.1 == want).unwrap().0;
        let old = item(&mut v, hit);
        let mut bad = old;
        if copied {
            bad = nodes
                .iter()
                .map(|n| item(&mut v, n.0))
                .find(|i| i.generation != old.generation)
                .unwrap();
        } else {
            bad.generation -= 1;
        }
        let k = Key::new(hit, T_EXTENT, 1);
        v.store.begin().unwrap();
        v.store.insert(EXTENT_TREE, k, &bad.encode()).unwrap();
        v.store.commit((3000, 0)).unwrap();

        let r = v.check();
        let line = format!("meta extent {hit}: generation {}", bad.generation);
        assert!(mentions(&r.problems, &[&line]), "{ctx}: {:#?}", r.problems);
        let log = v.repair(TRUST).unwrap();
        assert!(log.after.ok(), "{ctx}: {:#?}", log.after.problems);
        assert_eq!(item(&mut v, hit), old, "{ctx}");
        assert!(mentions(&log.actions, &[&format!("extent {hit}: ")]));
        assert_eq!(bad_copies(&mut v), Vec::<String>::new(), "{ctx}");
        let log = v.repair(TRUST).unwrap();
        assert!(!mentions(&log.actions, &["corrected"]), "{ctx}: {log:#?}");
        v.crypt_lock(enc).unwrap();
        let r = v.check();
        assert!(r.ok(), "{ctx}: {:#?}", r.problems);
    }
}

/// A report can end up in a log or in a mail. No line of a check or a
/// repair has a name from an encrypted subvolume, whatever is damaged.
#[test]
fn no_report_shows_an_encrypted_name() {
    const WORD: &str = "confidential";
    let bytes = format!("{:?}", WORD.as_bytes());
    let bytes = bytes.trim_matches(['[', ']']);
    // The lines with the word.
    let shows = |lines: &[&[String]]| -> Vec<String> {
        let all = lines.iter().flat_map(|l| l.iter());
        all.filter(|l| l.contains(WORD) || l.contains(bytes))
            .cloned()
            .collect()
    };
    let mut v = vol_features(8192, 2048, 0);
    let (enc, key) = create_enc_root_flags(&mut v, b"vault", 0xc4, 40, 0);
    v.crypt_unlock(enc, &key).unwrap();
    for sv in [FIRST_SUBVOL, enc] {
        v.select_subvol(sv).unwrap();
        let root = v.root().unwrap();
        let d = v
            .mkdir(root, format!("{WORD}-dir").as_bytes(), 0o755)
            .unwrap();
        for i in 0..60 {
            let name = format!("{WORD}-{i}");
            let f = v.create(d, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[7; 100]).unwrap();
            if i < 2 {
                let link = format!("{WORD}-link-{i}");
                v.link(f, root, link.as_bytes()).unwrap();
                let attr = format!("user.{WORD}");
                v.set_xattr(f, attr.as_bytes(), WORD.as_bytes(), 0).unwrap();
            }
        }
        v.symlink(d, format!("{WORD}-sym").as_bytes(), WORD.as_bytes())
            .unwrap();
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert_clean(&mut v);
    let mut damage = Vec::new();
    for sv in [FIRST_SUBVOL, enc] {
        // One item of every kind for the first files, damaged in some ways.
        let items = v
            .store
            .range(sv, Key::MIN, Key::new(262, 0, 0), usize::MAX)
            .unwrap();
        let mut n = BTreeMap::new();
        for (k, _) in items {
            let seen = n.entry((k.objectid, k.ty)).or_insert(0);
            *seen += 1;
            if *seen <= 2 && k.ty != T_CRYPT_META {
                damage.extend([0, 1, 2].map(|how| (sv, Some((k, how)), 0)));
            }
        }
        // A node, and a block of data.
        let mut leaves = Vec::new();
        v.store
            .walk(sv, &mut |b, n| {
                if n.is_leaf() {
                    leaves.push(b);
                }
                Ok(())
            })
            .unwrap();
        damage.extend(leaves[1..].iter().map(|&b| (sv, None, b)));
        damage.push((sv, None, data_refs(&mut v, sv)[1].0));
    }
    let disk = v.into_dev();
    let mut found: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    let mut reported = 0;
    for (sv, item, block) in damage {
        let mut dev = disk.clone();
        if item.is_none() {
            dev.write_block(block, &[0; BLOCK]).unwrap();
        }
        let mut v = Volume::mount(dev, false, (5, 0)).unwrap();
        if v.crypt_unlock(enc, &key).is_err() {
            continue;
        }
        if let Some((k, how)) = item {
            tamper(&mut v, |v| {
                let value = v.store.get(sv, &k).unwrap().unwrap();
                let to = Key::new(k.objectid, k.ty, k.offset + 1);
                match how {
                    0 => assert!(v.store.delete(sv, &k).unwrap()),
                    // There twice, or in the wrong place.
                    1 => v.store.insert(sv, to, &value).unwrap(),
                    _ => {
                        assert!(v.store.delete(sv, &k).unwrap());
                        v.store.insert(sv, to, &value).unwrap();
                    }
                }
            });
        }
        let r = v.check();
        reported += usize::from(!r.ok() && sv == enc);
        let mut lines = shows(&[&r.problems, &r.pending, &r.notes]);
        for opts in [TRUST, SALVAGE] {
            // (Some damage stops it.)
            if let Ok(l) = v.repair(opts) {
                let a = &l.after;
                lines.extend(shows(&[&l.actions, &l.refused, &l.lost]));
                lines.extend(shows(&[&a.problems, &a.pending, &a.notes]));
                lines.extend(shows(&[&l.stopped.into_iter().collect::<Vec<_>>()]));
            }
        }
        found.entry(sv).or_default().extend(lines);
    }
    let secret = found.remove(&enc).unwrap();
    assert!(secret.is_empty(), "{secret:#?}");
    assert!(reported > 50, "{reported}");
    // The same damage in the plain subvolume: all these lines have names.
    let plain = found.remove(&FIRST_SUBVOL).unwrap();
    for what in [
        "damaged node",
        "damaged file",
        "collision chain",
        "no index twin",
        "duplicate name",
        "no matching inode ref",
        "has no entry",
        "duplicate hash entry",
        "duplicate xattr",
        "of missing inode",
        "in non-directory",
        "in directory",
    ] {
        assert!(plain.iter().any(|l| l.contains(what)), "{what}: {plain:#?}");
    }
}

/// The delete of an encrypted subvolume goes by the owner in the extent items.
/// Where those are wrong and name it, a live node of a plain subvolume stays.
#[test]
fn delete_of_an_encrypted_root_spares_plain_nodes() {
    let mut f = fixture(0xdf);
    let enc = f.enc;
    let nodes = |f: &mut Fixture| {
        let mut n = Vec::new();
        f.v.store
            .walk(FIRST_SUBVOL, &mut |b, _| {
                n.push(b);
                Ok(())
            })
            .unwrap();
        n
    };
    for b in nodes(&mut f) {
        let (k, mut item) = f.extent(b);
        let BackRef::Meta { level, .. } = item.backref else {
            panic!("{item:?}")
        };
        item.backref = BackRef::Meta { owner: enc, level };
        tamper(&mut f.v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        });
    }
    let live = nodes(&mut f);
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    for b in live {
        assert!(!f.free_overlap(b, 1), "live node {b} was freed");
    }
    f.write_more(12);
    f.files.retain(|x| x.0 == FIRST_SUBVOL);
    f.assert_data();
}

/// Data of a plain subvolume whose extent item names, by damage, the encrypted
/// one that is deleted. It is no data of that one (kind 2), so it stays, and the
/// deletion does not wait for it.
#[test]
fn delete_of_an_encrypted_root_spares_plain_data() {
    let mut f = fixture(0xe5);
    let enc = f.enc;
    let live = data_refs(&mut f.v, FIRST_SUBVOL);
    for &(start, ..) in &live {
        let (k, mut item) = f.extent(start);
        let BackRef::Data { ino, offset, .. } = item.backref else {
            panic!("{item:?}")
        };
        item.backref = BackRef::Data {
            subvol: enc,
            ino,
            offset,
        };
        tamper(&mut f.v, |v| {
            v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
        });
    }
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    assert_eq!(f.v.subvol_item(enc), Err(NxfsError::NotFound));
    for &(start, len, _) in &live {
        assert!(!f.free_overlap(start, len), "({start}, {len}) was freed");
    }
    f.write_more(12);
    f.files.retain(|x| x.0 == FIRST_SUBVOL);
    f.assert_data();
    assert_ok(&f.v.repair(TRUST).unwrap());
    f.assert_data();
}

/// Only the CRC in the extent item of a node is wrong. Then the item can mean
/// another node of this place, and stays until a repair.
#[test]
fn delete_compares_the_crc_of_a_node() {
    let mut f = fixture(0xe6);
    let enc = f.enc;
    let at = f.enc_nodes()[1];
    let (k, mut item) = f.extent(at);
    item.crc ^= 1;
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    let cursor = f.v.subvol_item(enc).unwrap().cursor;
    assert_eq!(cursor.key.offset, at);
    assert_eq!(f.extent(at).1, item);
    assert_ok(&f.v.repair(TRUST).unwrap());
    assert_eq!(f.v.subvol_item(enc), Err(NxfsError::NotFound));
    assert_clean(&mut f.v);
}

/// A living plain node that a file maps too, by damage, and whose extent item
/// names the subvolume that is deleted: the repair does not know whose it is,
/// and does not finish the deletion over it.
#[test]
fn repair_ends_no_deletion_over_a_block_in_use() {
    let mut f = fixture(0xe7);
    let enc = f.enc;
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    let root = f.v.root().unwrap();
    for i in 0..120 {
        let name = format!("a rather long file name {i}");
        f.v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    let (_, file, ..) = f.files[1];
    let map = Key::new(file.ino, T_EXTENT_DATA, 0);
    // A leaf that the change of the mapping does not copy.
    let mut node = 0;
    f.v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if let super::node::Body::Leaf(items) = &n.body
                && items.iter().all(|x| x.0 != map)
            {
                node = b;
            }
            Ok(())
        })
        .unwrap();
    assert_ne!(node, 0);
    let (k, mut item) = f.extent(node);
    item.backref = BackRef::Meta {
        owner: enc,
        level: 0,
    };
    let raw = f.v.store.get(SV, &map).unwrap().unwrap();
    let mut e = FileExtent::decode(&raw).unwrap();
    (e.disk_start, e.disk_len, e.compression) = (node, 1, 0);
    e.num_bytes = BLOCK as u64;
    tamper(&mut f.v, |v| {
        v.store.insert(SV, map, &e.encode()).unwrap();
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    assert_eq!(f.v.subvol_item(enc).unwrap().cursor.key.offset, node);
    let log = f.v.repair(TRUST).unwrap();
    assert_eq!(f.extent(node).1, item, "{log:#?}");
    assert!(f.v.subvol_item(enc).is_ok());
    f.write_more(12);
    f.files.retain(|x| x.0 == FIRST_SUBVOL && x.1 != file);
    f.assert_data();
    for i in 0..120 {
        let name = format!("a rather long file name {i}");
        f.v.lookup(root, name.as_bytes()).unwrap();
    }
}

/// The reference counts of all extents that belong to no volume tree.
fn counts(v: &mut Volume<MemoryDisk>) -> BTreeMap<u64, u64> {
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let items = items.unwrap().into_iter().filter(|x| x.0.ty == T_EXTENT);
    items
        .map(|(k, b)| (k.objectid, ExtentItem::decode(&k, &b).unwrap().refcount))
        .collect()
}

/// While a subvolume cannot be read, a count that seems too high can be right:
/// that of a node as well as that of data.
#[test]
fn repair_lowers_no_count_beside_what_it_cannot_read() {
    // A snapshot with a damaged root node, and a stray key slot with its number.
    let mut v = vol_features(8192, 2048, WITH_INLINE);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..60u8 {
        let name = format!("a rather long file name {i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 2 * BLOCK]).unwrap();
        files.push(f);
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    // (Its leaf is copied, so the data in it has two references.)
    v.setattr_with(
        files[0],
        &super::fs::SetAttr {
            mode: Some(0o600),
            ..Default::default()
        },
    )
    .unwrap();
    tamper(&mut v, |v| {
        let slot = Key::new(snap, T_CRYPT_ROOT, 0);
        v.store.insert(ROOT_TREE, slot, &[1; 8]).unwrap();
    });
    let bad = v.store.root_of(snap).unwrap();
    assert!(bad.level > 0);
    let before = counts(&mut v);
    let shared = |v: &mut Volume<MemoryDisk>, node| {
        let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
        items.unwrap().iter().any(|(k, b)| {
            k.ty == T_EXTENT
                && ExtentItem::decode(k, b).is_ok_and(|i| i.is_node() == node && i.refcount == 2)
        })
    };
    assert!(shared(&mut v, true) && shared(&mut v, false));
    let mut dev = v.into_dev();
    dev.write_block(bad.block, &[0x77; BLOCK]).unwrap();
    let mut v = Volume::mount(dev, false, (4000, 0)).unwrap();
    v.repair(TRUST).unwrap();
    let after = counts(&mut v);
    for (at, n) in before {
        assert_eq!(after.get(&at), Some(&n), "extent {at}");
    }

    // A locked subvolume, and a count in the plain one that is too high.
    let mut f = fixture(0xe8);
    let enc = f.enc;
    let (start, ..) = data_refs(&mut f.v, FIRST_SUBVOL)[0];
    let (k, mut item) = f.extent(start);
    item.refcount = 2;
    f.v.crypt_lock(enc).unwrap();
    tamper(&mut f.v, |v| {
        v.store.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    let log = f.v.repair(TRUST).unwrap();
    assert!(mentions(&log.refused, &["not lowered"]), "{log:#?}");
    assert_eq!(f.extent(start).1.refcount, 2);
    f.unlock();
    assert_ok(&f.v.repair(TRUST).unwrap());
    assert_eq!(f.extent(start).1.refcount, 1);
}

/// Without the key: data that lost its extent item and its bits still has its
/// checksums, so it is in use.
#[test]
fn repair_locked_keeps_what_has_a_checksum() {
    let mut f = fixture(0xe9);
    let enc = f.enc;
    let data = data_refs(&mut f.v, enc);
    f.v.crypt_lock(enc).unwrap();
    // (Preallocated blocks have none, and hold nothing.)
    let sums = f.v.checksummed().unwrap();
    let mut lost: Vec<(u64, u64)> = data.iter().map(|r| (r.0, r.1)).collect();
    lost.retain(|&(s, l)| (s..s + l).all(|b| sums.contains_any(b, b + 1)));
    assert!(lost.len() > 5);
    let starts: Vec<u64> = lost.iter().map(|r| r.0).collect();
    let before = blocks_of(&mut f, &lost);
    f.drop_extent_items(&starts);
    f.v.store.test_mark(&lost, false).unwrap();
    assert!(f.free_overlap(lost[0].0, lost[0].1));
    for opts in [SALVAGE, TRUST] {
        let log = f.v.repair(opts).unwrap();
        assert!(mentions(&log.refused, &["kept allocated", "encrypted"]));
        for &(s, l) in &lost {
            assert!(!f.free_overlap(s, l), "({s}, {l}) is free");
        }
    }
    f.write_more(200);
    assert!(blocks_of(&mut f, &lost) == before);
    f.unlock();
    assert_ok(&f.v.repair(TRUST).unwrap());
    f.assert_data();
}

/// A node has no checksum. If it lost its extent item and its bit, only the
/// number of used blocks shows that something is missing: the group stays closed.
#[test]
fn repair_locked_leaves_a_group_closed_that_misses_a_block() {
    let mut f = fixture(0xea);
    let enc = f.enc;
    let node = f.hidden_node();
    f.v.crypt_lock(enc).unwrap();
    let before = blocks_of(&mut f, &[(node, 1)]);
    f.drop_extent_items(&[node]);
    f.v.store.test_mark(&[(node, 1)], false).unwrap();
    let groups = f.v.store.test_counts();
    let &(start, len, used) = groups
        .iter()
        .find(|g| (g.0..g.0 + g.1).contains(&node))
        .unwrap();
    f.v.store.test_count(&[(start, used + 1)]).unwrap();
    f.remount();
    for opts in [SALVAGE, TRUST] {
        let log = f.v.repair(opts).unwrap();
        assert!(mentions(&log.refused, &["stays closed"]), "{log:#?}");
        assert_eq!(f.v.store.closed_groups().unwrap(), [(start, len)]);
    }
    f.write_more(200);
    assert!(blocks_of(&mut f, &[(node, 1)]) == before);
    // With the key it is known what is missing.
    f.unlock();
    assert_ok(&f.v.repair(TRUST).unwrap());
    assert!(f.v.store.closed_groups().unwrap().is_empty());
    f.assert_data();
}

/// A lost block of a bitmap is computed without the key only if nothing is
/// missing in its group.
#[test]
fn repair_locked_computes_a_lost_bitmap_only_if_all_fits() {
    for missing in [false, true] {
        let mut f = fixture(0xeb);
        let enc = f.enc;
        let node = f.hidden_node();
        f.v.crypt_lock(enc).unwrap();
        let before = blocks_of(&mut f, &[(node, 1)]);
        if missing {
            f.drop_extent_items(&[node]);
        }
        let groups = f.v.store.block_groups().unwrap();
        let (start, len) = *groups
            .iter()
            .find(|g| (g.0..g.0 + g.1).contains(&node))
            .unwrap();
        let (bitmap, _) = f.v.store.valid_bitmaps(start, start + len).unwrap()[0];
        let mut dev = core::mem::replace(&mut f.v, vol_features(1024, 512, 0)).into_dev();
        dev.write_block(bitmap, &[0x77; BLOCK]).unwrap();
        f.v = Volume::mount(dev, false, (5000, 0)).unwrap();
        let used = |f: &mut Fixture| {
            let counts = f.v.store.test_counts();
            counts.iter().find(|g| g.0 == start).unwrap().2
        };
        let n = used(&mut f);
        for _ in 0..2 {
            let log = f.v.repair(TRUST).unwrap();
            let closed = f.v.store.closed_groups().unwrap();
            if missing {
                assert_eq!(closed, [(start, len)], "{log:#?}");
                assert!(used(&mut f) <= n);
            } else {
                assert!(closed.is_empty(), "{log:#?}");
            }
        }
        f.write_more(200);
        assert!(blocks_of(&mut f, &[(node, 1)]) == before);
        f.unlock();
        assert_ok(&f.v.repair(TRUST).unwrap());
        assert!(f.v.store.closed_groups().unwrap().is_empty());
        f.assert_data();
    }
}

/// Change the item of subvolume `id`, as damage would, and give it a longer fixed
/// part, as a later version does: what stands there must survive everything.
fn damage_subvol(v: &mut Volume<MemoryDisk>, id: u64, f: impl FnOnce(&mut SubvolMut)) {
    let key = Key::new(id, T_SUBVOL, 0);
    let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
    if raw[104] == 176 {
        raw.splice(176..176, *b"new part");
        raw[104] = 184;
    }
    f(&mut SubvolMut::over(&mut raw).unwrap());
    tamper(v, |v| {
        v.store.insert(ROOT_TREE, key, &raw).map(|_| ()).unwrap()
    });
}

fn raw_subvol(v: &mut Volume<MemoryDisk>, id: u64) -> Vec<u8> {
    let key = Key::new(id, T_SUBVOL, 0);
    v.store.get(ROOT_TREE, &key).unwrap().unwrap()
}

type Change = fn(&mut SubvolMut);

fn set_kind(m: &mut SubvolMut, kind: u8) {
    let root = m.as_ref().root_as(kind);
    m.set_tree(Ptr40(root));
}

/// The fields of one encrypted subvolume contradict each other. It cannot be
/// opened, but all others can, it can be deleted, and a repair corrects it, also
/// without the key.
#[test]
fn a_contradiction_stops_only_its_own_subvolume() {
    let changes: [(&str, Change); 8] = [
        ("crypt_root", |m| {
            m.set_crypt_root(300);
        }),
        ("no crypt_root", |m| {
            m.set_crypt_root(0);
        }),
        ("flag 3", |m| {
            m.set_flags(0);
        }),
        ("flag 1", |m| {
            m.set_flags(SUBVOL_F_ENCRYPTED | SUBVOL_DELETING);
        }),
        ("state", |m| {
            m.set_state(STATE_DELETED);
        }),
        ("receiving", |m| {
            m.set_state(STATE_RECEIVING);
        }),
        ("cursor", |m| {
            let key = Key::new(3, 0, 0);
            m.set_cursor(Cursor {
                key,
                ..Cursor::BEGIN
            });
        }),
        ("kind", |m| set_kind(m, 9)),
    ];
    for (what, change) in changes {
        let mut f = fixture(0xec);
        let enc = f.enc;
        let (other, key) = create_enc_root_flags(&mut f.v, b"other", 0x77, 41, 0);
        f.v.crypt_lock(enc).unwrap();
        damage_subvol(&mut f.v, enc, change);
        let disk = f.v.into_dev();
        for repair in [false, true] {
            f.v = Volume::mount(disk.clone(), false, (5000, 0)).unwrap();
            let v = &mut f.v;
            let e = match what {
                "kind" => NxfsError::NotSupported,
                _ => NxfsError::Corrupted,
            };
            assert_eq!(v.crypt_unlock(enc, &f.key), Err(e));
            assert_eq!(v.select_subvol(enc), Err(e), "{what}");
            assert!(!v.check().ok());
            let list = v.list_subvols().unwrap();
            let of = |id| list.iter().find(|s| s.id == id).unwrap();
            assert_eq!((of(enc).damaged, of(other).damaged), (true, false));
            assert!(of(enc).encrypted && of(enc).name == b"vault");
            v.crypt_unlock(other, &key).unwrap();
            v.select_subvol(other).unwrap();
            v.root().unwrap();
            v.select_subvol(FIRST_SUBVOL).unwrap();
            if repair {
                let log = v.repair(TRUST).unwrap();
                assert!(
                    mentions(&log.actions, &["contradicted", &format!("{enc}")]),
                    "{what}: {log:#?}"
                );
                assert_ok(&log);
                assert_eq!(raw_subvol(v, enc)[176..184], *b"new part");
                let again = v.repair(TRUST).unwrap();
                assert!(!mentions(&again.actions, &["contradicted"]));
                f.unlock();
                f.assert_data();
                assert_ok(&f.v.repair(TRUST).unwrap());
            } else {
                v.set_durability(super::fs::Durability::PerCall).unwrap();
                v.delete_subvol(enc).unwrap();
                v.reclaim(u64::MAX).unwrap();
                assert_eq!(v.subvol_item(enc), Err(NxfsError::NotFound), "{what}");
                assert_clean(v);
                f.write_more(100);
                let mut files = f.files.clone();
                core::mem::swap(&mut files, &mut f.files);
                f.files.retain(|x| x.0 == FIRST_SUBVOL);
                f.assert_data();
                f.files = files;
            }
        }
    }
}

/// The same with a plain subvolume. One wrong sign of encryption makes no
/// encrypted one out of it: its tree is still given back as a plain one.
#[test]
fn a_contradiction_in_a_plain_subvolume_is_corrected() {
    let changes: [(&str, Change); 7] = [
        ("flag 3", |m| {
            m.set_flags(SUBVOL_F_ENCRYPTED);
        }),
        ("crypt_root", |m| {
            m.set_crypt_root(5);
        }),
        ("flag 1", |m| {
            m.set_flags(SUBVOL_DELETING);
        }),
        ("state", |m| {
            m.set_state(7);
        }),
        ("cursor", |m| {
            let key = Key::new(3, 0, 0);
            m.set_cursor(Cursor {
                key,
                ..Cursor::BEGIN
            });
        }),
        ("kind 2", |m| set_kind(m, 2)),
        ("kind 9", |m| set_kind(m, 9)),
    ];
    for (what, change) in changes {
        let mut v = vol_features(8192, 2048, WITH_INLINE);
        let root = v.root().unwrap();
        for i in 0..60u8 {
            let name = format!("a rather long file name {i}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[i + 1; 2 * BLOCK]).unwrap();
        }
        let copy = v.snapshot(b"copy", false).unwrap();
        v.select_subvol(copy).unwrap();
        let name = b"a rather long file name 7";
        v.unlink(root, name).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        damage_subvol(&mut v, copy, change);
        let disk = v.into_dev();
        for repair in [false, true] {
            let mut v = Volume::mount(disk.clone(), false, (5000, 0)).unwrap();
            // Its files can still be read if only its root is known to be one.
            if ["flag 3", "crypt_root", "flag 1"].contains(&what) {
                v.select_subvol(copy).unwrap();
                assert!(v.is_read_only());
                assert_eq!(v.lookup(root, name), Err(NxfsError::NotFound));
                let f = v.lookup(root, b"a rather long file name 8").unwrap();
                let mut b = [0; 2 * BLOCK];
                assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 2 * BLOCK);
                assert!(b == [9; 2 * BLOCK]);
                let r = v.create(root, b"new", 0o644);
                assert_eq!(r.unwrap_err(), NxfsError::ReadOnly);
                assert_eq!(v.snapshot(b"again", false), Err(NxfsError::Corrupted));
                v.select_subvol(FIRST_SUBVOL).unwrap();
                assert!(!v.is_read_only());
            } else {
                assert!(v.select_subvol(copy).is_err(), "{what}");
            }
            if repair {
                let log = v.repair(TRUST).unwrap();
                assert!(
                    mentions(&log.actions, &["contradicted", "not encrypted, in use"]),
                    "{what}: {log:#?}"
                );
                assert_ok(&log);
                assert_eq!(raw_subvol(&mut v, copy)[176..184], *b"new part");
                v.select_subvol(copy).unwrap();
                assert_eq!(v.lookup(root, name), Err(NxfsError::NotFound));
                v.select_subvol(FIRST_SUBVOL).unwrap();
            } else {
                v.delete_subvol(copy).unwrap();
                v.reclaim(u64::MAX).unwrap();
                // (With kind 2 in its pointer it counts as an encrypted one, and
                // the check of its nodes leaves them to a repair.)
                if what != "kind 2" {
                    assert_eq!(v.subvol_item(copy), Err(NxfsError::NotFound), "{what}");
                    assert_clean(&mut v);
                }
                assert_ok(&v.repair(TRUST).unwrap());
                assert_eq!(v.subvol_item(copy), Err(NxfsError::NotFound), "{what}");
            }
            v.lookup(root, name).unwrap();
        }
    }
}

/// The same with the default subvolume. The volume is mounted all the same, for the
/// other subvolumes and for a repair (FORMAT 7.1).
#[test]
fn a_default_subvolume_that_cannot_be_opened_stops_nobody() {
    let living = "a contradiction";
    let changes: [(&str, Change); 5] = [
        (living, |m| {
            m.set_flags(SUBVOL_F_ENCRYPTED);
        }),
        ("state", |m| {
            m.set_state(7);
        }),
        ("kind 9", |m| set_kind(m, 9)),
        ("being deleted", |m| {
            m.set_flags(SUBVOL_DELETING).set_state(STATE_DELETED);
        }),
        ("gone", |_| {}),
    ];
    for (what, change) in changes {
        let mut v = vol_features(8192, 2048, WITH_INLINE);
        let root = v.root().unwrap();
        v.create(root, b"file", 0o644).unwrap();
        let copy = v.snapshot(b"copy", false).unwrap();
        v.select_subvol(copy).unwrap();
        v.create(root, b"only here", 0o644).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        if what == "gone" {
            v.store.begin().unwrap();
            let (k, id) = (Key::new(0, super::format::T_DEFAULT_SUBVOL, 0), 999u64);
            v.store.insert(ROOT_TREE, k, &id.to_le_bytes()).unwrap();
            v.store.commit((4000, 0)).unwrap();
        } else {
            damage_subvol(&mut v, FIRST_SUBVOL, change);
        }
        let generation = v.store.generation();
        let mut v = Volume::mount(v.into_dev(), false, (5000, 0)).unwrap();
        assert!(v.store.generation() >= generation, "{what}");
        assert_eq!(v.mounted_fallback(), None);
        assert!(v.why_read_only().is_none(), "{what}");
        assert_eq!(v.is_any_selected(), what == living);
        assert!(v.is_read_only());
        if what == living {
            v.lookup(root, b"file").unwrap();
        } else {
            assert_eq!(v.root(), Err(NxfsError::NoDefaultSubvolume));
            assert!(v.lookup(root, b"file").is_err());
            assert!(v.create(root, b"new", 0o644).is_err());
            assert!(v.snapshot(b"again", false).is_err());
        }
        assert!(!v.check().ok(), "{what}");
        v.select_subvol(copy).unwrap();
        v.create(root, b"new", 0o644).unwrap();
        let mut v = Volume::mount(v.into_dev(), false, (5000, 0)).unwrap();
        let log = v.repair(TRUST).unwrap();
        assert_ok(&log);
        let lost = ["being deleted", "gone"].contains(&what);
        // (The one that was named is not there any more, or never was.)
        let new = match what {
            "being deleted" => copy,
            _ => FIRST_SUBVOL,
        };
        assert_eq!(
            mentions(&log.actions, &["default", "it is"]),
            lost,
            "{what}"
        );
        assert_eq!(v.default_subvol(), Ok(new), "{what}");
        assert!(!v.is_read_only() && v.root() == Ok(root), "{what}");
        v.lookup(root, b"file").unwrap();
        assert_eq!(v.lookup(root, b"only here").is_ok(), new == copy);
        v.create(root, b"more", 0o644).unwrap();
        assert_clean(&mut v);
    }
}

/// Nothing tells whether the deletion of this encrypted subvolume has begun: the
/// repair leaves it alone and frees nothing. The user can still delete it.
#[test]
fn repair_leaves_a_subvolume_alone_that_nobody_can_judge() {
    let mut f = fixture(0xed);
    let enc = f.enc;
    f.v.crypt_lock(enc).unwrap();
    damage_subvol(&mut f.v, enc, |m| {
        m.set_flags(SUBVOL_F_ENCRYPTED | SUBVOL_DELETING)
            .set_state(STATE_DELETED);
    });
    let owned = f.owned();
    let before = blocks_of(&mut f, &owned);
    let raw = raw_subvol(&mut f.v, enc);
    for opts in [SALVAGE, TRUST] {
        let log = f.v.repair(opts).unwrap();
        assert!(mentions(&log.refused, &["contradict", "left alone"]));
        assert!(!log.after.ok());
        assert_eq!(raw_subvol(&mut f.v, enc), raw);
    }
    f.write_more(100);
    assert!(blocks_of(&mut f, &owned) == before);
    f.v.delete_subvol(enc).unwrap();
    f.v.reclaim(u64::MAX).unwrap();
    assert_eq!(f.v.subvol_item(enc), Err(NxfsError::NotFound));
    assert_ok(&f.v.repair(TRUST).unwrap());
}

/// An encrypted subvolume lost its item, its key slots and the extent items of
/// its data. Its nodes still show that it was there: nothing is freed.
#[test]
fn repair_sees_a_lost_subvolume_by_its_nodes() {
    let mut f = fixture(0xee);
    let enc = f.enc;
    f.v.crypt_lock(enc).unwrap();
    let nodes: Vec<(u64, u64)> = f.enc_nodes().iter().map(|&b| (b, 1)).collect();
    let data: Vec<u64> = data_refs(&mut f.v, enc).iter().map(|r| r.0).collect();
    f.drop_extent_items(&data);
    tamper(&mut f.v, |v| {
        let (from, to) = (Key::new(enc, 0, 0), Key::new(enc + 1, 0, 0));
        let items = v.store.range(ROOT_TREE, from, to, usize::MAX).unwrap();
        for (k, _) in items {
            v.store.delete(ROOT_TREE, &k).unwrap();
        }
    });
    let before = blocks_of(&mut f, &nodes);
    let log = f.v.repair(TRUST).unwrap();
    assert!(
        mentions(&log.refused, &["traces", &format!("{enc}")]),
        "{log:#?}"
    );
    for &(b, _) in &nodes {
        assert!(!f.free_overlap(b, 1), "node {b} was freed");
    }
    f.write_more(100);
    assert!(blocks_of(&mut f, &nodes) == before);
}

/// A checksum of an encrypted block is lost: its tag decides which copy is right, so
/// no option is needed. Without the key nothing is guessed.
#[test]
fn repair_computes_checksums_by_the_tag() {
    let plain = RepairOptions::default();
    let mut f = fixture(0xc7);
    let enc = f.enc;
    let data = data_refs(&mut f.v, enc);
    let written = |f: &Fixture, b: u64| f.v.csum_get(b).unwrap().is_some();
    let (s, l) = data
        .iter()
        .map(|r| (r.0, r.1))
        .find(|&(s, l)| l > 1 && (s..s + l).all(|b| written(&f, b)))
        .unwrap();
    f.drop_csums(s, l);
    // One of them does not hold what was written.
    let mut bad = [0; BLOCK];
    f.v.store.dev.read_block(s, &mut bad).unwrap();
    let good = bad;
    bad[9] ^= 1;
    f.v.store.dev.write_block(s, &bad).unwrap();
    f.v.crypt_lock(enc).unwrap();
    f.v.repair(TRUST).unwrap();
    assert!((s..s + l).all(|b| !written(&f, b)));
    f.unlock();
    let log = f.v.repair(plain).unwrap();
    assert!(!written(&f, s) && (s + 1..s + l).all(|b| written(&f, b)));
    assert!(mentions(&log.refused, &[&format!("block {s}:"), "tag"]));
    f.v.store.dev.write_block(s, &good).unwrap();
    let log = f.v.repair(plain).unwrap();
    assert_ok(&log);
    assert!(mentions(&log.actions, &[&format!("block {s}:"), "its tag"]));
    f.assert_data();
    assert_clean(&mut f.v);
}

/// Tags of blocks that can have none, and items of the tag tree that cannot be
/// decoded, go, but only while nothing is hidden.
#[test]
fn repair_tidies_the_tag_tree() {
    let plain = RepairOptions::default();
    for hidden in [false, true] {
        let mut f = fixture(0xc8);
        let enc = f.enc;
        let free = f.v.store.free_runs().unwrap();
        let free = free.iter().max_by_key(|r| r.1).unwrap().0 + 300;
        let other = data_refs(&mut f.v, FIRST_SUBVOL)[0].0;
        let room = data_refs(&mut f.v, enc)
            .iter()
            .map(|r| r.0)
            .find(|&b| f.v.csum_get(b).unwrap().is_none())
            .unwrap();
        let node = f.hidden_node();
        let tags = tag_tree_id(enc);
        let window = Tags::start(free) + 128;
        let odd = [(window, T_CRYPT_TAG), (window, 50), (window + 64, 200)];
        let odd = odd.map(|(b, ty)| Key::new(b, ty, 0));
        tamper(&mut f.v, |v| {
            for b in [free, other, room, node] {
                v.store.tag_insert(enc, b, &[[0x55; 16]]).unwrap();
            }
            for k in odd {
                v.store.insert(tags, k, &[1; 23]).unwrap();
            }
            if hidden {
                let k = Key::new(200, T_ROOT_ITEM, 0);
                v.store.insert(ROOT_TREE, k, b"junk").unwrap();
            }
        });
        let has = |f: &Fixture, b: u64| f.v.store.tag_get_shared(enc, b).unwrap().is_some();
        assert!(!f.v.check().ok());
        if hidden {
            let log = f.v.repair(plain).unwrap();
            assert!(!log.after.ok());
            assert!(
                !has(&f, free) && has(&f, other) && has(&f, room),
                "{log:#?}"
            );
            for k in odd {
                assert!(f.v.store.get(tags, &k).unwrap().is_some());
            }
        }
        let log =
            f.v.repair(RepairOptions {
                drop_tree: hidden.then_some(200),
                ..plain
            })
            .unwrap();
        assert_ok(&log);
        assert!(mentions(&log.actions, &["tags of", &format!("{enc}")]));
        assert!(mentions(&log.actions, &["removed 3 tag items"]), "{log:#?}");
        assert!(![free, other, room, node].iter().any(|&b| has(&f, b)));
        f.assert_data();
        assert_clean(&mut f.v);
    }
}

/// Tags and checksums that were left over in free space go when the blocks are
/// allocated for a range in which nothing is written yet.
#[test]
fn unwritten_blocks_get_neither_an_old_tag_nor_an_old_checksum() {
    let mut f = fixture(0xc9);
    let enc = f.enc;
    let free = f.v.store.free_runs().unwrap();
    tamper(&mut f.v, |v| {
        for b in free.iter().flat_map(|r| r.0..r.0 + r.1) {
            v.store.tag_insert(enc, b, &[[0x55; 16]]).unwrap();
            v.store.csum_insert(b, &[0x55]).unwrap();
        }
    });
    f.v.select_subvol(enc).unwrap();
    let root = f.v.root().unwrap();
    let file = f.v.create(root, b"room", 0o644).unwrap();
    f.v.fallocate(file, 0, 0, 40 * BLOCK as u64).unwrap();
    let mut at = 0;
    while at < 40 {
        let k = Key::new(file.ino, T_EXTENT_DATA, at * BLOCK as u64);
        let e = super::fs::FileExtent::decode(&f.v.store.get(SV, &k).unwrap().unwrap()).unwrap();
        for b in e.disk_start..e.disk_start + e.lblocks() {
            assert!(f.v.store.tag_get_shared(enc, b).unwrap().is_none());
            assert!(f.v.csum_get(b).unwrap().is_none());
        }
        at += e.lblocks();
    }
}

/// With the key and the root node that it opens, a repair knows what a subvolume is,
/// whatever its fields say, also if nothing else could tell (REPAIR 2).
#[test]
fn a_key_proves_what_a_subvolume_is() {
    let changes: [(&str, Change); 6] = [
        ("undecided", |m| {
            m.set_flags(SUBVOL_F_ENCRYPTED | SUBVOL_DELETING)
                .set_state(STATE_DELETED);
        }),
        ("all marks", |m| {
            m.set_flags(SUBVOL_DELETING)
                .set_crypt_root(0)
                .set_state(STATE_DELETED);
        }),
        ("flag 3", |m| {
            m.set_flags(0);
        }),
        ("receiving", |m| {
            m.set_state(STATE_RECEIVING);
        }),
        ("kind 1", |m| set_kind(m, 1)),
        ("kind 9", |m| set_kind(m, 9)),
    ];
    for (what, change) in changes {
        let mut f = fixture(0xc9);
        let enc = f.enc;
        f.v.crypt_lock(enc).unwrap();
        damage_subvol(&mut f.v, enc, change);
        f.remount();
        let wrong = SlotKey::from_bytes(SlotType::KeyFile, &[0x31; 32]).unwrap();
        let r = f.v.crypt_unlock_check(enc, &wrong);
        assert_eq!(r.err(), Some(NxfsError::BadKey), "{what}");
        let tok = f.v.crypt_unlock_check(enc, &f.key).unwrap();
        // Only a repair may use it like this.
        assert!(f.v.crypt_unlock_with(&tok).is_err(), "{what}");
        assert!(!f.v.crypt_is_unlocked(enc));
        f.v.crypt_unlock_for_repair(&tok).unwrap();
        let log = f.v.repair(RepairOptions::default()).unwrap();
        assert_ok(&log);
        assert!(log.refused.is_empty(), "{what}: {log:#?}");
        let said = ["contradicted", "encrypted, in use"];
        assert!(mentions(&log.actions, &said), "{what}: {log:#?}");
        assert!(f.v.crypt_is_unlocked(enc));
        f.assert_data();
        f.remount();
        assert_clean(&mut f.v);
        f.unlock();
        f.assert_data();
    }
}

/// The key proves nothing if the root node is not the one that the item means, or if
/// the deletion has begun. And a repair that stops leaves the subvolume locked.
#[test]
fn a_key_alone_proves_nothing() {
    let undecided: Change = |m| {
        m.set_flags(SUBVOL_F_ENCRYPTED | SUBVOL_DELETING)
            .set_state(STATE_DELETED);
    };
    let mut f = fixture(0xca);
    let enc = f.enc;
    f.v.crypt_lock(enc).unwrap();
    damage_subvol(&mut f.v, enc, undecided);
    let disk = f.v.store.dev.clone();
    // Another tag.
    let raw = raw_subvol(&mut f.v, enc);
    let tag = SubvolRef::parse(&raw).unwrap().root_as(2).tag;
    let at = raw.windows(16).position(|w| *w == tag).unwrap();
    let mut other = raw.clone();
    other[at] ^= 1;
    let key = Key::new(enc, T_SUBVOL, 0);
    tamper(&mut f.v, |v| {
        v.store.insert(ROOT_TREE, key, &other).map(|_| ()).unwrap();
    });
    let tok = f.v.crypt_unlock_check(enc, &f.key).unwrap();
    let r = f.v.crypt_unlock_for_repair(&tok);
    assert_eq!(r, Err(NxfsError::Corrupted));
    assert!(!f.v.crypt_is_unlocked(enc));
    let log = f.v.repair(TRUST).unwrap();
    assert!(!log.after.ok());
    assert_eq!(raw_subvol(&mut f.v, enc), other);
    // A stop: the node of the plain subvolume is damaged.
    f.v = Volume::mount(disk.clone(), false, (5000, 0)).unwrap();
    let leaf = super::repair_lost_tests::leaves(&mut f.v, FIRST_SUBVOL)[0].0;
    let mut dev = disk.clone();
    dev.write_block(leaf, &[0; BLOCK]).unwrap();
    f.v = Volume::mount(dev, false, (5000, 0)).unwrap();
    let tok = f.v.crypt_unlock_check(enc, &f.key).unwrap();
    f.v.crypt_unlock_for_repair(&tok).unwrap();
    assert!(f.v.repair(RepairOptions::default()).is_err());
    assert_eq!(raw_subvol(&mut f.v, enc), raw);
    assert!(!f.v.crypt_is_unlocked(enc));
    // The user deletes it: the key opens nothing any more.
    f.v = Volume::mount(disk, false, (5000, 0)).unwrap();
    f.v.reclaim_on_request = true;
    f.v.delete_subvol(enc).unwrap();
    let r = f.v.crypt_unlock_check(enc, &f.key);
    assert_eq!(r.err(), Some(NxfsError::NotFound));
    assert_ok(&f.v.repair(RepairOptions::default()).unwrap());
    assert_eq!(f.v.subvol_item(enc), Err(NxfsError::NotFound));
}

/// A salvage beside a locked subvolume, which keeps the view incomplete: no count stays
/// too high because of the old tree. So all space of the salvaged files comes back when
/// they are deleted, but for what only the damaged node named (REPAIR 6, test 8).
#[test]
fn a_salvage_beside_a_locked_subvolume_wastes_nothing() {
    let mut f = fixture(0xcb);
    f.v.crypt_lock(f.enc).unwrap();
    f.v.select_subvol(FIRST_SUBVOL).unwrap();
    let root = f.v.root().unwrap();
    for i in 0..200u8 {
        let g = f.v.create(root, format!("many{i}").as_bytes(), 0o644);
        f.v.write_at(g.unwrap(), 0, &[i; 2 * BLOCK]).unwrap();
    }
    f.v.sync().unwrap();
    // What the volume has without any of these files.
    let empty = |v: &mut Volume<MemoryDisk>| {
        v.select_subvol(FIRST_SUBVOL).unwrap();
        let root = v.root().unwrap();
        for e in v.readdir(root, 0, usize::MAX).unwrap() {
            if ![&b"."[..], b".."].contains(&&e.name[..]) {
                v.unlink(root, &e.name).unwrap();
            }
        }
        v.reclaim(u64::MAX).unwrap();
        v.sync().unwrap();
        v.statfs().1
    };
    let disk = f.v.store.dev.clone();
    let mut v = Volume::mount(disk.clone(), false, (5000, 0)).unwrap();
    let least = empty(&mut v);
    let leaves = super::repair_lost_tests::leaves(&mut f.v, FIRST_SUBVOL);
    assert!(leaves.len() > 4);
    for hit in [1, leaves.len() / 2, leaves.len() - 1] {
        let mut dev = disk.clone();
        dev.write_block(leaves[hit].0, &[0; BLOCK]).unwrap();
        let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
        let log = v.repair(SALVAGE).unwrap();
        let old = |l: &String| l.contains("fewer references than their count");
        let left = v.statfs().1;
        let now = empty(&mut v);
        // (A leaf names no more than some dozen files with 2 blocks each.)
        assert!(
            now <= least + 60,
            "leaf {hit}: {least} -> {now} of {left}: {log:#?}"
        );
        assert!(!log.refused.iter().any(old) || now > least, "{log:#?}");
        // With the key the rest is free as well.
        v.crypt_unlock(f.enc, &f.key).unwrap();
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.refused.is_empty(), "{log:#?}");
        assert!(v.statfs().1 <= least + 6, "{least} -> {}", v.statfs().1);
        assert_clean(&mut v);
    }
}
