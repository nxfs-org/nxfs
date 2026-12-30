// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encrypted subvolumes on a volume: their trees, encrypted data blocks, tag
//! trees, and how a commit closes them (ENCRYPTION 5 – 10).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::closed_node::{derive_node_key, open};
use super::crash_tests::{CrashDisk, Image};
use super::crypt::{
    CIPHER_AES_256_GCM_SIV, CRYPT_FLAG_LZ4, KEY_LEN, KdfParams, MasterKey, NONCE_LEN, NewSlot,
    NodeKey, SlotKey, TAG_LEN, derive_keyfile_slot_key, derive_recovery_slot_key,
};
use super::dataenc::{data_nonce, derive_data_key, open_data_block, seal_data_block};
use super::format::{
    BLOCK, CommitSlot, EXTENT_TREE, FIRST_DATA_BLOCK, FIRST_FREE_INO, FIRST_SUBVOL, Key,
    NODE_ENCRYPTED, NODE_PLAIN, PROFILE_MIRROR2, ROOT_INO, ROOT_TREE, T_CRYPT_META, T_EXTENT,
    T_EXTENT_DATA, T_INODE, T_SUBVOL, T_XATTR, TreePtr, WITH_INLINE, WITH_LZ4, put_u32, put_u64,
};
use super::fs::{
    CryptMetaItem, Durability, EXT_PREALLOC, EXT_REGULAR, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE,
    FALLOC_ZERO_RANGE, FileExtent, InodeItem, MAX_INLINE, MountOptions, RepairOptions, S_IFDIR,
    S_IFLNK, S_IFMT, S_IFREG, SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SUBVOL_READ_ONLY, SUBVOL_WORK,
    SubvolItem, Volume, XATTR_INLINE_MAX,
};
use super::node::{Body, Expect, Node, TreeSort};
use super::pool::MemberState;
use super::pool_test_help::*;
use super::send::SendOptions;
use super::store::{BackRef, ExtentItem, Store, tag_tree_id};
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::format::MAX_GENERATION;
use crate::format::items::subvol::{Cursor, SubvolRef};
use crate::format::node::{ENCRYPTED_NODE_MAGIC, NODE_OF_TAGS, OPEN_HEAD};
use crate::format::registry::ENCRYPTION_FEATURE;
use crate::storage::{BlockDevice, MemoryDisk, crc32c};

pub(super) fn test_master(seed: u8) -> MasterKey {
    let mut b = [0u8; KEY_LEN];
    for (i, x) in b.iter_mut().enumerate() {
        *x = seed.wrapping_add((i as u8).wrapping_mul(17));
    }
    MasterKey::from_bytes(&b).unwrap()
}

pub(super) fn keyfile_spec(seed: u8) -> (NewSlot, SlotKey) {
    let bytes = [seed; 64];
    let mut nonce = [0u8; NONCE_LEN];
    for (i, x) in nonce.iter_mut().enumerate() {
        *x = seed.wrapping_add(0x40).wrapping_add(i as u8);
    }
    let key = derive_keyfile_slot_key(&bytes).unwrap();
    let spec = NewSlot {
        slot_key: derive_keyfile_slot_key(&bytes).unwrap(),
        kdf: KdfParams::None,
        nonce,
    };
    (spec, key)
}

pub(super) fn recovery_spec(seed: u8) -> (NewSlot, SlotKey) {
    let raw = [seed; KEY_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    for (i, x) in nonce.iter_mut().enumerate() {
        *x = seed.wrapping_add(0x80).wrapping_add(i as u8);
    }
    let key = derive_recovery_slot_key(&raw).unwrap();
    let spec = NewSlot {
        slot_key: derive_recovery_slot_key(&raw).unwrap(),
        kdf: KdfParams::None,
        nonce,
    };
    (spec, key)
}

pub(super) fn vol_features(blocks: u64, group: u32, incompat: u64) -> Volume<MemoryDisk> {
    Volume::format_features(
        MemoryDisk::new(blocks as usize),
        UUID,
        HKEY,
        (1000, 0),
        group,
        incompat,
    )
    .unwrap()
}

pub(super) fn vol_inline(blocks: u64, group: u32) -> Volume<MemoryDisk> {
    vol_features(blocks, group, WITH_INLINE)
}

pub(super) fn create_enc_root_flags<D: BlockDevice>(
    v: &mut Volume<D>,
    name: &[u8],
    master_seed: u8,
    key_seed: u8,
    flags: u32,
) -> (u64, SlotKey) {
    let master = test_master(master_seed);
    let (kf_spec, kf_key) = keyfile_spec(key_seed);
    let (rec_spec, _) = recovery_spec(key_seed.wrapping_add(100));
    let id = v
        .crypt_create_with(name, &master, &[kf_spec, rec_spec], flags, (0, 0))
        .unwrap();
    (id, kf_key)
}

pub(super) fn create_enc_root<D: BlockDevice>(
    v: &mut Volume<D>,
    name: &[u8],
    master_seed: u8,
    key_seed: u8,
) -> (u64, SlotKey) {
    create_enc_root_flags(v, name, master_seed, key_seed, 0)
}

/// The same, for a pool that may fail it.
pub(super) fn try_create_enc_root<D: BlockDevice>(
    v: &mut Volume<D>,
    name: &[u8],
) -> Result<u64, NxfsError> {
    let (spec, _) = keyfile_spec(1);
    let (rec, _) = recovery_spec(101);
    v.crypt_create_with(name, &test_master(9), &[spec, rec], 0, (0, 0))
}

/// Produce a distinct 4 KiB block with the exact same CRC32C as `orig`
/// (GF(2) linear null-vector over 33 single-bit flips).
fn forge_same_crc(orig: &[u8; BLOCK]) -> [u8; BLOCK] {
    forge_same_crc_at(orig, 0, 0)
}

/// The same with another content of the bytes from `at`, and the CRC32C taken
/// from byte `from`.
pub(super) fn forge_same_crc_at(orig: &[u8; BLOCK], from: usize, at: usize) -> [u8; BLOCK] {
    let base_crc = crc32c(&orig[from..]);
    let mut basis: [(u32, u64); 32] = [(0, 0); 32];
    for bit in 0..33u32 {
        let mut tmp = *orig;
        tmp[at + (bit / 8) as usize] ^= 1u8 << (bit % 8);
        let mut syn = crc32c(&tmp[from..]) ^ base_crc;
        let mut mask = 1u64 << bit;
        let mut inserted = false;
        for (b, slot) in basis.iter_mut().enumerate() {
            if (syn & (1u32 << b)) != 0 {
                if slot.0 == 0 {
                    *slot = (syn, mask);
                    inserted = true;
                    break;
                }
                syn ^= slot.0;
                mask ^= slot.1;
            }
        }
        if !inserted {
            assert_eq!(syn, 0);
            assert_ne!(mask, 0);
            let mut out = *orig;
            for j in 0..33u32 {
                if (mask & (1u64 << j)) != 0 {
                    out[at + (j / 8) as usize] ^= 1u8 << (j % 8);
                }
            }
            assert_ne!(out, *orig);
            assert_eq!(crc32c(&out[from..]), base_crc);
            return out;
        }
    }
    unreachable!("33 vectors in GF(2)^32 are always linearly dependent")
}

pub(super) fn assert_clean<D: BlockDevice>(v: &mut Volume<D>) {
    let r = v.check();
    assert!(r.ok(), "fsck problems: {:#?}", r.problems);
}

/// Children of an encrypted node.
const FANOUT: usize = 69;

/// The node that `e` asks for in `raw`, opened as the store does it.
fn opened(key: &NodeKey, raw: &[u8; BLOCK], e: &Expect) -> Result<Node, NxfsError> {
    let mut b = *raw;
    open(key, &mut b, &UUID, e)
}

pub(super) fn node_key(master_seed: u8) -> NodeKey {
    derive_node_key(&test_master(master_seed), CIPHER_AES_256_GCM_SIV).unwrap()
}

fn crypt_meta(v: &mut Volume<MemoryDisk>, enc: u64) -> CryptMetaItem {
    let key = Key::new(0, T_CRYPT_META, 0);
    CryptMetaItem::decode(&v.store.get(enc, &key).unwrap().unwrap()).unwrap()
}

/// Put `item` in the place of the subvolume item of `enc`, as it is.
pub(super) fn put_subvol_item(v: &mut Volume<MemoryDisk>, enc: u64, item: &SubvolItem) {
    v.store.begin().unwrap();
    let key = Key::new(enc, T_SUBVOL, 0);
    v.store.insert(ROOT_TREE, key, &item.encode()).unwrap();
    v.store.commit((2000, 0)).unwrap();
}

type XattrList = Vec<(Vec<u8>, Vec<u8>)>;
type ModelMap = BTreeMap<Vec<u8>, (Vec<u8>, XattrList)>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum EntrySnap {
    File(Vec<u8>, XattrList),
    Dir(XattrList),
    Symlink(Vec<u8>, XattrList),
}

type DirSnap = BTreeMap<Vec<u8>, EntrySnap>;

fn snapshot_tree<D: BlockDevice>(v: &mut Volume<D>) -> DirSnap {
    let mut out = DirSnap::new();
    let root = v.root().unwrap();
    let mut stack = vec![(Vec::new(), root)];
    while let Some((prefix, dir)) = stack.pop() {
        let mut cookie = 0u64;
        loop {
            let entries = v.readdir(dir, cookie, 128).unwrap();
            if entries.is_empty() {
                break;
            }
            for e in &entries {
                let child = v.lookup(dir, &e.name).unwrap();
                let attr = v.getattr(child).unwrap();
                let mut path = prefix.clone();
                path.push(b'/');
                path.extend_from_slice(&e.name);
                let mut xs: Vec<(Vec<u8>, Vec<u8>)> = v
                    .list_xattr(child)
                    .unwrap()
                    .into_iter()
                    .map(|n| {
                        let val = v.get_xattr(child, &n).unwrap();
                        (n, val)
                    })
                    .collect();
                xs.sort();
                match attr.mode & S_IFMT {
                    S_IFDIR => {
                        out.insert(path.clone(), EntrySnap::Dir(xs));
                        stack.push((path, child));
                    }
                    S_IFLNK => {
                        let target = v.readlink(child).unwrap();
                        out.insert(path, EntrySnap::Symlink(target, xs));
                    }
                    S_IFREG => {
                        let mut buf = vec![0u8; attr.size as usize];
                        if !buf.is_empty() {
                            let n = v.read_at(child, 0, &mut buf).unwrap();
                            assert_eq!(n, buf.len());
                        }
                        out.insert(path, EntrySnap::File(buf, xs));
                    }
                    other => panic!("unexpected mode type {other:#o}"),
                }
            }
            cookie = entries.last().unwrap().next;
        }
    }
    out
}

#[test]
fn internal_nodes_have_at_most_69_children() {
    let mut v = vol_inline(16_384, 2048);
    let (enc, key) = create_enc_root(&mut v, b"fanout", 0x11, 1);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 128,
    })
    .unwrap();

    let root = v.root().unwrap();
    // 220 files with 1500-byte inline payloads (~2 files per 3976 B leaf) ->
    // > 100 leaves, forcing the level-1 internal node to split past fanout 69.
    const COUNT: usize = 220;
    for i in 0..COUNT {
        let name = format!("f{i:04}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        let payload = [(i as u8).wrapping_mul(3).wrapping_add(1); 1500];
        assert_eq!(v.write_at(f, 0, &payload).unwrap(), payload.len());
    }
    v.sync().unwrap();

    let mut max_level = 0u8;
    let mut internal_count = 0usize;
    let mut leaf_count = 0usize;
    let mut blocks = Vec::new();
    v.store
        .walk(enc, &mut |b, n| {
            blocks.push(b);
            max_level = max_level.max(n.level);
            match &n.body {
                Body::Internal(entries) => {
                    internal_count += 1;
                    assert!(
                        entries.len() <= FANOUT,
                        "internal node exceeded fanout 69: {}",
                        entries.len()
                    );
                }
                Body::Leaf(_) => leaf_count += 1,
            }
            Ok(())
        })
        .unwrap();
    assert!(
        leaf_count > FANOUT,
        "expected > 69 leaves, got {leaf_count}"
    );
    assert!(
        max_level >= 2,
        "expected height >= 2 after splitting past 69 leaves, got {max_level}"
    );
    assert!(internal_count >= 3);

    // Every block of the encrypted tree on disk is an encrypted node.
    let mut raw = [0u8; BLOCK];
    for b in blocks {
        v.store.dev.read_block(b, &mut raw).unwrap();
        assert_eq!(raw[0..4], ENCRYPTED_NODE_MAGIC);
    }

    assert_clean(&mut v);

    // Remount, unlock, and read every item back.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_clean(&mut v);
    let root = v.root().unwrap();
    for i in 0..COUNT {
        let name = format!("f{i:04}");
        let f = v.lookup(root, name.as_bytes()).unwrap();
        let mut buf = [0u8; 1500];
        assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 1500);
        let expect = [(i as u8).wrapping_mul(3).wrapping_add(1); 1500];
        assert_eq!(buf, expect);
    }
}

#[test]
fn tamper_replay_older_nonroot_node_same_address_and_generation() {
    let mut v = Volume::format_features(
        CrashDisk::new(8192),
        UUID,
        HKEY,
        (1000, 0),
        2048,
        WITH_INLINE,
    )
    .unwrap();
    let (enc, key) = create_enc_root(&mut v, b"replay", 0x22, 2);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    // Create enough 1500-byte inline files to build a multi-level encrypted tree.
    for i in 0..16 {
        let f = v
            .create(root, format!("item_{i:02}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 1500]).unwrap();
    }
    v.sync().unwrap();
    let sv_base = v.subvol_item(enc).unwrap();
    assert!(sv_base.root.level >= 1, "tree must have non-root children");
    let base_img: Image = v.store.dev.image();
    let base_gen = v.store.generation();

    // Branch A (simulated torn commit at generation base_gen + 1):
    // modify item_00 to payload A and capture its newly written non-root leaf.
    let (leaf_block_a, leaf_gen_a, raw_leaf_a) = {
        let mut va =
            Volume::mount(CrashDisk::from_image(base_img.clone()), false, (2000, 0)).unwrap();
        va.crypt_unlock(enc, &key).unwrap();
        va.select_subvol(enc).unwrap();
        let r = va.root().unwrap();
        let f0 = va.lookup(r, b"item_00").unwrap();
        va.write_at(f0, 0, &[0xAA; 1500]).unwrap();
        let target_gen = va.store.generation();
        assert_eq!(target_gen, base_gen + 1);
        let sv_a = va.subvol_item(enc).unwrap();
        let mut leaf_blocks = Vec::new();
        va.store
            .walk(enc, &mut |b, n| {
                if n.is_leaf() && b != sv_a.root.block {
                    leaf_blocks.push(b);
                }
                Ok(())
            })
            .unwrap();
        let mut found = None;
        for b in leaf_blocks {
            let mut raw = [0u8; BLOCK];
            va.store.dev.read_block(b, &mut raw).unwrap();
            let g = u64::from_le_bytes(raw[40..48].try_into().unwrap());
            if g == target_gen {
                found = Some((b, g, raw));
                break;
            }
        }
        found.expect("modified non-root leaf written in generation base_gen + 1")
    };

    // Branch B (committed state at the SAME generation base_gen + 1):
    // modify the same item_00 to payload B -> allocates the same block at the same gen.
    let mut vb = Volume::mount(CrashDisk::from_image(base_img), false, (2000, 0)).unwrap();
    vb.crypt_unlock(enc, &key).unwrap();
    vb.select_subvol(enc).unwrap();
    let r = vb.root().unwrap();
    let f0 = vb.lookup(r, b"item_00").unwrap();
    vb.write_at(f0, 0, &[0xBB; 1500]).unwrap();
    assert_eq!(vb.store.generation(), leaf_gen_a);

    let mut raw_leaf_b = [0u8; BLOCK];
    vb.store
        .dev
        .read_block(leaf_block_a, &mut raw_leaf_b)
        .unwrap();
    assert_eq!(raw_leaf_b[0..4], ENCRYPTED_NODE_MAGIC);
    assert_eq!(
        u64::from_le_bytes(raw_leaf_b[40..48].try_into().unwrap()),
        leaf_gen_a
    );
    assert_ne!(raw_leaf_a, raw_leaf_b);

    // It is the tag in the parent that refuses it: the node of branch A is right
    // in itself, and only not the one that branch B means.
    let node_key = node_key(0x22);
    let sv_b = vb.subvol_item(enc).unwrap();
    let mut raw_root_b = [0u8; BLOCK];
    vb.store
        .dev
        .read_block(sv_b.root.block, &mut raw_root_b)
        .unwrap();
    let ask_root = Expect::root(enc, sv_b.root).of(TreeSort::Encrypted);
    let root_b = opened(&node_key, &raw_root_b, &ask_root).unwrap();
    let Body::Internal(entries) = &root_b.body else {
        panic!("expected internal root node");
    };
    let ci = entries
        .iter()
        .position(|(_, p)| p.block == leaf_block_a)
        .expect("parent internal node must point at leaf_block_a");
    let (low, ptr_b) = entries[ci];
    assert_eq!((ptr_b.generation, ptr_b.level), (leaf_gen_a, 0));
    let high = entries.get(ci + 1).map(|(k, _)| *k);
    let ask_b = Expect::child(enc, ptr_b, low, high).of(TreeSort::Encrypted);
    assert!(opened(&node_key, &raw_leaf_b, &ask_b).is_ok());
    let ask_a = Expect {
        crc: u32::from_le_bytes(raw_leaf_a[4..8].try_into().unwrap()),
        tag: raw_leaf_a[OPEN_HEAD..OPEN_HEAD + TAG_LEN]
            .try_into()
            .unwrap(),
        ..ask_b
    };
    assert!(opened(&node_key, &raw_leaf_a, &ask_a).is_ok());
    assert_eq!(
        opened(&node_key, &raw_leaf_a, &ask_b),
        Err(NxfsError::Corrupted)
    );

    // Tamper: overwrite non-root block `leaf_block_a` with the torn Branch A copy
    // (same block, same generation, same key, a right CRC and tag in itself, another tag in the parent).
    vb.store.dev.write_block(leaf_block_a, &raw_leaf_a).unwrap();
    let tampered_img = vb.store.dev.image();

    let mut vt = Volume::mount(CrashDisk::from_image(tampered_img), false, (3000, 0)).unwrap();
    // Root itself is untouched, so unlock succeeds.
    vt.crypt_unlock(enc, &key).unwrap();
    vt.select_subvol(enc).unwrap();
    // The first call that touches the replayed leaf (which may be `root()` if
    // ROOT_INO lives in that leaf, or `lookup`/`read_at`) must fail closed.
    let res = vt
        .root()
        .and_then(|r| vt.lookup(r, b"item_00"))
        .and_then(|f| {
            let mut buf = [0u8; 16];
            vt.read_at(f, 0, &mut buf)
        });
    assert_eq!(res, Err(NxfsError::Corrupted));

    // Unlocked fsck also rejects the replayed non-root node.
    let report = vt.check();
    assert!(
        !report.ok(),
        "unlocked fsck must catch replayed non-root node"
    );
}

#[test]
fn root_pointer_has_the_tag_and_keeps_it_across_rewrites() {
    // 1. The flag and the kind of the root pointer say the same.
    let item = |kind, flags| SubvolItem {
        root: TreePtr {
            crc: 77,
            tag: if kind == NODE_ENCRYPTED {
                [0x5a; TAG_LEN]
            } else {
                [0; TAG_LEN]
            },
            ..TreePtr::open(200, 3, 0, kind)
        },
        flags,
        crypt_root: if flags & SUBVOL_F_ENCRYPTED != 0 {
            300
        } else {
            0
        },
        name: b"vault".to_vec(),
        ..SubvolItem::default()
    };
    for (kind, flags, right) in [
        (NODE_PLAIN, 0, true),
        (NODE_ENCRYPTED, SUBVOL_F_ENCRYPTED, true),
        (NODE_ENCRYPTED, 0, false),
        (NODE_PLAIN, SUBVOL_F_ENCRYPTED, false),
    ] {
        let sv = item(kind, flags);
        let b = sv.encode();
        assert_eq!(b.len(), SubvolRef::LEN + 5);
        if right {
            assert_eq!(SubvolItem::validate(&b, 300, false), Ok((sv.root, flags)));
            assert_eq!(SubvolItem::decode(&b, 300, false), Ok(sv));
        } else {
            assert_eq!(
                SubvolItem::validate(&b, 300, false),
                Err(NxfsError::Corrupted)
            );
            assert_eq!(
                SubvolItem::decode(&b, 300, false),
                Err(NxfsError::Corrupted)
            );
        }
        let longer = [&b[..], &[0; TAG_LEN]].concat();
        assert_eq!(
            SubvolItem::validate(&longer, 300, false),
            Err(NxfsError::Corrupted)
        );
        assert_eq!(
            SubvolItem::validate(&b[..b.len() - 1], 300, false),
            Err(NxfsError::Corrupted)
        );
    }

    // 2. Live volume: the tag is preserved across rewrites (flags rewrite + delete_subvol mark).
    let mut v = Volume::mount_with(
        vol_inline(4096, 1024).into_dev(),
        false,
        (1000, 0),
        &MountOptions {
            reclaim_on_request: true,
            ..MountOptions::default()
        },
    )
    .unwrap();
    let (enc, key) = create_enc_root(&mut v, b"keep_tag", 0x33, 3);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"hello", 0o644).unwrap();
    v.sync().unwrap();

    let sv1 = v.subvol_item(enc).unwrap();
    let tag1 = sv1.root.tag;
    assert_ne!(tag1, [0u8; 16]);
    // It is the one in the header of the root node.
    let mut raw_root = [0u8; BLOCK];
    v.store
        .dev
        .read_block(sv1.root.block, &mut raw_root)
        .unwrap();
    assert_eq!(raw_root[OPEN_HEAD..OPEN_HEAD + TAG_LEN], tag1);

    // Rewrite T_SUBVOL (e.g. toggling SUBVOL_READ_ONLY) and verify that the tag stays.
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.store.begin().unwrap();
    let mut sv_ro = v.subvol_item(enc).unwrap();
    sv_ro.flags |= SUBVOL_READ_ONLY;
    v.store
        .insert(ROOT_TREE, Key::new(enc, T_SUBVOL, 0), &sv_ro.encode())
        .unwrap();
    v.store.commit((1500, 0)).unwrap();
    let sv2 = v.subvol_item(enc).unwrap();
    assert_eq!(sv2.root, sv1.root);
    assert_clean(&mut v);

    // Clear read-only, then mark deleting via delete_subvol (reclaim_on_request keeps T_SUBVOL).
    v.delete_subvol(enc).unwrap();
    let sv3 = v.subvol_item(enc).unwrap();
    assert_ne!(sv3.flags & SUBVOL_DELETING, 0);
    // Nobody can unlock it any more: its root is a node like the others.
    assert!(sv3.root.is_none());
    assert_clean(&mut v);
}

#[test]
fn one_commit_closes_the_tag_tree_and_the_tree_that_points_to_it() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"phases", 0x44, 4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    assert!(crypt_meta(&mut v, enc).tags.is_none());
    let f = v.create(root, b"before", 0o644).unwrap();
    let payload = vec![0x5c; BLOCK * 3];
    assert_eq!(v.write_at(f, 0, &payload).unwrap(), payload.len());

    // Both pointers mean what stands on the device.
    let whole = |v: &mut Volume<MemoryDisk>| {
        let nk = node_key(0x44);
        let (tags, root) = (crypt_meta(v, enc).tags, v.subvol_item(enc).unwrap().root);
        for (p, sort) in [(tags, TreeSort::Tags), (root, TreeSort::Encrypted)] {
            assert_eq!(p.fill, 0, "a pointer to a root says nothing about it");
            let mut raw = [0; BLOCK];
            v.store.dev.read_block(p.block, &mut raw).unwrap();
            let ask = Expect::root(enc, p).of(sort);
            assert!(opened(&nk, &raw, &ask).is_ok(), "{sort:?}");
        }
        (tags, root)
    };
    whole(&mut v);
    assert_clean(&mut v);

    let f2 = v.create(root, b"refdrop", 0o644).unwrap();
    assert_eq!(v.write_at(f2, 0, &[0x71; BLOCK * 2]).unwrap(), BLOCK * 2);
    let ext = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f2.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(
        v.store
            .tag_get_shared(enc, ext.disk_start)
            .unwrap()
            .is_some()
    );
    let (tags_before, root_before) = whole(&mut v);

    // Remove the file's mapping: its tags go with the extent.
    v.select_subvol(enc).unwrap();
    v.store.begin().unwrap();
    v.store
        .delete(enc, &Key::new(f2.ino, T_EXTENT_DATA, 0))
        .unwrap();
    let mut ino = v.getattr(f2).unwrap();
    ino.size = 0;
    ino.blocks = 0;
    v.store
        .insert(enc, Key::new(f2.ino, T_INODE, 0), &ino.encode())
        .unwrap();
    v.unmap_all(&ext.mapping().unwrap()).unwrap();
    v.store.commit((2500, 0)).unwrap();

    assert!(
        v.store
            .tag_get_shared(enc, ext.disk_start)
            .unwrap()
            .is_none()
    );
    assert!(
        v.store
            .tag_get_shared(enc, ext.disk_start + 1)
            .unwrap()
            .is_none()
    );
    let (tags_after, root_after) = whole(&mut v);
    assert_ne!(tags_after.tag, tags_before.tag);
    assert_ne!(root_after.tag, root_before.tag);
    assert_clean(&mut v);
}

#[test]
fn tamper_clear_subvol_f_encrypted_refused() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"flag_tamper", 0x55, 5);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"secret", 0o644).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc).unwrap();

    // The flag alone contradicts the pointer to the root: damage.
    let whole = v.subvol_item(enc).unwrap();
    let mut sv = whole.clone();
    sv.flags &= !SUBVOL_F_ENCRYPTED;
    put_subvol_item(&mut v, enc, &sv);
    assert_eq!(v.crypt_unlock(enc, &key), Err(NxfsError::Corrupted));
    assert!(!v.check().ok());

    // All signs changed: a plain subvolume with an encrypted root node.
    sv.crypt_root = 0;
    sv.next_ino = FIRST_FREE_INO;
    sv.root.kind = NODE_PLAIN;
    put_subvol_item(&mut v, enc, &sv);

    // Unlock API refuses the tampered subvolume.
    assert_eq!(v.crypt_unlock(enc, &key), Err(NxfsError::Invalid));

    // The check says that it has keys, and cannot read its root.
    let r = v.check();
    assert!(!r.ok());
    assert!(
        r.problems
            .iter()
            .any(|p| p.contains("does not have SUBVOL_F_ENCRYPTED")),
        "{:?}",
        r.problems
    );

    // Selecting/reading it as plain fails closed.
    v.select_subvol(enc).unwrap();
    assert_eq!(v.root(), Err(NxfsError::Corrupted));
}

#[test]
fn tamper_point_encrypted_root_at_plain_node() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"plain_swap", 0x66, 6);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"real", 0o644).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc).unwrap();

    // Overwrite enc's root block with a plain leaf that is right in itself, and
    // change the pointer to it as well as somebody without the key can.
    let mut sv = v.subvol_item(enc).unwrap();
    let mut forged = Node::new_leaf(enc, Key::MIN, None);
    let root_inode = InodeItem::new_dir(sv.root.generation, 0o755, (1000, 0));
    if let Body::Leaf(items) = &mut forged.body {
        items.push((
            Key::new(0, T_CRYPT_META, 0),
            CryptMetaItem::empty(FIRST_FREE_INO).encode(),
        ));
        items.push((Key::new(ROOT_INO, T_INODE, 0), root_inode.encode()));
    }
    let raw_plain = forged
        .encode(&UUID, sv.root.block, sv.root.generation)
        .unwrap();
    v.store.dev.write_block(sv.root.block, &raw_plain).unwrap();
    sv.root.crc = u32::from_le_bytes(raw_plain[4..8].try_into().unwrap());
    sv.root.tag = raw_plain[OPEN_HEAD..OPEN_HEAD + TAG_LEN]
        .try_into()
        .unwrap();
    put_subvol_item(&mut v, enc, &sv);

    // Remount so no cache interferes.
    let mut v = Volume::mount(v.into_dev(), false, (2000, 0)).unwrap();
    assert_eq!(v.crypt_unlock(enc, &key), Err(NxfsError::Corrupted));
    let r = v.check();
    assert!(
        !r.ok(),
        "locked fsck must reject a plain node at an encrypted root"
    );
}

#[test]
fn encrypted_next_ino_hidden_in_crypt_meta() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"nextino", 0x77, 7);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();

    let mut inos = Vec::new();
    for i in 0..5u64 {
        let f = v.create(root, format!("n{i}").as_bytes(), 0o644).unwrap();
        inos.push(f.ino);
    }
    assert_eq!(inos, [257, 258, 259, 260, 261]);

    // Plain SubvolItem.next_ino stays 0.
    let sv = v.subvol_item(enc).unwrap();
    assert_eq!(sv.next_ino, 0);

    // T_CRYPT_META inside encrypted tree tracks next_ino = 262 and empty tag tree.
    let meta_raw = v
        .store
        .get(enc, &Key::new(0, T_CRYPT_META, 0))
        .unwrap()
        .unwrap();
    let meta = CryptMetaItem::decode(&meta_raw).unwrap();
    assert_eq!(meta.next_ino, 262);
    assert!(meta.tags.is_none());

    // Remount + unlock continues monotonically from 262.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let next = v.create(root, b"n5", 0o644).unwrap();
    assert_eq!(next.ino, 262);
    assert_eq!(v.subvol_item(enc).unwrap().next_ino, 0);
    assert_clean(&mut v);
}

#[test]
fn fsck_rejects_nonzero_subvol_next_ino_or_missing_crypt_meta() {
    // 1. SubvolItem.next_ino != 0 on encrypted root fails locked fsck.
    {
        let mut v = vol_inline(4096, 1024);
        let (enc, _key) = create_enc_root(&mut v, b"bad_sv_ino", 0x81, 8);
        let mut sv = v.subvol_item(enc).unwrap();
        sv.next_ino = FIRST_FREE_INO;
        v.store.begin().unwrap();
        v.store
            .insert(ROOT_TREE, Key::new(enc, T_SUBVOL, 0), &sv.encode())
            .unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok());
        assert!(
            r.problems
                .iter()
                .any(|p| p.contains("something of its inside")),
            "{:?}",
            r.problems
        );
    }

    // 2. Missing T_CRYPT_META fails unlocked fsck.
    {
        let mut v = vol_inline(4096, 1024);
        let (enc, key) = create_enc_root(&mut v, b"no_meta", 0x82, 9);
        v.crypt_unlock(enc, &key).unwrap();
        v.store.begin().unwrap();
        v.store.delete(enc, &Key::new(0, T_CRYPT_META, 0)).unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok());
        assert!(
            r.problems.iter().any(|p| p.contains("T_CRYPT_META")),
            "{:?}",
            r.problems
        );
    }
}

#[test]
fn generation_limit_2_pow_48_refused() {
    let mut v = vol_inline(4096, 1024);
    let (_enc, _key) = create_enc_root(&mut v, b"genlim", 0x83, 10);
    assert!(v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));

    // CommitSlot::decode rejects generation > MAX_GENERATION (i.e. >= 2^48).
    let mut slot = v.store.committed;
    slot.generation = MAX_GENERATION + 1;
    assert_eq!(
        CommitSlot::decode(&slot.encode(UUID), &UUID),
        Err(NxfsError::Corrupted)
    );

    // Store::begin and Store::mark_clean refuse next generation >= 2^48 with GenerationLimit.
    v.store.committed.generation = MAX_GENERATION;
    assert_eq!(v.store.begin(), Err(NxfsError::GenerationLimit));
    assert_eq!(
        v.store.mark_clean((3000, 0)),
        Err(NxfsError::GenerationLimit)
    );
}

/// What a later version wrote into `CRYPT_META` stays when this one changes it,
/// and an item of a later version is not guessed at.
#[test]
fn unknown_parts_of_crypt_meta_are_kept() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"later", 0x84, 11);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let at = Key::new(0, T_CRYPT_META, 0);
    let mut raw = v.store.get(enc, &at).unwrap().unwrap();
    assert_eq!(raw.len(), 64);
    raw[1..4].copy_from_slice(&[7, 8, 9]);
    raw[5] = 0x80;
    raw.extend_from_slice(b"of a later version");
    v.store.begin().unwrap();
    v.store.insert(enc, at, &raw).unwrap();
    v.store.commit((2000, 0)).unwrap();

    let root = v.root().unwrap();
    let f = v.create(root, b"file", 0o644).unwrap();
    v.write_at(f, 0, &[1; BLOCK * 2]).unwrap();
    v.sync().unwrap();
    let now = v.store.get(enc, &at).unwrap().unwrap();
    assert_ne!(now, raw);
    assert_eq!(now.len(), raw.len());
    assert_eq!(now[..8], raw[..8]);
    assert_eq!(now[56..], raw[56..]);
    assert_clean(&mut v);

    raw = now;
    raw[0] = 2;
    assert_eq!(CryptMetaItem::decode(&raw), Err(NxfsError::NotSupported));
    raw[0] = 1;
    assert!(CryptMetaItem::decode(&raw).is_ok());
    assert_eq!(CryptMetaItem::decode(&raw[..63]), Err(NxfsError::Corrupted));
}

#[test]
fn data_block_ops_succeed_and_e3_ops_refused_without_mutation() {
    // 1. Volume with WITH_INLINE: both inline and DATA-block ops work;
    //    E3 ops (clone_range, snapshot, send) refuse without mutating.
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"data_and_e3", 0x85, 12);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();

    // Working metadata, inline, AND data-block ops:
    let f = v.create(root, b"small.txt", 0o644).unwrap();
    let inline_data = [0x42u8; MAX_INLINE];
    assert_eq!(v.write_at(f, 0, &inline_data).unwrap(), MAX_INLINE);
    let d = v.mkdir(root, b"subdir", 0o755).unwrap();
    let sl = v.symlink(root, b"short_link", b"/target/path").unwrap();
    assert_eq!(v.readlink(sl).unwrap(), b"/target/path");
    let small_xv = [0x77u8; XATTR_INLINE_MAX];
    v.set_xattr(f, b"user.small", &small_xv, 0).unwrap();
    assert_eq!(v.get_xattr(f, b"user.small").unwrap(), &small_xv[..]);
    v.link(f, d, b"hardlink.txt").unwrap();
    v.rename(root, b"short_link", d, b"moved_link", 0).unwrap();

    // Data-block ops now succeed on unlocked encrypted roots:
    let f2 = v.create(root, b"big.bin", 0o644).unwrap();
    let big = vec![0x11u8; BLOCK * 3 + 137];
    assert_eq!(v.write_at(f2, 0, &big).unwrap(), big.len());
    let mut rd = vec![0u8; big.len()];
    assert_eq!(v.read_at(f2, 0, &mut rd).unwrap(), big.len());
    assert_eq!(rd, big);
    // Extending an inline file past MAX_INLINE via truncate works.
    v.truncate(f, MAX_INLINE as u64 + 100).unwrap();
    assert_eq!(v.getattr(f).unwrap().size, MAX_INLINE as u64 + 100);
    // fallocate works.
    v.fallocate(f2, FALLOC_KEEP_SIZE, BLOCK as u64 * 4, BLOCK as u64 * 2)
        .unwrap();
    // Large xattr (> XATTR_INLINE_MAX) works.
    let big_xv = vec![0x33u8; XATTR_INLINE_MAX + 5000];
    v.set_xattr(f, b"user.big", &big_xv, 0).unwrap();
    assert_eq!(v.get_xattr(f, b"user.big").unwrap(), big_xv);
    // Long symlink (> MAX_INLINE) works.
    let long_tgt = vec![b'a'; MAX_INLINE + 200];
    let long_sl = v.symlink(root, b"long_link", &long_tgt).unwrap();
    assert_eq!(v.readlink(long_sl).unwrap(), long_tgt);

    let gen_before_e3 = v.store.generation();
    let snap_before_e3 = snapshot_tree(&mut v);

    // E3 ops still refuse with NotSupported and zero mutation:
    // clone_range -> NotSupported.
    assert_eq!(
        v.clone_range(f, 0, f2, 0, BLOCK as u64),
        Err(NxfsError::NotSupported)
    );
    // Snapshot -> NotSupported.
    assert_eq!(v.snapshot(b"enc_snap", true), Err(NxfsError::NotSupported));
    // Send -> NotSupported.
    let mut sink = Vec::new();
    assert_eq!(
        v.send(enc, None, &SendOptions::default(), &mut sink),
        Err(NxfsError::NotSupported)
    );
    // Repair works on the volume with a plain subvolume selected.
    assert_eq!(
        v.repair(RepairOptions::default()).map(|_| ()),
        Err(NxfsError::Invalid)
    );

    assert_eq!(v.store.generation(), gen_before_e3);
    assert_eq!(snapshot_tree(&mut v), snap_before_e3);

    // Unlink works cleanly too.
    v.unlink(d, b"hardlink.txt").unwrap();
    v.unlink(root, b"big.bin").unwrap();
    assert_clean(&mut v);

    // 2. Without WITH_INLINE, a 1-byte regular file write allocates an
    //    encrypted DATA block and succeeds cleanly.
    let mut v_noinline =
        Volume::format_with(MemoryDisk::new(4096), UUID, HKEY, (1000, 0), 1024).unwrap();
    let (enc2, key2) = create_enc_root(&mut v_noinline, b"no_inline", 0x86, 13);
    v_noinline.crypt_unlock(enc2, &key2).unwrap();
    v_noinline.select_subvol(enc2).unwrap();
    let r2 = v_noinline.root().unwrap();
    let nf = v_noinline.create(r2, b"f", 0o644).unwrap();
    assert_eq!(v_noinline.write_at(nf, 0, b"xyz").unwrap(), 3);
    let mut small = [0u8; 3];
    assert_eq!(v_noinline.read_at(nf, 0, &mut small).unwrap(), 3);
    assert_eq!(&small, b"xyz");
    assert_clean(&mut v_noinline);
}

fn run_5000_op_model(durability: Durability, seed: u64, compress: bool) {
    let incompat = if compress {
        WITH_INLINE | WITH_LZ4
    } else {
        WITH_INLINE
    };
    let flags = if compress { CRYPT_FLAG_LZ4 } else { 0 };
    let mut v = vol_features(16_384, 2048, incompat);
    let (enc, key) = create_enc_root_flags(&mut v, b"model", 0x91, 21, flags);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.set_durability(durability).unwrap();

    let mut rng = Rng(seed);
    let mut model = ModelMap::new();
    let mut next_id = 0u64;

    for step in 0..5_000usize {
        let root = v.root().unwrap();
        let roll = rng.below(100);
        if model.is_empty() || (model.len() < 70 && roll < 32) {
            // Create file + inline OR multi-block payload (+ optional compression & xattr).
            next_id += 1;
            let name = format!("f_{next_id:05}").into_bytes();
            let f = v.create(root, &name, 0o644).unwrap();
            if compress && rng.below(2) == 0 {
                v.set_compression(f, true).unwrap();
            }
            let len = if rng.below(3) == 0 {
                // Multi-block payload (1..=3 blocks + tail)
                BLOCK + rng.below((BLOCK * 2 + 512) as u64) as usize
            } else {
                rng.below(300) as usize
            };
            let payload: Vec<u8> = if compress && rng.below(2) == 0 {
                // Highly compressible runs to exercise LZ4 + encrypt path.
                let b = ((next_id & 0x7f) as u8).wrapping_add(1);
                (0..len)
                    .map(|j| if j % 64 < 56 { b } else { (j as u8) ^ b })
                    .collect()
            } else {
                (0..len)
                    .map(|j| ((next_id as u8).wrapping_add(j as u8)) ^ 0x5a)
                    .collect()
            };
            if !payload.is_empty() {
                v.write_at(f, 0, &payload).unwrap();
            }
            let mut xs = Vec::new();
            if rng.below(5) == 0 {
                let xlen = if rng.below(4) == 0 {
                    XATTR_INLINE_MAX + 128 + rng.below(2048) as usize
                } else {
                    16 + rng.below(32) as usize
                };
                let xv: Vec<u8> = (0..xlen)
                    .map(|j| (next_id as u8).wrapping_add(j as u8))
                    .collect();
                v.set_xattr(f, b"user.k", &xv, 0).unwrap();
                xs.push((b"user.k".to_vec(), xv));
            }
            model.insert(name, (payload, xs));
        } else if roll < 52 {
            // Overwrite or append data to an existing file (crossing block boundaries).
            let idx = rng.below(model.len() as u64) as usize;
            let name = model.keys().nth(idx).unwrap().clone();
            let f = v.lookup(root, &name).unwrap();
            let cur_len = model.get(&name).unwrap().0.len();
            let off = if rng.below(3) == 0 {
                // Append (possibly leaving a sparse hole)
                cur_len + rng.below(2048) as usize
            } else if cur_len > 0 {
                rng.below(cur_len as u64) as usize
            } else {
                0
            };
            let wlen = 1 + rng.below((BLOCK + 1024) as u64) as usize;
            let end = (off + wlen).min(BLOCK * 4);
            let actual_len = end.saturating_sub(off);
            if actual_len > 0 {
                let data: Vec<u8> = (0..actual_len)
                    .map(|j| ((step as u8).wrapping_add(j as u8)) ^ 0x3c)
                    .collect();
                v.write_at(f, off as u64, &data).unwrap();
                let entry = model.get_mut(&name).unwrap();
                if entry.0.len() < end {
                    entry.0.resize(end, 0);
                }
                entry.0[off..end].copy_from_slice(&data);
            }
        } else if roll < 64 {
            // Truncate (shrink or extend) an existing file.
            let idx = rng.below(model.len() as u64) as usize;
            let name = model.keys().nth(idx).unwrap().clone();
            let f = v.lookup(root, &name).unwrap();
            let new_len = rng.below((BLOCK * 3 + 500) as u64) as usize;
            v.truncate(f, new_len as u64).unwrap();
            model.get_mut(&name).unwrap().0.resize(new_len, 0);
        } else if roll < 76 {
            // fallocate (prealloc + write into it, OR punch hole).
            let idx = rng.below(model.len() as u64) as usize;
            let name = model.keys().nth(idx).unwrap().clone();
            let f = v.lookup(root, &name).unwrap();
            if rng.below(2) == 0 {
                // Preallocate 2 blocks then write into the middle of them.
                let base_blk = rng.below(2) as usize;
                let off = (base_blk * BLOCK) as u64;
                let keep = rng.below(2) == 0;
                let mode = if keep { FALLOC_KEEP_SIZE } else { 0 };
                v.fallocate(f, mode, off, (BLOCK * 2) as u64).unwrap();
                let entry = model.get_mut(&name).unwrap();
                if !keep && entry.0.len() < (base_blk + 2) * BLOCK {
                    entry.0.resize((base_blk + 2) * BLOCK, 0);
                }
                let w_off = base_blk * BLOCK + 512;
                let w_data = vec![(step as u8) ^ 0xa5; BLOCK];
                v.write_at(f, w_off as u64, &w_data).unwrap();
                if entry.0.len() < w_off + w_data.len() {
                    entry.0.resize(w_off + w_data.len(), 0);
                }
                entry.0[w_off..w_off + w_data.len()].copy_from_slice(&w_data);
            } else {
                // Punch hole inside the file.
                let cur_len = model.get(&name).unwrap().0.len();
                if cur_len > 0 {
                    let lo = rng.below(cur_len as u64) as usize;
                    let plen = 1 + rng.below((BLOCK + 512) as u64) as usize;
                    v.fallocate(
                        f,
                        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
                        lo as u64,
                        plen as u64,
                    )
                    .unwrap();
                    let hi = (lo + plen).min(cur_len);
                    model.get_mut(&name).unwrap().0[lo..hi].fill(0);
                }
            }
        } else if roll < 88 {
            // Rename an existing file to a fresh name.
            let idx = rng.below(model.len() as u64) as usize;
            let old = model.keys().nth(idx).unwrap().clone();
            next_id += 1;
            let new = format!("r_{next_id:05}").into_bytes();
            v.rename(root, &old, root, &new, 0).unwrap();
            let entry = model.remove(&old).unwrap();
            model.insert(new, entry);
        } else {
            // Unlink an existing file.
            let idx = rng.below(model.len() as u64) as usize;
            let victim = model.keys().nth(idx).unwrap().clone();
            v.unlink(root, &victim).unwrap();
            model.remove(&victim);
        }

        // Every 500 ops: sync, remount, unlock, verify fsck + exact model equality.
        if (step + 1).is_multiple_of(500) {
            v.sync().unwrap();
            let dev = v.unmount().unwrap();
            v = Volume::mount(dev, false, (2000 + step as u64, 0)).unwrap();
            assert_clean(&mut v);
            v.crypt_unlock(enc, &key).unwrap();
            v.select_subvol(enc).unwrap();
            v.set_durability(durability).unwrap();
            assert_clean(&mut v);

            let snap = snapshot_tree(&mut v);
            assert_eq!(snap.len(), model.len(), "mismatch at step {step}");
            for (name, (data, xs)) in &model {
                let mut path = vec![b'/'];
                path.extend_from_slice(name);
                assert_eq!(
                    snap.get(&path),
                    Some(&EntrySnap::File(data.clone(), xs.clone())),
                    "entry mismatch for {path:?} at step {step}"
                );
            }
        }
    }
}

#[test]
fn model_5000_ops_per_call_with_remount_unlock() {
    run_5000_op_model(Durability::PerCall, 0x1020_3040_5060_7080, false);
}

#[test]
fn model_5000_ops_batched_with_remount_unlock() {
    run_5000_op_model(
        Durability::Batched {
            max_dirty_nodes: 64,
        },
        0x8070_6050_4030_2010,
        false,
    );
}

#[test]
fn model_5000_ops_compressed_root_with_remount_unlock() {
    run_5000_op_model(
        Durability::Batched {
            max_dirty_nodes: 64,
        },
        0x4455_6677_8899_aabb,
        true,
    );
}

#[test]
fn crash_sweep_at_every_write_event() {
    let mut v = Volume::format_features(
        CrashDisk::new(4096),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_INLINE | WITH_LZ4,
    )
    .unwrap();
    let (enc, key) = create_enc_root_flags(&mut v, b"crash", 0x92, 22, CRYPT_FLAG_LZ4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.sync().unwrap();

    let base_img = v.store.dev.image();
    v.store.dev.clear_log();
    let mut boundaries: Vec<DirSnap> = vec![snapshot_tree(&mut v)];

    let root = v.root().unwrap();
    let a = v.create(root, b"alpha", 0o644).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.write_at(a, 0, &[0x41u8; BLOCK * 2 + 123]).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    // Partial-block overwrite across block boundary.
    v.write_at(a, (BLOCK - 64) as u64, &[0x42u8; 256]).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    // Punch hole + truncate.
    v.fallocate(
        a,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        BLOCK as u64,
        BLOCK as u64,
    )
    .unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.truncate(a, BLOCK as u64 + 500).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    // Large extent-backed xattr.
    v.set_xattr(a, b"user.big", &[0x55u8; XATTR_INLINE_MAX + 400], 0)
        .unwrap();
    boundaries.push(snapshot_tree(&mut v));
    // Prealloc + write into prealloc.
    let dir = v.mkdir(root, b"sub", 0o755).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    let b = v.create(dir, b"beta", 0o644).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.fallocate(b, 0, 0, (BLOCK * 2) as u64).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.write_at(b, 100, &[0x7eu8; BLOCK]).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    // Compressed file.
    let c = v.create(dir, b"comp", 0o644).unwrap();
    v.set_compression(c, true).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.write_at(c, 0, &[0x33u8; BLOCK * 2]).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    // Long symlink (> MAX_INLINE).
    v.symlink(root, b"sym", &[b's'; MAX_INLINE + 100]).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.rename(root, b"alpha", dir, b"alpha_moved", 0).unwrap();
    boundaries.push(snapshot_tree(&mut v));
    v.unlink(root, b"sym").unwrap();
    boundaries.push(snapshot_tree(&mut v));

    assert!(v.store.dev.event_count() > 0);
    let images = v.store.dev.crash_images(&base_img);
    for (ev_idx, img) in images {
        let mut rv = Volume::mount(CrashDisk::from_image(img), false, (9000, 0))
            .unwrap_or_else(|e| panic!("mount failed at event {ev_idx}: {e:?}"));
        let r_locked = rv.check();
        assert!(
            r_locked.ok(),
            "locked fsck failed at event {ev_idx}: {:#?}",
            r_locked.problems
        );
        rv.crypt_unlock(enc, &key)
            .unwrap_or_else(|e| panic!("unlock failed at event {ev_idx}: {e:?}"));
        rv.select_subvol(enc).unwrap();
        let r_unlocked = rv.check();
        assert!(
            r_unlocked.ok(),
            "unlocked fsck failed at event {ev_idx}: {:#?}",
            r_unlocked.problems
        );
        let got = snapshot_tree(&mut rv);
        assert!(
            boundaries.contains(&got),
            "crash image at event {ev_idx} did not match any call boundary"
        );
    }
}

#[test]
fn rollback_after_injected_nospace() {
    // Small volume (1024 blocks = MIN_TOTAL_BLOCKS): consume most free space on
    // the plain subvolume so inline writes in the encrypted root hit NoSpace.
    let mut v = vol_inline(1024, 512);
    let (enc, key) = create_enc_root(&mut v, b"full", 0x93, 23);
    let plain_root = v.root().unwrap();
    let filler = v.create(plain_root, b"filler", 0o644).unwrap();
    let chunk = vec![0xEEu8; BLOCK * 64];
    for i in 0..11u64 {
        v.write_at(filler, i * chunk.len() as u64, &chunk).unwrap();
    }
    v.sync().unwrap();

    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 256,
    })
    .unwrap();

    let root = v.root().unwrap();
    let mut expected = BTreeMap::new();
    let mut hit_nospace = false;
    for i in 0..500usize {
        let name = format!("f{i:04}").into_bytes();
        match v.create(root, &name, 0o644) {
            Ok(f) => {
                let payload = vec![(i & 0xff) as u8; 1800];
                match v.write_at(f, 0, &payload) {
                    Ok(_) => {
                        expected.insert(name, payload);
                    }
                    Err(NxfsError::NoSpace) => {
                        // File creation succeeded, write rolled back cleanly -> file stays 0 B.
                        expected.insert(name, Vec::new());
                        hit_nospace = true;
                        break;
                    }
                    Err(e) => panic!("unexpected write error: {e:?}"),
                }
            }
            Err(NxfsError::NoSpace) => {
                hit_nospace = true;
                break;
            }
            Err(e) => panic!("unexpected create error: {e:?}"),
        }
    }
    assert!(hit_nospace, "small volume must hit NoSpace");
    assert!(!expected.is_empty());

    // Batch commits cleanly and passes fsck.
    v.sync().unwrap();
    assert_clean(&mut v);

    let snap = snapshot_tree(&mut v);
    assert_eq!(snap.len(), expected.len());
    for (name, data) in &expected {
        let mut path = vec![b'/'];
        path.extend_from_slice(name);
        assert_eq!(
            snap.get(&path),
            Some(&EntrySnap::File(data.clone(), Vec::new()))
        );
    }

    // Also exercise explicit Store savepoint + rollback on an encrypted multi-level
    // tree (dirty nodes) after an injected NoSpace.
    let mut v2 = vol_inline(4096, 1024);
    let (enc2, key2) = create_enc_root(&mut v2, b"sp_rb", 0x99, 29);
    v2.crypt_unlock(enc2, &key2).unwrap();
    v2.select_subvol(enc2).unwrap();
    let r2 = v2.root().unwrap();
    for i in 0..12 {
        let f = v2.create(r2, format!("s{i:02}").as_bytes(), 0o644).unwrap();
        v2.write_at(f, 0, &[i as u8; 1500]).unwrap();
    }
    v2.sync().unwrap();
    let before_rb = snapshot_tree(&mut v2);

    v2.store.begin().unwrap();
    let sp = v2.store.savepoint().unwrap();
    let injected: Result<(), NxfsError> = (|| {
        // Mutate the multi-level encrypted tree so dirty nodes (with child_tags)
        // and roots are journaled, then fail with NoSpace.
        v2.store
            .insert(enc2, Key::new(9000, T_INODE, 0), &[0u8; 160])?;
        Err(NxfsError::NoSpace)
    })();
    assert_eq!(injected, Err(NxfsError::NoSpace));
    v2.store.rollback(sp);
    v2.store.commit((3000, 0)).unwrap();

    assert_clean(&mut v2);
    assert_eq!(snapshot_tree(&mut v2), before_rb);
}

#[test]
fn lock_unlock_with_cached_nodes_and_open_batch() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"cache_lock", 0x94, 24);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 128,
    })
    .unwrap();

    let root = v.root().unwrap();
    for i in 0..20 {
        let f = v
            .create(root, format!("c{i:02}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[i as u8; 512]).unwrap();
    }
    v.sync().unwrap();
    // Populate cache by reading encrypted nodes.
    let _ = snapshot_tree(&mut v);
    let cached_before = v.store.cache_len();
    assert!(cached_before > 0);

    // Leave an uncommitted batched write open on `enc`, then call `crypt_lock(enc)`.
    let extra = v.create(root, b"batched_before_lock", 0o644).unwrap();
    v.write_at(extra, 0, b"must-commit-on-lock").unwrap();
    assert!(v.batch_pending());

    // Open handle prevents locking the selected root.
    v.open(extra).unwrap();
    assert_eq!(v.crypt_lock(enc), Err(NxfsError::Invalid));
    v.release(extra).unwrap();

    // Locking commits the open batch, drops keys, and evicts all cached nodes of `enc`.
    v.crypt_lock(enc).unwrap();
    assert!(!v.batch_pending());
    assert!(!v.crypt_is_unlocked(enc));
    assert!(v.store.cache_accounting_ok());
    assert!(
        v.store.cache_len() < cached_before,
        "evicting encrypted root must drop its cached nodes"
    );

    // Access while locked returns Locked (never Corrupted or panic).
    assert_eq!(v.root(), Err(NxfsError::Locked));
    assert_eq!(v.select_subvol(enc), Err(NxfsError::Locked));
    assert_eq!(v.root_in(enc), Err(NxfsError::Locked));

    // Re-unlocking restores full access, including the batched write committed by crypt_lock.
    v.crypt_unlock(enc, &key).unwrap();
    assert!(v.crypt_is_unlocked(enc));
    let r = v.root().unwrap();
    let f = v.lookup(r, b"batched_before_lock").unwrap();
    let mut buf = [0u8; 19];
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 19);
    assert_eq!(&buf, b"must-commit-on-lock");
    assert_clean(&mut v);
}

#[test]
fn no_plaintext_names_data_xattrs_or_symlinks_on_raw_disk() {
    let mut v = vol_features(4096, 1024, WITH_INLINE | WITH_LZ4);
    let (enc, key) = create_enc_root_flags(&mut v, b"vault_x", 0x95, 25, CRYPT_FLAG_LZ4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();

    let sentinels: [&[u8]; 10] = [
        b"TOPSECRET_FILENAME_991827",
        b"TOPSECRET_DIRNAME_882736",
        b"TOPSECRET_SYMLINK_773645",
        b"TOPSECRET_PAYLOAD_664554",
        b"user.TOPSECRET_XK_555463",
        b"TOPSECRET_XVAL_446372",
        b"TOPSECRET_EXTENT_FILE_DATA_112233",
        b"TOPSECRET_COMPRESSED_DATA_445566",
        b"TOPSECRET_LARGE_XATTR_VAL_778899",
        b"TOPSECRET_LONG_SYMLINK_TGT_001122",
    ];
    let root = v.root().unwrap();
    // Inline file + small xattr + dir + short symlink.
    let f = v.create(root, sentinels[0], 0o644).unwrap();
    v.write_at(f, 0, sentinels[3]).unwrap();
    v.set_xattr(f, sentinels[4], sentinels[5], 0).unwrap();
    let _d = v.mkdir(root, sentinels[1], 0o755).unwrap();
    let _l = v
        .symlink(root, sentinels[2], b"/secret/target/999")
        .unwrap();

    // Multi-block regular file data.
    let fbig = v.create(root, b"multi_block_file", 0o644).unwrap();
    let mut big_buf = vec![0x24u8; BLOCK * 3];
    big_buf[512..512 + sentinels[6].len()].copy_from_slice(sentinels[6]);
    big_buf[BLOCK + 100..BLOCK + 100 + sentinels[6].len()].copy_from_slice(sentinels[6]);
    v.write_at(fbig, 0, &big_buf).unwrap();

    // Compressed encrypted file data.
    let fcomp = v.create(root, b"comp_file", 0o644).unwrap();
    v.set_compression(fcomp, true).unwrap();
    let mut comp_buf = vec![b'Z'; BLOCK * 3];
    comp_buf[128..128 + sentinels[7].len()].copy_from_slice(sentinels[7]);
    v.write_at(fcomp, 0, &comp_buf).unwrap();

    // Large extent-backed xattr.
    let mut big_xv = vec![b'X'; 12_000];
    big_xv[5000..5000 + sentinels[8].len()].copy_from_slice(sentinels[8]);
    v.set_xattr(fbig, b"user.huge", &big_xv, 0).unwrap();

    // Long extent-backed symlink (> MAX_INLINE).
    let mut long_sym = vec![b'/'; 3000];
    long_sym[100..100 + sentinels[9].len()].copy_from_slice(sentinels[9]);
    let _ls = v.symlink(root, b"long_sym", &long_sym).unwrap();

    let dev = v.unmount().unwrap();

    let mut blk = [0u8; BLOCK];
    for b in 0..dev.total_blocks() {
        dev.read_block(b, &mut blk).unwrap();
        for needle in sentinels {
            assert!(
                !blk.windows(needle.len()).any(|w| w == needle),
                "plaintext sentinel {:?} leaked on raw disk block {b}",
                core::str::from_utf8(needle)
            );
        }
    }
}

#[test]
fn two_encrypted_roots_plus_plain_root_in_one_commit_and_wrong_key() {
    let mut v = vol_inline(8192, 2048);
    let (enc1, key1) = create_enc_root(&mut v, b"enc_one", 0xa1, 31);
    let (enc2, key2) = create_enc_root(&mut v, b"enc_two", 0xa2, 32);

    // Wrong root's key is rejected with BadKey.
    assert_eq!(v.crypt_unlock(enc1, &key2), Err(NxfsError::BadKey));
    assert_eq!(v.crypt_unlock(enc2, &key1), Err(NxfsError::BadKey));
    assert!(!v.crypt_is_unlocked(enc1));
    assert!(!v.crypt_is_unlocked(enc2));

    // Unlock both encrypted roots.
    v.crypt_unlock(enc1, &key1).unwrap();
    v.crypt_unlock(enc2, &key2).unwrap();

    // Modify plain FIRST_SUBVOL, enc1, and enc2 in ONE Store transaction/commit.
    let gen_before = v.store.generation();
    v.store.begin().unwrap();
    let tgen = v.store.txn_gen();
    let plain_ino = InodeItem::new(tgen, S_IFREG | 0o644, 1, (1500, 0));
    let enc1_ino = InodeItem::new(tgen, S_IFREG | 0o600, 1, (1500, 0));
    let enc2_ino = InodeItem::new(tgen, S_IFREG | 0o640, 1, (1500, 0));
    // Insert synthetic inode items (for multi-tree commit verification) using
    // proper root entries via Volume? Even better: test atomic multi-tree store
    // commit AND clean Volume ops across all three trees.
    v.store
        .insert(FIRST_SUBVOL, Key::new(900, T_INODE, 0), &plain_ino.encode())
        .unwrap();
    v.store
        .insert(enc1, Key::new(901, T_INODE, 0), &enc1_ino.encode())
        .unwrap();
    v.store
        .insert(enc2, Key::new(902, T_INODE, 0), &enc2_ino.encode())
        .unwrap();
    v.store.commit((1500, 0)).unwrap();
    assert_eq!(v.store.generation(), gen_before + 1);

    let tag1 = v.subvol_item(enc1).unwrap().root.tag;
    let tag2 = v.subvol_item(enc2).unwrap().root.tag;
    assert_ne!(tag1, tag2);

    // Remount, unlock both, and verify all three trees' items persisted from the single commit.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
    v.crypt_unlock(enc1, &key1).unwrap();
    v.crypt_unlock(enc2, &key2).unwrap();
    assert_eq!(
        InodeItem::decode(
            &v.store
                .get(FIRST_SUBVOL, &Key::new(900, T_INODE, 0))
                .unwrap()
                .unwrap()
        )
        .unwrap(),
        plain_ino
    );
    assert_eq!(
        InodeItem::decode(
            &v.store
                .get(enc1, &Key::new(901, T_INODE, 0))
                .unwrap()
                .unwrap()
        )
        .unwrap(),
        enc1_ino
    );
    assert_eq!(
        InodeItem::decode(
            &v.store
                .get(enc2, &Key::new(902, T_INODE, 0))
                .unwrap()
                .unwrap()
        )
        .unwrap(),
        enc2_ino
    );
    let r = super::fsck::check(&mut v.store);
    assert!(r.ok(), "structural fsck failed: {:#?}", r.problems);
}

#[test]
fn locked_reclaim_skips_orphans_and_locked_delete_cleans_populated_root() {
    let mut v = vol_inline(8192, 2048);
    let (enc, key) = create_enc_root(&mut v, b"reclaim_enc", 0xa3, 33);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();

    // Create an open file, unlink it (leaving a mark), then drop the handle
    // via `forget_handle` so it looks like a crash-left orphan.
    let f = v.create(root, b"orphan_me", 0o644).unwrap();
    v.write_at(f, 0, b"orphan-inline-data").unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"orphan_me").unwrap();
    v.forget_handle(f.ino);
    assert!(has_work(&mut v, enc));

    // Lock `enc` BEFORE switching subvolume (`select_subvol` runs `sync()` ->
    // `reclaim_all()`, which legitimately reclaims closed orphans of any
    // unlocked root). Once locked, both `select_subvol`'s sync and remount's
    // `mount_reclaim` must skip the locked root's orphan.
    v.crypt_lock(enc).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    assert_eq!(v.reclaim(16).unwrap(), 0);
    assert!(has_work(&mut v, enc));
    assert_clean(&mut v);

    // Remount also runs `mount_reclaim` while `enc` is locked and must keep the orphan.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
    assert!(!v.reclaim_pending().unwrap());
    assert_eq!(v.reclaim(16).unwrap(), 0);
    assert!(has_work(&mut v, enc));
    assert_clean(&mut v);

    // Unlock `enc`: now reclaim_pending() sees it and reclaim() cleans it.
    v.crypt_unlock(enc, &key).unwrap();
    assert!(v.reclaim_pending().unwrap());
    assert!(v.reclaim(16).unwrap() >= 1);
    assert!(!has_work(&mut v, enc));
    assert_clean(&mut v);

    // Populate multiple encrypted nodes in `enc`, lock it, and delete it while locked.
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    for i in 0..30 {
        let cf = v
            .create(root, format!("d{i:03}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(cf, 0, &[i as u8; 1000]).unwrap();
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc).unwrap();
    v.delete_subvol(enc).unwrap();
    assert!(
        v.store
            .get(ROOT_TREE, &Key::new(enc, T_SUBVOL, 0))
            .unwrap()
            .is_none()
    );
    assert_clean(&mut v);
}

#[test]
fn wrong_tag_in_the_subvolume_item_is_refused() {
    let mut v = vol_inline(8192, 2048);
    let (enc, key) = create_enc_root(&mut v, b"zero_tag", 0xa4, 34);
    let whole = v.subvol_item(enc).unwrap();
    type Change = fn(&mut [u8; TAG_LEN]);
    for change in [(|t| t.fill(0)) as Change, |t| t[7] ^= 1] {
        let mut sv = whole.clone();
        change(&mut sv.root.tag);
        put_subvol_item(&mut v, enc, &sv);
        assert_eq!(v.crypt_unlock(enc, &key), Err(NxfsError::Corrupted));
        assert!(!v.check().ok());
    }
    put_subvol_item(&mut v, enc, &whole);
    v.crypt_unlock(enc, &key).unwrap();
    assert_clean(&mut v);
}

#[test]
fn plain_volume_image_deterministic_and_byte_identical() {
    // Plain volumes (no encryption enabled) must stay byte-identical and produce
    // purely plain nodes with zero encryption feature bits.
    let build_plain = || -> MemoryDisk {
        let mut v = vol_inline(2048, 1024);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"dir", 0o755).unwrap();
        for i in 0..10 {
            let f = v
                .create(d, format!("file_{i:02}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, format!("content-{i:02}").as_bytes())
                .unwrap();
        }
        v.rename(d, b"file_00", root, b"moved", 0).unwrap();
        v.unlink(d, b"file_01").unwrap();
        assert!(!v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));
        let sv = v.subvol_item(FIRST_SUBVOL).unwrap();
        assert_eq!((sv.root.kind, sv.root.tag), (NODE_PLAIN, [0; TAG_LEN]));
        assert_eq!(sv.encode().len(), SubvolRef::LEN + sv.name.len());
        assert_clean(&mut v);
        v.unmount().unwrap()
    };
    let d1 = build_plain();
    let d2 = build_plain();
    assert_eq!(d1.total_blocks(), d2.total_blocks());
    let mut b1 = [0u8; BLOCK];
    let mut b2 = [0u8; BLOCK];
    for blk in 0..d1.total_blocks() {
        d1.read_block(blk, &mut b1).unwrap();
        d2.read_block(blk, &mut b2).unwrap();
        assert_eq!(b1, b2, "plain volume diverged at block {blk}");
        assert_ne!(b1[0..4], ENCRYPTED_NODE_MAGIC);
    }
}

#[test]
fn differential_plain_vs_encrypted_walks_and_ops() {
    use alloc::collections::BTreeSet;

    // Part 1: Volume-level differential test across PerCall and Batched modes
    // with remounts, comparing every return value and full namespace snapshot.
    for durability in [
        Durability::PerCall,
        Durability::Batched {
            max_dirty_nodes: 32,
        },
    ] {
        let mut vp = vol_inline(8192, 2048);
        let mut ve = vol_inline(8192, 2048);
        let (enc, key) = create_enc_root(&mut ve, b"diff_enc", 0xb1, 41);
        ve.crypt_unlock(enc, &key).unwrap();
        ve.select_subvol(enc).unwrap();
        vp.set_durability(durability).unwrap();
        ve.set_durability(durability).unwrap();

        let rp = vp.root().unwrap();
        let re = ve.root().unwrap();
        let mut dirs_p = Vec::new();
        let mut dirs_e = Vec::new();
        for d in 0..4 {
            let name = format!("d{d}");
            dirs_p.push(vp.mkdir(rp, name.as_bytes(), 0o755).unwrap());
            dirs_e.push(ve.mkdir(re, name.as_bytes(), 0o755).unwrap());
        }

        // Create 160 files with inline data + xattrs (triggers multi-level splits).
        for i in 0..160usize {
            let d = i % 4;
            let name = format!("file_{i:03}");
            let payload = vec![(i as u8).wrapping_mul(13); 900];
            let fp = vp.create(dirs_p[d], name.as_bytes(), 0o644).unwrap();
            let fe = ve.create(dirs_e[d], name.as_bytes(), 0o644).unwrap();
            assert_eq!(
                vp.write_at(fp, 0, &payload).unwrap(),
                ve.write_at(fe, 0, &payload).unwrap()
            );
            if i.is_multiple_of(5) {
                let xv = format!("xval-{i}").into_bytes();
                vp.set_xattr(fp, b"user.k1", &xv, 0).unwrap();
                ve.set_xattr(fe, b"user.k1", &xv, 0).unwrap();
                vp.set_xattr(fp, b"user.k2", b"second", 0).unwrap();
                ve.set_xattr(fe, b"user.k2", b"second", 0).unwrap();
            }
            if i.is_multiple_of(11) {
                let ln = format!("sym_{i:03}");
                let tgt = format!("/tgt/{i}");
                vp.symlink(dirs_p[d], ln.as_bytes(), tgt.as_bytes())
                    .unwrap();
                ve.symlink(dirs_e[d], ln.as_bytes(), tgt.as_bytes())
                    .unwrap();
            }
        }
        // Hard link, rename (cross-dir + overwrite), xattr remove, missing lookup.
        let f0p = vp.lookup(dirs_p[0], b"file_000").unwrap();
        let f0e = ve.lookup(dirs_e[0], b"file_000").unwrap();
        vp.link(f0p, dirs_p[1], b"hard_000").unwrap();
        ve.link(f0e, dirs_e[1], b"hard_000").unwrap();
        assert_eq!(
            vp.getattr(f0p).unwrap().nlink,
            ve.getattr(f0e).unwrap().nlink
        );
        vp.rename(dirs_p[0], b"file_004", dirs_p[2], b"file_002", 0)
            .unwrap();
        ve.rename(dirs_e[0], b"file_004", dirs_e[2], b"file_002", 0)
            .unwrap();
        vp.remove_xattr(f0p, b"user.k2").unwrap();
        ve.remove_xattr(f0e, b"user.k2").unwrap();
        assert_eq!(
            vp.lookup(dirs_p[0], b"nonexistent"),
            Err(NxfsError::NotFound)
        );
        assert_eq!(
            ve.lookup(dirs_e[0], b"nonexistent"),
            Err(NxfsError::NotFound)
        );

        // Paginated readdir must match entry-for-entry (DIR_INDEX order).
        for d in 0..4 {
            let mut cp = 0u64;
            let mut ce = 0u64;
            loop {
                let ep = vp.readdir(dirs_p[d], cp, 7).unwrap();
                let ee = ve.readdir(dirs_e[d], ce, 7).unwrap();
                let np: Vec<(Vec<u8>, u8)> = ep.iter().map(|e| (e.name.clone(), e.ty)).collect();
                let ne: Vec<(Vec<u8>, u8)> = ee.iter().map(|e| (e.name.clone(), e.ty)).collect();
                assert_eq!(np, ne);
                if ep.is_empty() {
                    break;
                }
                cp = ep.last().unwrap().next;
                ce = ee.last().unwrap().next;
            }
        }
        assert_eq!(snapshot_tree(&mut vp), snapshot_tree(&mut ve));

        // Sync, remount, re-unlock, re-verify both trees are multi-level and identical.
        vp.sync().unwrap();
        ve.sync().unwrap();
        assert!(vp.store.root_of(FIRST_SUBVOL).unwrap().level >= 1);
        assert!(ve.store.root_of(enc).unwrap().level >= 1);
        vp = Volume::mount(vp.unmount().unwrap(), false, (3000, 0)).unwrap();
        ve = Volume::mount(ve.unmount().unwrap(), false, (3000, 0)).unwrap();
        ve.crypt_unlock(enc, &key).unwrap();
        ve.select_subvol(enc).unwrap();
        vp.set_durability(durability).unwrap();
        ve.set_durability(durability).unwrap();
        assert_eq!(snapshot_tree(&mut vp), snapshot_tree(&mut ve));

        // Delete most files to exercise sibling merges and root collapse on both paths.
        let rp = vp.root().unwrap();
        let re = ve.root().unwrap();
        for d in 0..4 {
            let dn = format!("d{d}");
            let dp = vp.lookup(rp, dn.as_bytes()).unwrap();
            let de = ve.lookup(re, dn.as_bytes()).unwrap();
            let entries_p = vp.readdir(dp, 0, 1024).unwrap();
            let entries_e = ve.readdir(de, 0, 1024).unwrap();
            assert_eq!(entries_p.len(), entries_e.len());
            for ent in &entries_p {
                if ent.name == b"file_000" {
                    continue;
                }
                vp.unlink(dp, &ent.name).unwrap();
                ve.unlink(de, &ent.name).unwrap();
            }
        }
        assert_eq!(snapshot_tree(&mut vp), snapshot_tree(&mut ve));
        vp.sync().unwrap();
        ve.sync().unwrap();
        // Both trees shrank to the same shape: at most a root over two leaves
        // that are each too full to merge (above a quarter block).
        let shape = |v: &mut Volume<MemoryDisk>, tree: u64| {
            let mut nodes: Vec<(u8, usize)> = Vec::new();
            v.store
                .walk(tree, &mut |_, n| {
                    nodes.push((n.level, if n.is_leaf() { 0 } else { n.len() }));
                    Ok(())
                })
                .unwrap();
            nodes
        };
        let (sp, se) = (shape(&mut vp, FIRST_SUBVOL), shape(&mut ve, enc));
        assert_eq!(sp, se);
        assert!(sp.len() <= 3, "tree did not shrink: {sp:?}");
        assert_clean(&mut vp);
        assert_clean(&mut ve);
    }

    // Part 1b: Data-block differential test (multi-block writes, partial
    // overwrites, appends, truncates, prealloc/punch/zero, LZ4 compression,
    // long symlinks, and large xattrs) across PerCall and Batched modes.
    for durability in [
        Durability::PerCall,
        Durability::Batched {
            max_dirty_nodes: 32,
        },
    ] {
        let feat = WITH_INLINE | WITH_LZ4;
        let mut vp = vol_features(8192, 2048, feat);
        let mut ve = vol_features(8192, 2048, feat);
        let (enc, key) = create_enc_root_flags(&mut ve, b"diff_data", 0xb3, 43, CRYPT_FLAG_LZ4);
        ve.crypt_unlock(enc, &key).unwrap();
        ve.select_subvol(enc).unwrap();
        vp.set_durability(durability).unwrap();
        ve.set_durability(durability).unwrap();

        let rp = vp.root().unwrap();
        let re = ve.root().unwrap();

        // Multi-block write, partial overwrite, sparse append, truncate, prealloc, punch, zero.
        let fp = vp.create(rp, b"data.bin", 0o644).unwrap();
        let fe = ve.create(re, b"data.bin", 0o644).unwrap();
        let init: Vec<u8> = (0..BLOCK * 5 + 777)
            .map(|i| ((i * 31) ^ (i >> 5)) as u8)
            .collect();
        assert_eq!(vp.write_at(fp, 0, &init).unwrap(), init.len());
        assert_eq!(ve.write_at(fe, 0, &init).unwrap(), init.len());
        // Partial-block overwrite spanning 2 block boundaries.
        let patch = vec![0x99u8; BLOCK + 600];
        assert_eq!(vp.write_at(fp, 3800, &patch).unwrap(), patch.len());
        assert_eq!(ve.write_at(fe, 3800, &patch).unwrap(), patch.len());
        // Sparse append past EOF.
        let tail = vec![0x4au8; 2500];
        let append_off = (BLOCK * 7 + 300) as u64;
        assert_eq!(vp.write_at(fp, append_off, &tail).unwrap(), tail.len());
        assert_eq!(ve.write_at(fe, append_off, &tail).unwrap(), tail.len());
        // Preallocate + write into preallocated range.
        vp.fallocate(fp, 0, (BLOCK * 9) as u64, (BLOCK * 3) as u64)
            .unwrap();
        ve.fallocate(fe, 0, (BLOCK * 9) as u64, (BLOCK * 3) as u64)
            .unwrap();
        let pre_w = vec![0x6du8; BLOCK + 333];
        assert_eq!(
            vp.write_at(fp, (BLOCK * 9 + 1000) as u64, &pre_w).unwrap(),
            pre_w.len()
        );
        assert_eq!(
            ve.write_at(fe, (BLOCK * 9 + 1000) as u64, &pre_w).unwrap(),
            pre_w.len()
        );
        // Punch hole and zero range.
        vp.fallocate(
            fp,
            FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
            (BLOCK + 500) as u64,
            (BLOCK * 2) as u64,
        )
        .unwrap();
        ve.fallocate(
            fe,
            FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
            (BLOCK + 500) as u64,
            (BLOCK * 2) as u64,
        )
        .unwrap();
        vp.fallocate(
            fp,
            FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
            (BLOCK * 4 + 200) as u64,
            (BLOCK + 900) as u64,
        )
        .unwrap();
        ve.fallocate(
            fe,
            FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
            (BLOCK * 4 + 200) as u64,
            (BLOCK + 900) as u64,
        )
        .unwrap();
        // Truncate shrink + extend.
        vp.truncate(fp, (BLOCK * 10 + 123) as u64).unwrap();
        ve.truncate(fe, (BLOCK * 10 + 123) as u64).unwrap();
        vp.truncate(fp, (BLOCK * 11 + 50) as u64).unwrap();
        ve.truncate(fe, (BLOCK * 11 + 50) as u64).unwrap();

        // Compressed file (LZ4).
        let cp = vp.create(rp, b"comp.bin", 0o644).unwrap();
        let ce = ve.create(re, b"comp.bin", 0o644).unwrap();
        vp.set_compression(cp, true).unwrap();
        ve.set_compression(ce, true).unwrap();
        let comp_data: Vec<u8> = (0..BLOCK * 6)
            .map(|i| {
                if i % 128 < 110 {
                    0x37
                } else {
                    (i & 0xff) as u8
                }
            })
            .collect();
        assert_eq!(vp.write_at(cp, 0, &comp_data).unwrap(), comp_data.len());
        assert_eq!(ve.write_at(ce, 0, &comp_data).unwrap(), comp_data.len());

        // Long symlink (> MAX_INLINE) and large xattr (> XATTR_INLINE_MAX).
        let long_tgt: Vec<u8> = (0..3000).map(|i| b'a' + (i % 26) as u8).collect();
        vp.symlink(rp, b"long_sym", &long_tgt).unwrap();
        ve.symlink(re, b"long_sym", &long_tgt).unwrap();
        let big_xv: Vec<u8> = (0..20_000u32)
            .map(|i| (i.wrapping_mul(7) & 0xff) as u8)
            .collect();
        vp.set_xattr(fp, b"user.big", &big_xv, 0).unwrap();
        ve.set_xattr(fe, b"user.big", &big_xv, 0).unwrap();

        assert_eq!(snapshot_tree(&mut vp), snapshot_tree(&mut ve));
        vp.sync().unwrap();
        ve.sync().unwrap();
        vp = Volume::mount(vp.unmount().unwrap(), false, (3500, 0)).unwrap();
        ve = Volume::mount(ve.unmount().unwrap(), false, (3500, 0)).unwrap();
        ve.crypt_unlock(enc, &key).unwrap();
        ve.select_subvol(enc).unwrap();
        assert_eq!(snapshot_tree(&mut vp), snapshot_tree(&mut ve));
        assert_clean(&mut vp);
        assert_clean(&mut ve);
    }

    // Part 2: Store-level differential test exercising every plain vs encrypted
    // B-tree method directly (get, seek_ge, seek_le, range, range_visit,
    // shared variants, walk, walk_shared, walk_leaves_resilient_from,
    // pointer_to_node) both mid-transaction and after commit + remount.
    let mut v = vol_inline(8192, 2048);
    let plain = FIRST_SUBVOL;
    let (enc, key) = create_enc_root(&mut v, b"diff_store_enc", 0xb2, 42);
    v.crypt_unlock(enc, &key).unwrap();

    let key_at = |i: u64| Key::new(10_000 + i * 2, T_INODE, i % 7);
    let lo_bound = Key::new(10_000, 0, 0);
    let hi_bound = Key::new(20_000, 0, 0);

    let check_store_parity = |store: &mut Store<MemoryDisk>| {
        // get & get_shared on present, absent, and boundary keys.
        for i in 0..260u64 {
            let k = key_at(i);
            assert_eq!(
                store.get(plain, &k).unwrap(),
                store.get(enc, &k).unwrap(),
                "get mismatch at {i}"
            );
            assert_eq!(
                store.get_shared(plain, &k).unwrap(),
                store.get_shared(enc, &k).unwrap(),
                "get_shared mismatch at {i}"
            );
            let miss = Key::new(10_000 + i * 2 + 1, T_INODE, 0);
            assert_eq!(store.get(plain, &miss).unwrap(), None);
            assert_eq!(store.get(enc, &miss).unwrap(), None);
            assert_eq!(store.get_shared(plain, &miss).unwrap(), None);
            assert_eq!(store.get_shared(enc, &miss).unwrap(), None);
        }
        // seek_ge / seek_le (mut and shared) at exact, gap, before, and past keys.
        let probes = [
            Key::new(9_999, 0, 0),
            Key::new(10_000, 0, 0),
            key_at(0),
            Key::new(10_001, T_INODE, 0),
            key_at(65),
            Key::new(10_131, T_INODE, 3),
            key_at(199),
            Key::new(10_519, T_INODE, 9),
            hi_bound,
        ];
        for p in &probes {
            assert_eq!(
                store.seek_ge(plain, p).unwrap(),
                store.seek_ge(enc, p).unwrap()
            );
            assert_eq!(
                store.seek_ge_shared(plain, p).unwrap(),
                store.seek_ge_shared(enc, p).unwrap()
            );
            // Filter seek_le below lo_bound because ROOT_INO / T_CRYPT_META differ.
            let lp = store
                .seek_le(plain, p)
                .unwrap()
                .filter(|(k, _)| *k >= lo_bound);
            let le = store
                .seek_le(enc, p)
                .unwrap()
                .filter(|(k, _)| *k >= lo_bound);
            assert_eq!(lp, le);
            let lps = store
                .seek_le_shared(plain, p)
                .unwrap()
                .filter(|(k, _)| *k >= lo_bound);
            let les = store
                .seek_le_shared(enc, p)
                .unwrap()
                .filter(|(k, _)| *k >= lo_bound);
            assert_eq!(lps, les);
        }
        // range / range_shared / range_visit / range_visit_shared with full and limited windows.
        for &(a, b, lim) in &[
            (lo_bound, hi_bound, usize::MAX),
            (key_at(10), key_at(210), usize::MAX),
            (key_at(3), key_at(240), 37),
            (Key::new(10_005, 0, 0), Key::new(10_006, 0, 0), 10),
        ] {
            let rp = store.range(plain, a, b, lim).unwrap();
            let re = store.range(enc, a, b, lim).unwrap();
            assert_eq!(rp, re);
            assert_eq!(store.range_shared(plain, a, b, lim).unwrap(), re);
            assert_eq!(store.range_shared(enc, a, b, lim).unwrap(), re);

            let mut vp_items = Vec::new();
            let mut ve_items = Vec::new();
            let mut vp_sh = Vec::new();
            let mut ve_sh = Vec::new();
            store
                .range_visit(plain, a, b, lim, |k, val| {
                    vp_items.push((*k, val.to_vec()));
                    Ok(vp_items.len() < 29)
                })
                .unwrap();
            store
                .range_visit(enc, a, b, lim, |k, val| {
                    ve_items.push((*k, val.to_vec()));
                    Ok(ve_items.len() < 29)
                })
                .unwrap();
            store
                .range_visit_shared(plain, a, b, lim, |k, val| {
                    vp_sh.push((*k, val.to_vec()));
                    Ok(vp_sh.len() < 29)
                })
                .unwrap();
            store
                .range_visit_shared(enc, a, b, lim, |k, val| {
                    ve_sh.push((*k, val.to_vec()));
                    Ok(ve_sh.len() < 29)
                })
                .unwrap();
            assert_eq!(vp_items, ve_items);
            assert_eq!(vp_sh, ve_items);
            assert_eq!(ve_sh, ve_items);
        }
        // walk, walk_shared, walk_leaves_resilient_from, and pointer_to_node.
        let mut collect_walk = |tree: u64| -> Vec<(Key, Vec<u8>)> {
            let mut items = Vec::new();
            let mut nodes = Vec::new();
            store
                .walk(tree, &mut |blk, n| {
                    nodes.push((blk, n.level, n.low));
                    if let Body::Leaf(v) = &n.body {
                        for (k, d) in v {
                            if *k >= lo_bound && *k < hi_bound {
                                items.push((*k, d.clone()));
                            }
                        }
                    }
                    Ok(())
                })
                .unwrap();
            for (blk, lvl, low) in nodes {
                assert!(
                    store
                        .pointer_to_node(tree, lvl, &low, blk)
                        .unwrap()
                        .is_some(),
                    "no pointer to node {blk} in tree {tree}"
                );
            }
            let mut seen = BTreeSet::new();
            let mut shared_items = Vec::new();
            store
                .walk_shared(tree, &mut seen, &mut |_, n, first| {
                    if first && let Body::Leaf(v) = &n.body {
                        for (k, d) in v {
                            if *k >= lo_bound && *k < hi_bound {
                                shared_items.push((*k, d.clone()));
                            }
                        }
                    }
                    Ok(())
                })
                .unwrap();
            items.sort_by_key(|(k, _)| *k);
            shared_items.sort_by_key(|(k, _)| *k);
            assert_eq!(items, shared_items);

            let mut seen2 = BTreeSet::new();
            let mut leaf_items = Vec::new();
            let start = key_at(40);
            store
                .walk_leaves_resilient_from(
                    tree,
                    &start,
                    &mut seen2,
                    &mut |n| {
                        if let Body::Leaf(v) = &n.body {
                            for (k, d) in v {
                                if *k >= start && *k < hi_bound {
                                    leaf_items.push((*k, d.clone()));
                                }
                            }
                        }
                        Ok(true)
                    },
                    &mut |_, e| panic!("unexpected bad node: {e:?}"),
                )
                .unwrap();
            let expected_tail: Vec<_> =
                items.iter().filter(|(k, _)| *k >= start).cloned().collect();
            assert_eq!(leaf_items, expected_tail);
            items
        };
        let wp = collect_walk(plain);
        let we = collect_walk(enc);
        assert_eq!(wp, we);
    };

    // Insert 250 items in one txn, check dirty-node parity, commit, check clean parity.
    v.store.begin().unwrap();
    for i in 0..250u64 {
        let k = key_at(i);
        let val = vec![(i % 251) as u8; 120 + (i as usize % 80)];
        v.store.insert(plain, k, &val).unwrap();
        v.store.insert(enc, k, &val).unwrap();
    }
    check_store_parity(&mut v.store);
    v.store.commit((4000, 0)).unwrap();
    assert!(v.store.root_of(plain).unwrap().level >= 1);
    assert!(v.store.root_of(enc).unwrap().level >= 1);
    check_store_parity(&mut v.store);

    // Remount + unlock -> cold cache parity.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (4100, 0)).unwrap();
    v.crypt_unlock(enc, &key).unwrap();
    check_store_parity(&mut v.store);

    // Delete 245 items in one txn (merges + root collapse), check dirty & clean parity.
    v.store.begin().unwrap();
    for i in 0..245u64 {
        let k = key_at(i);
        assert!(v.store.delete(plain, &k).unwrap());
        assert!(v.store.delete(enc, &k).unwrap());
    }
    check_store_parity(&mut v.store);
    v.store.commit((4200, 0)).unwrap();
    assert_eq!(v.store.root_of(plain).unwrap().level, 0);
    assert_eq!(v.store.root_of(enc).unwrap().level, 0);
    check_store_parity(&mut v.store);

    let r = super::fsck::check(&mut v.store);
    assert!(r.ok(), "structural fsck failed: {:#?}", r.problems);
}

// ======================================================================
// Encrypted data blocks and the tag tree of each root
// ======================================================================

#[test]
fn data_block_roundtrip_and_ciphertext_differs_from_plaintext() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"data_rt", 0xc1, 51);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();

    let root = v.root().unwrap();
    let f = v.create(root, b"payload.bin", 0o644).unwrap();
    let mut payload = vec![0u8; BLOCK * 6 + 317];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i as u8).wrapping_mul(19)).wrapping_add((i >> 8) as u8);
    }
    assert_eq!(v.write_at(f, 0, &payload).unwrap(), payload.len());
    let ext = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ext.kind, EXT_REGULAR);
    assert_eq!(ext.disk_len, 7);

    // Every physical data block on disk must differ from plaintext AND match CSUM_TREE(ciphertext).
    let mut raw = [0u8; BLOCK];
    for i in 0..ext.disk_len {
        let blk = ext.disk_start + i;
        v.store.dev.read_block(blk, &mut raw).unwrap();
        let lo = (i as usize) * BLOCK;
        let hi = (lo + BLOCK).min(payload.len());
        let mut expected_plain = [0u8; BLOCK];
        expected_plain[..hi - lo].copy_from_slice(&payload[lo..hi]);
        assert_ne!(raw, expected_plain, "block {blk} must be encrypted");
        assert_eq!(
            v.csum_get(blk).unwrap(),
            Some(crc32c(&raw)),
            "CSUM_TREE must hold CRC32C(ciphertext)"
        );
        assert!(v.store.tag_get_shared(enc, blk).unwrap().is_some());
    }

    // Remount, unlock, verify full read + unaligned partial reads + fsck.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
    assert_clean(&mut v);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_clean(&mut v);

    let root = v.root().unwrap();
    let f = v.lookup(root, b"payload.bin").unwrap();
    let mut got = vec![0u8; payload.len()];
    assert_eq!(v.read_at(f, 0, &mut got).unwrap(), payload.len());
    assert_eq!(got, payload);

    // Partial unaligned read across block boundary.
    let mut slice = vec![0u8; 1500];
    assert_eq!(v.read_at(f, 3500, &mut slice).unwrap(), 1500);
    assert_eq!(&slice[..], &payload[3500..5000]);
}

#[test]
fn data_tamper_swap_two_blocks_and_csum_entries() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"swap_blks", 0xc2, 52);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();

    let root = v.root().unwrap();
    let f = v.create(root, b"two.bin", 0o644).unwrap();
    let mut data = vec![0u8; BLOCK * 2];
    data[..BLOCK].fill(0xAA);
    data[BLOCK..].fill(0xBB);
    assert_eq!(v.write_at(f, 0, &data).unwrap(), data.len());
    let ext = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let (b0, b1) = (ext.disk_start, ext.disk_start + 1);
    let mut raw0 = [0u8; BLOCK];
    let mut raw1 = [0u8; BLOCK];
    v.store.dev.read_block(b0, &mut raw0).unwrap();
    v.store.dev.read_block(b1, &mut raw1).unwrap();

    // Lock root, swap ciphertext of b0 and b1 on disk AND swap their CSUM_TREE CRCs.
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc).unwrap();
    v.store.dev.write_block(b0, &raw1).unwrap();
    v.store.dev.write_block(b1, &raw0).unwrap();
    v.store.begin().unwrap();
    v.csum_insert(b0, &[crc32c(&raw1), crc32c(&raw0)]).unwrap();
    v.store.commit((2100, 0)).unwrap();

    // Remount locked: CRC32C(ciphertext) still matches -> locked fsck passes!
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2200, 0)).unwrap();
    assert_clean(&mut v);

    // Unlock: read_at and unlocked fsck MUST fail with Corrupted, never returning unauth bytes.
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"two.bin").unwrap();
    let mut out = [0x55u8; BLOCK * 2];
    assert_eq!(v.read_at(f, 0, &mut out), Err(NxfsError::Corrupted));
    assert!(
        out.iter().all(|&b| b == 0),
        "a failed read leaves zeros in the buffer, nothing that was not proved"
    );
    let report = v.check();
    assert!(!report.ok(), "unlocked fsck must catch swapped data blocks");
}

#[test]
fn data_tamper_swap_across_files_and_roots() {
    let mut v = vol_inline(8192, 2048);
    let (enc1, key1) = create_enc_root(&mut v, b"swap_r1", 0xc3, 53);
    let (enc2, key2) = create_enc_root(&mut v, b"swap_r2", 0xc4, 54);
    v.crypt_unlock(enc1, &key1).unwrap();
    v.crypt_unlock(enc2, &key2).unwrap();

    // Two files in root 1 and one file in root 2.
    v.select_subvol(enc1).unwrap();
    let r1 = v.root().unwrap();
    let fa = v.create(r1, b"a.bin", 0o644).unwrap();
    let fb = v.create(r1, b"b.bin", 0o644).unwrap();
    v.write_at(fa, 0, &[0x11u8; BLOCK]).unwrap();
    v.write_at(fb, 0, &[0x22u8; BLOCK]).unwrap();
    let ba = FileExtent::decode(
        &v.store
            .get(enc1, &Key::new(fa.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .disk_start;
    let bb = FileExtent::decode(
        &v.store
            .get(enc1, &Key::new(fb.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .disk_start;

    v.select_subvol(enc2).unwrap();
    let r2 = v.root().unwrap();
    let fc = v.create(r2, b"c.bin", 0o644).unwrap();
    v.write_at(fc, 0, &[0x33u8; BLOCK]).unwrap();
    let bc = FileExtent::decode(
        &v.store
            .get(enc2, &Key::new(fc.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .disk_start;

    let mut raw_a = [0u8; BLOCK];
    let mut raw_c = [0u8; BLOCK];
    v.store.dev.read_block(ba, &mut raw_a).unwrap();
    v.store.dev.read_block(bc, &mut raw_c).unwrap();

    // Case 1: copy block + CSUM from file A into file B (same root).
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc1).unwrap();
    v.crypt_lock(enc2).unwrap();
    v.store.dev.write_block(bb, &raw_a).unwrap();
    v.store.begin().unwrap();
    v.csum_insert(bb, &[crc32c(&raw_a)]).unwrap();
    v.store.commit((2100, 0)).unwrap();

    let mut v1 = Volume::mount(v.unmount().unwrap(), false, (2200, 0)).unwrap();
    assert_clean(&mut v1); // locked CRC passes
    v1.crypt_unlock(enc1, &key1).unwrap();
    v1.select_subvol(enc1).unwrap();
    let root = v1.root().unwrap();
    let fb1 = v1.lookup(root, b"b.bin").unwrap();
    let mut out = [0u8; BLOCK];
    assert_eq!(v1.read_at(fb1, 0, &mut out), Err(NxfsError::Corrupted));
    assert!(!v1.check().ok());

    // Case 2: copy block + CSUM from root 2 (file C) into root 1 (file A).
    v1.select_subvol(FIRST_SUBVOL).unwrap();
    v1.crypt_lock(enc1).unwrap();
    v1.store.dev.write_block(ba, &raw_c).unwrap();
    v1.store.begin().unwrap();
    v1.csum_insert(ba, &[crc32c(&raw_c)]).unwrap();
    v1.store.commit((2300, 0)).unwrap();

    let mut v2 = Volume::mount(v1.unmount().unwrap(), false, (2400, 0)).unwrap();
    assert_clean(&mut v2);
    v2.crypt_unlock(enc1, &key1).unwrap();
    v2.select_subvol(enc1).unwrap();
    let root = v2.root().unwrap();
    let fa2 = v2.lookup(root, b"a.bin").unwrap();
    assert_eq!(v2.read_at(fa2, 0, &mut out), Err(NxfsError::Corrupted));
    assert!(!v2.check().ok());
}

#[test]
fn data_prealloc_in_place_conversion_keeps_generation_invariant() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"prealloc", 0xc5, 55);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();

    let root = v.root().unwrap();
    let f = v.create(root, b"pre.bin", 0o644).unwrap();
    // Fallocate a 6-block extent in generation G1.
    v.fallocate(f, 0, 0, (BLOCK * 6) as u64).unwrap();
    let g1 = v.store.generation();
    let orig = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(orig.kind, EXT_PREALLOC);
    assert_eq!(orig.disk_len, 6);
    assert_eq!(orig.generation, g1);
    let base_start = orig.disk_start;
    // Unwritten prealloc blocks must NOT have tag-tree entries yet.
    for i in 0..6u64 {
        assert!(
            v.store
                .tag_get_shared(enc, base_start + i)
                .unwrap()
                .is_none()
        );
    }

    // Convert middle blocks 2..4 in generation G2 (in-place, no CoW).
    let mid_data: Vec<u8> = (0..BLOCK * 2).map(|i| ((i * 7) ^ 0x4e) as u8).collect();
    assert_eq!(
        v.write_at(f, (BLOCK * 2) as u64, &mid_data).unwrap(),
        mid_data.len()
    );
    let g2 = v.store.generation();
    assert!(g2 > g1);

    // Inspect all three resulting extent pieces:
    // left [0..2) EXT_PREALLOC, middle [2..4) EXT_REGULAR, right [4..6) EXT_PREALLOC,
    // physical addresses unchanged. The unwritten pieces keep generation G1.
    let left = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let mid = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, (BLOCK * 2) as u64))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let right = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, (BLOCK * 4) as u64))
            .unwrap()
            .unwrap(),
    )
    .unwrap();

    assert_eq!(left.kind, EXT_PREALLOC);
    assert_eq!(left.disk_start, base_start);
    assert_eq!(left.disk_len, 2);
    assert_eq!(left.generation, g1);

    assert_eq!(mid.kind, EXT_REGULAR);
    assert_eq!(mid.disk_start, base_start + 2);
    assert_eq!(mid.disk_len, 2);
    assert_eq!(mid.generation, g2);

    assert_eq!(right.kind, EXT_PREALLOC);
    assert_eq!(right.disk_start, base_start + 4);
    assert_eq!(right.disk_len, 2);
    assert_eq!(right.generation, g1);

    // Only middle converted blocks carry tags; unwritten sides still have no tags.
    assert!(v.store.tag_get_shared(enc, base_start).unwrap().is_none());
    assert!(
        v.store
            .tag_get_shared(enc, base_start + 1)
            .unwrap()
            .is_none()
    );
    assert!(
        v.store
            .tag_get_shared(enc, base_start + 2)
            .unwrap()
            .is_some()
    );
    assert!(
        v.store
            .tag_get_shared(enc, base_start + 3)
            .unwrap()
            .is_some()
    );
    assert!(
        v.store
            .tag_get_shared(enc, base_start + 4)
            .unwrap()
            .is_none()
    );
    assert!(
        v.store
            .tag_get_shared(enc, base_start + 5)
            .unwrap()
            .is_none()
    );

    // Remount, unlock, read full 6-block file, and verify fsck.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2500, 0)).unwrap();
    assert_clean(&mut v);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_clean(&mut v);
    let root = v.root().unwrap();
    let f = v.lookup(root, b"pre.bin").unwrap();
    let mut got = vec![0xffu8; BLOCK * 6];
    assert_eq!(v.read_at(f, 0, &mut got).unwrap(), BLOCK * 6);
    assert!(got[..BLOCK * 2].iter().all(|&b| b == 0));
    assert_eq!(&got[BLOCK * 2..BLOCK * 4], &mid_data[..]);
    assert!(got[BLOCK * 4..].iter().all(|&b| b == 0));
}

#[test]
fn data_compressed_long_symlink_and_large_xattr_roundtrip() {
    let mut v = vol_features(8192, 2048, WITH_INLINE | WITH_LZ4);
    // 1. Encrypted root WITHOUT CRYPT_FLAG_LZ4 refuses set_compression(true).
    let (enc_nolz4, key_nolz4) = create_enc_root(&mut v, b"no_lz4", 0xc6, 56);
    v.crypt_unlock(enc_nolz4, &key_nolz4).unwrap();
    v.select_subvol(enc_nolz4).unwrap();
    let r_no = v.root().unwrap();
    let f_no = v.create(r_no, b"f", 0o644).unwrap();
    assert_eq!(v.set_compression(f_no, true), Err(NxfsError::NotSupported));
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc_nolz4).unwrap();

    // 2. Encrypted root WITH CRYPT_FLAG_LZ4 supports LZ4, 3000-byte symlink, and 64 KiB xattr.
    let (enc, key) = create_enc_root_flags(&mut v, b"with_lz4", 0xc7, 57, CRYPT_FLAG_LZ4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();

    let fc = v.create(root, b"comp.bin", 0o644).unwrap();
    v.set_compression(fc, true).unwrap();
    let comp_plain = vec![b'K'; BLOCK * 8];
    assert_eq!(v.write_at(fc, 0, &comp_plain).unwrap(), comp_plain.len());
    let comp_ext = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(fc.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_ne!(comp_ext.compression, 0, "file must be LZ4 compressed");
    assert!(
        comp_ext.disk_len < 8,
        "compressible data must shrink on disk"
    );

    // 3000-byte symlink (> MAX_INLINE -> stored in encrypted data block).
    let sym_target: Vec<u8> = (0..3000u32)
        .map(|i| {
            if i.is_multiple_of(50) {
                b'/'
            } else {
                b'a' + (i % 26) as u8
            }
        })
        .collect();
    let sym = v.symlink(root, b"long_link", &sym_target).unwrap();
    let sym_ext = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(sym.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sym_ext.kind, EXT_REGULAR);
    assert_eq!(sym_ext.disk_len, 1);

    // 64 KiB extent-backed xattr.
    let xval: Vec<u8> = (0..65_536)
        .map(|i| ((i * 13) ^ (i >> 6) ^ 0x5a) as u8)
        .collect();
    v.set_xattr(fc, b"user.large64k", &xval, 0).unwrap();

    // Locate xattr physical run blocks and verify ciphertext differs from plaintext.
    let xitems = v
        .store
        .range(
            enc,
            Key::new(fc.ino, T_XATTR, 0),
            Key::new(fc.ino, T_XATTR + 1, 0),
            16,
        )
        .unwrap();
    assert_eq!(xitems.len(), 1);
    let (_, entries) = super::fs::decode_xattrs(&xitems[0].1).unwrap();
    let xattr_first_blk = match &entries[0].value {
        super::fs::XValue::Extent {
            len,
            generation,
            runs,
        } => {
            assert_eq!(*len as usize, xval.len());
            assert!(*generation >= 1);
            runs[0].0
        }
        other => panic!("expected a value in extents, got {other:?}"),
    };

    let mut raw = [0u8; BLOCK];
    v.store
        .dev
        .read_block(comp_ext.disk_start, &mut raw)
        .unwrap();
    assert!(!raw.windows(64).any(|w| w == &[b'K'; 64][..]));
    v.store
        .dev
        .read_block(sym_ext.disk_start, &mut raw)
        .unwrap();
    assert!(!raw.windows(64).any(|w| w == &sym_target[..64]));
    v.store.dev.read_block(xattr_first_blk, &mut raw).unwrap();
    assert_ne!(&raw[..], &xval[..BLOCK]);

    // Remount, unlock, verify all three read back identically + fsck clean.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2500, 0)).unwrap();
    assert_clean(&mut v);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_clean(&mut v);

    let root = v.root().unwrap();
    let fc = v.lookup(root, b"comp.bin").unwrap();
    let sym = v.lookup(root, b"long_link").unwrap();
    let mut got_comp = vec![0u8; comp_plain.len()];
    assert_eq!(v.read_at(fc, 0, &mut got_comp).unwrap(), comp_plain.len());
    assert_eq!(got_comp, comp_plain);
    assert_eq!(v.readlink(sym).unwrap(), sym_target);
    assert_eq!(v.get_xattr(fc, b"user.large64k").unwrap(), xval);

    // Mutate one xattr data block + patch its CSUM_TREE CRC in place -> get_xattr & fsck fail Corrupted.
    v.store.dev.read_block(xattr_first_blk, &mut raw).unwrap();
    raw[100] ^= 0x80;
    v.store.dev.write_block(xattr_first_blk, &raw).unwrap();
    v.store.begin().unwrap();
    v.csum_insert(xattr_first_blk, &[crc32c(&raw)]).unwrap();
    v.store.commit((2600, 0)).unwrap();

    assert_eq!(v.get_xattr(fc, b"user.large64k"), Err(NxfsError::Corrupted));
    assert!(
        !v.check().ok(),
        "unlocked fsck must detect tampered xattr block with valid CRC"
    );
}

#[test]
fn nonce_rejects_address_or_generation_at_2_pow_48() {
    // 1. The nonce of a data block (that of a node: `closed_node_tests`).
    assert_eq!(data_nonce(1u64 << 48, 1), Err(NxfsError::Invalid));
    assert_eq!(data_nonce(FIRST_DATA_BLOCK, 0), Err(NxfsError::Invalid));
    assert_eq!(
        data_nonce(FIRST_DATA_BLOCK, 1u64 << 48),
        Err(NxfsError::Invalid)
    );

    // 2. seal_data_block / open_data_block reject out-of-range addr/gen and zeroize buffer.
    let dk = derive_data_key(&test_master(0xc9), CIPHER_AES_256_GCM_SIV).unwrap();
    let mut buf = [0xab; BLOCK];
    assert_eq!(
        seal_data_block(&dk, &UUID, FIRST_SUBVOL + 1, 1u64 << 48, 1, &mut buf),
        Err(NxfsError::Invalid)
    );
    assert_eq!(buf, [0u8; BLOCK]);
    buf.fill(0xcd);
    assert_eq!(
        open_data_block(
            &dk,
            &UUID,
            FIRST_SUBVOL + 1,
            FIRST_DATA_BLOCK,
            1u64 << 48,
            &[1u8; TAG_LEN],
            &mut buf,
        ),
        Err(NxfsError::Corrupted)
    );
    assert_eq!(buf, [0u8; BLOCK]);

    // 3. Store::begin returns GenerationLimit (never NoSpace) at 2^48.
    let mut v = vol_inline(4096, 1024);
    let (_enc, _key) = create_enc_root(&mut v, b"gen_2_48", 0xca, 60);
    v.store.committed.generation = MAX_GENERATION;
    assert_eq!(v.store.begin(), Err(NxfsError::GenerationLimit));
}

#[test]
fn tamper_replay_older_data_block_same_address_and_generation() {
    let mut v = Volume::format_features(
        CrashDisk::new(4096),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_INLINE,
    )
    .unwrap();
    let (enc, key) = create_enc_root(&mut v, b"data_replay", 0xcc, 61);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"target.bin", 0o644).unwrap();
    // Preallocate a 2-block extent so two divergent branches convert the EXACT
    // same physical block B at the EXACT same generation G.
    v.fallocate(f, 0, 0, (BLOCK * 2) as u64).unwrap();
    let pre = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let target_blk = pre.disk_start;
    let base_img = v.store.dev.image();
    let base_gen = v.store.generation();

    // Branch A: convert block 0 at (target_blk, base_gen + 1) with payload A.
    let (raw_a, tag_a, gen_a) = {
        let mut va =
            Volume::mount(CrashDisk::from_image(base_img.clone()), false, (2000, 0)).unwrap();
        va.crypt_unlock(enc, &key).unwrap();
        va.select_subvol(enc).unwrap();
        let root = va.root().unwrap();
        let fa = va.lookup(root, b"target.bin").unwrap();
        va.write_at(fa, 0, &[0xAAu8; BLOCK]).unwrap();
        let g = va.store.generation();
        assert_eq!(g, base_gen + 1);
        let mut raw = [0u8; BLOCK];
        va.store.dev.read_block(target_blk, &mut raw).unwrap();
        let tag = va.store.tag_get_shared(enc, target_blk).unwrap().unwrap();
        (raw, tag, g)
    };

    // Branch B: convert the SAME block 0 at the SAME (target_blk, base_gen + 1) with payload B.
    let mut vb = Volume::mount(CrashDisk::from_image(base_img), false, (2000, 0)).unwrap();
    vb.crypt_unlock(enc, &key).unwrap();
    vb.select_subvol(enc).unwrap();
    let root = vb.root().unwrap();
    let fb = vb.lookup(root, b"target.bin").unwrap();
    vb.write_at(fb, 0, &[0xBBu8; BLOCK]).unwrap();
    assert_eq!(vb.store.generation(), gen_a);
    let tag_b = vb.store.tag_get_shared(enc, target_blk).unwrap().unwrap();
    assert_ne!(tag_a, tag_b);

    // Prove raw_a is valid AEAD ciphertext at (target_blk, gen_a) under Branch A's tag,
    // and fails under Branch B's pinned tag.
    let dk = derive_data_key(&test_master(0xcc), CIPHER_AES_256_GCM_SIV).unwrap();
    let mut probe = raw_a;
    assert!(open_data_block(&dk, &UUID, enc, target_blk, gen_a, &tag_a, &mut probe).is_ok());
    assert_eq!(probe, [0xAAu8; BLOCK]);
    let mut probe2 = raw_a;
    assert_eq!(
        open_data_block(&dk, &UUID, enc, target_blk, gen_a, &tag_b, &mut probe2),
        Err(NxfsError::Corrupted)
    );

    // Replay Branch A's block into Branch B AND update CSUM_TREE to match CRC32C(raw_a).
    vb.select_subvol(FIRST_SUBVOL).unwrap();
    vb.crypt_lock(enc).unwrap();
    vb.store.dev.write_block(target_blk, &raw_a).unwrap();
    vb.store.begin().unwrap();
    vb.csum_insert(target_blk, &[crc32c(&raw_a)]).unwrap();
    vb.store.commit((2500, 0)).unwrap();

    let mut vt = Volume::mount(
        CrashDisk::from_image(vb.store.dev.image()),
        false,
        (3000, 0),
    )
    .unwrap();
    // Locked CRC passes.
    assert_clean(&mut vt);
    // Unlocked read and fsck MUST reject the replayed block because tag tree pins tag_b.
    vt.crypt_unlock(enc, &key).unwrap();
    vt.select_subvol(enc).unwrap();
    let root = vt.root().unwrap();
    let ft = vt.lookup(root, b"target.bin").unwrap();
    let mut out = [0u8; BLOCK];
    assert_eq!(vt.read_at(ft, 0, &mut out), Err(NxfsError::Corrupted));
    assert!(!vt.check().ok());
}

#[test]
fn tamper_swap_fs_node_and_tag_tree_node() {
    let mut v = vol_inline(4096, 1024);
    let (enc, key) = create_enc_root(&mut v, b"swap_tag_fs", 0xcd, 62);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"d.bin", 0o644).unwrap();
    v.write_at(f, 0, &[0x44u8; BLOCK * 2]).unwrap();
    v.sync().unwrap();

    let sv = v.subvol_item(enc).unwrap();
    let tag_ptr = v.store.tag_tree_root(enc).unwrap().unwrap();
    let mut raw_fs = [0u8; BLOCK];
    let mut raw_tag = [0u8; BLOCK];
    v.store.dev.read_block(sv.root.block, &mut raw_fs).unwrap();
    v.store.dev.read_block(tag_ptr.block, &mut raw_tag).unwrap();
    assert_eq!(raw_fs[49] & NODE_OF_TAGS, 0);
    assert_ne!(raw_tag[49] & NODE_OF_TAGS, 0);

    // 1. Neither is opened as the other.
    let nk = node_key(0xcd);
    for (raw, ptr, sort) in [
        (&raw_fs, sv.root, TreeSort::Encrypted),
        (&raw_tag, tag_ptr, TreeSort::Tags),
    ] {
        for as_sort in [TreeSort::Encrypted, TreeSort::Tags] {
            let ask = Expect::root(enc, ptr).of(as_sort);
            assert_eq!(opened(&nk, raw, &ask).is_ok(), as_sort == sort);
        }
    }

    // 2. Live volume: flip NODE_OF_TAGS in the tag-tree root header (+ recompute CRC)
    //    -> unlocked data read and fsck fail with Corrupted.
    let mut flipped = raw_tag;
    flipped[49] ^= NODE_OF_TAGS;
    let crc = crc32c(&flipped[8..BLOCK]);
    put_u32(&mut flipped, 4, crc);
    let mut dev = v.unmount().unwrap();
    dev.write_block(tag_ptr.block, &flipped).unwrap();

    let mut vt = Volume::mount(dev, false, (2500, 0)).unwrap();
    vt.crypt_unlock(enc, &key).unwrap();
    vt.select_subvol(enc).unwrap();
    let root = vt.root().unwrap();
    let ft = vt.lookup(root, b"d.bin").unwrap();
    let mut out = [0u8; BLOCK];
    assert_eq!(vt.read_at(ft, 0, &mut out), Err(NxfsError::Corrupted));
    assert!(!vt.check().ok());

    // 3. Swap FS root block bytes into the tag-tree root block (+ update addr/crc) -> Corrupted.
    let mut dev2 = vt.unmount().unwrap();
    let mut swapped = raw_fs;
    put_u64(&mut swapped, 24, tag_ptr.block);
    put_u64(&mut swapped, 40, tag_ptr.generation);
    swapped[OPEN_HEAD..OPEN_HEAD + TAG_LEN].copy_from_slice(&tag_ptr.tag);
    let crc2 = crc32c(&swapped[8..BLOCK]);
    put_u32(&mut swapped, 4, crc2);
    dev2.write_block(tag_ptr.block, &swapped).unwrap();

    let mut vt2 = Volume::mount(dev2, false, (2600, 0)).unwrap();
    vt2.crypt_unlock(enc, &key).unwrap();
    vt2.select_subvol(enc).unwrap();
    let root = vt2.root().unwrap();
    let ft2 = vt2.lookup(root, b"d.bin").unwrap();
    assert_eq!(vt2.read_at(ft2, 0, &mut out), Err(NxfsError::Corrupted));
    assert!(!vt2.check().ok());
}

#[test]
fn large_extent_tag_tree_split_and_punch() {
    let mut v = vol_inline(8192, 2048);
    let (enc, key) = create_enc_root(&mut v, b"big_punch", 0xce, 63);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let baseline_used = v.store.committed.total_used_blocks;

    let root = v.root().unwrap();
    let f = v.create(root, b"two_mib.bin", 0o644).unwrap();
    // Write a 2 MiB (512-block) file (8 windows of 64 tags).
    const TOTAL_BLKS: usize = 512;
    let mut expected = vec![0u8; TOTAL_BLKS * BLOCK];
    for blk in 0..TOTAL_BLKS {
        let fill = ((blk * 29 + 7) & 0xff) as u8;
        expected[blk * BLOCK..(blk + 1) * BLOCK].fill(fill);
        expected[blk * BLOCK] = (blk & 0xff) as u8;
        expected[blk * BLOCK + 1] = ((blk >> 8) & 0xff) as u8;
    }
    assert_eq!(v.write_at(f, 0, &expected).unwrap(), expected.len());

    // Verify tag tree contains 512 tags across >= 8 T_CRYPT_TAG items.
    let tt = tag_tree_id(enc);
    let items_before = v.store.range(tt, Key::MIN, Key::MAX, usize::MAX).unwrap();
    let tags_before: usize = items_before
        .iter()
        .map(|(_, val)| (val.len() - 8) / TAG_LEN)
        .sum();
    assert_eq!(tags_before, TOTAL_BLKS);
    assert!(items_before.len() >= 8);
    assert_clean(&mut v);

    // Punch a hole in the middle across borders of windows: blocks 100..260 (160 blocks).
    let hole_start = 100usize;
    let hole_len = 160usize;
    v.fallocate(
        f,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        (hole_start * BLOCK) as u64,
        (hole_len * BLOCK) as u64,
    )
    .unwrap();
    expected[hole_start * BLOCK..(hole_start + hole_len) * BLOCK].fill(0);

    // Tag count drops by exactly 160 blocks .
    let items_after = v.store.range(tt, Key::MIN, Key::MAX, usize::MAX).unwrap();
    let tags_after: usize = items_after
        .iter()
        .map(|(_, val)| (val.len() - 8) / TAG_LEN)
        .sum();
    assert_eq!(tags_after, TOTAL_BLKS - hole_len);

    // Remount, unlock, verify full 2 MiB read + fsck clean.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2500, 0)).unwrap();
    assert_clean(&mut v);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_clean(&mut v);

    let root = v.root().unwrap();
    let f = v.lookup(root, b"two_mib.bin").unwrap();
    let mut got = vec![0xffu8; expected.len()];
    assert_eq!(v.read_at(f, 0, &mut got).unwrap(), expected.len());
    assert_eq!(got, expected);

    // Unlink file: all 352 remaining tags are freed cleanly, no leaks.
    v.unlink(root, b"two_mib.bin").unwrap();
    let items_final = v.store.range(tt, Key::MIN, Key::MAX, usize::MAX).unwrap();
    assert!(
        items_final.is_empty(),
        "expected empty tag tree after unlinking only file, left {}",
        items_final.len()
    );
    assert_clean(&mut v);
    // Only the empty tag-tree leaf (1 block) remains above baseline.
    assert!(
        v.store.committed.total_used_blocks <= baseline_used + 4,
        "possible leak: baseline={baseline_used}, now={}",
        v.store.committed.total_used_blocks
    );
}

#[test]
fn pool_scrub_and_rebuild_work_locked() {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let (enc, key) = create_enc_root(&mut v, b"pool_enc", 0xcf, 64);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"mirror.bin", 0o644).unwrap();
    let payload: Vec<u8> = (0..BLOCK * 8)
        .map(|i| ((i * 17) ^ (i >> 5) ^ 0x33) as u8)
        .collect();
    assert_eq!(v.write_at(f, 0, &payload).unwrap(), payload.len());
    v.sync().unwrap();

    // Locate an encrypted data block, the encrypted FS root node, and the encrypted tag-tree root node.
    let ext = FileExtent::decode(
        &v.store
            .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let data_blk = ext.disk_start;
    let fs_node = v.subvol_item(enc).unwrap().root.block;
    let tag_node = v.store.tag_tree_root(enc).unwrap().unwrap().block;

    let pd0 = v.store.dev.place_on(0, data_blk).unwrap();
    let pf0 = v.store.dev.place_on(0, fs_node).unwrap();
    let pt0 = v.store.dev.place_on(0, tag_node).unwrap();

    // 1. Corrupt 1 mirror copy of each (bit-rot breaking CRC32C) and scrub while LOCKED.
    let mut members = closed(v);
    for p in [pd0, pf0, pt0] {
        let m0 = &mut members[0];
        let mut blk = [0u8; BLOCK];
        m0.read_block(p, &mut blk).unwrap();
        blk[200] ^= 0x5a;
        m0.write_block(p, &blk).unwrap();
    }
    let mut v = mount(members, false);
    assert!(!v.crypt_is_unlocked(enc));
    assert_eq!(bad_copies(&mut v).len(), 3);
    let scrub = v.scrub().unwrap();
    assert!(
        scrub.bad >= 3 && scrub.healed == scrub.bad && scrub.unrecoverable == 0,
        "locked scrub must heal encrypted data + FS node + tag-tree node: {scrub:?}"
    );
    let scrub2 = v.scrub().unwrap();
    assert_eq!((scrub2.bad, scrub2.healed, scrub2.unrecoverable), (0, 0, 0));
    assert!(bad_copies(&mut v).is_empty());
    assert_clean(&mut v);

    // Unlock and verify every byte reads cleanly.
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"mirror.bin").unwrap();
    let mut got = vec![0u8; payload.len()];
    assert_eq!(v.read_at(f, 0, &mut got).unwrap(), payload.len());
    assert_eq!(got, payload);
    assert_clean(&mut v);

    // 2. Mirror copy-0 forgery with VALID CRC32C but INVALID GCM-SIV:
    //    unlocked read must try copy 1 and succeed (never returning unauth bytes).
    let mut members = closed(v);
    {
        let m0 = &mut members[0];
        let mut orig = [0u8; BLOCK];
        m0.read_block(pd0, &mut orig).unwrap();
        let forged = forge_same_crc(&orig);
        m0.write_block(pd0, &forged).unwrap();
    }
    let mut v = mount(members, false);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"mirror.bin").unwrap();
    let mut got2 = vec![0u8; payload.len()];
    assert_eq!(v.read_at(f, 0, &mut got2).unwrap(), payload.len());
    assert_eq!(got2, payload);
    assert!(
        v.store.corrected_reads() >= 1,
        "unlocked read must fall back to mirror copy 1 when copy 0 passes CRC but fails GCM-SIV"
    );

    // 3. Locked rebuild of member 0 (which held the forged copy) after it has lost
    //    everything but its labels: rebuilds all encrypted data + encrypted FS/tag nodes
    //    from healthy member 1 without the key.
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(enc).unwrap();
    assert!(!v.crypt_is_unlocked(enc));
    let mut members = closed(v);
    members[0] = emptied(&members[0]);
    let mut v = mount(members, false);
    assert!(!v.crypt_is_unlocked(enc));
    assert_eq!(states(&v), [MemberState::Rebuilding, MemberState::Online]);
    assert_eq!(rebuild(&mut v).lost, 0);
    assert!(all_online(&v));
    sound(&mut v, "rebuilt");

    // Drop member 1 so ONLY the freshly rebuilt member 0 remains; mount RO,
    // unlock, and verify every encrypted byte and fsck pass.
    let mut members = closed(v);
    members.remove(1);
    let mut v_m0 = mount(members, true);
    assert_clean(&mut v_m0);
    v_m0.crypt_unlock(enc, &key).unwrap();
    v_m0.select_subvol(enc).unwrap();
    let root = v_m0.root().unwrap();
    let f = v_m0.lookup(root, b"mirror.bin").unwrap();
    let mut got3 = vec![0u8; payload.len()];
    assert_eq!(v_m0.read_at(f, 0, &mut got3).unwrap(), payload.len());
    assert_eq!(got3, payload);
    assert_clean(&mut v_m0);
}

#[test]
fn locked_delete_frees_data_and_tag_tree_without_leaks() {
    let mut v = vol_inline(8192, 2048);
    let baseline_used = v.store.committed.total_used_blocks;

    let (enc, key) = create_enc_root(&mut v, b"del_leak", 0xd1, 65);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();

    // Populate many files (multi-block data -> multi-node tag tree, large xattrs, long symlinks).
    for i in 0..24usize {
        let f = v
            .create(root, format!("file_{i:02}.bin").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &vec![(i as u8) ^ 0x55; BLOCK * 12])
            .unwrap();
        if i.is_multiple_of(6) {
            v.set_xattr(f, b"user.big", &vec![i as u8; 10_000], 0)
                .unwrap();
        }
    }
    v.symlink(root, b"long_s", &[b'x'; 3000]).unwrap();
    v.sync().unwrap();

    // Confirm tag tree grew multi-level (so multiple tag-tree EXT_META nodes exist).
    let tag_ptr = v.store.tag_tree_root(enc).unwrap().unwrap();
    assert_ne!(tag_ptr.block, 0);
    let used_while_populated = v.store.committed.total_used_blocks;
    assert!(used_while_populated > baseline_used + 280);

    // Remount LOCKED and delete the encrypted root without ever unlocking it.
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2500, 0)).unwrap();
    assert!(!v.crypt_is_unlocked(enc));
    v.delete_subvol(enc).unwrap();
    assert!(
        v.store
            .get(ROOT_TREE, &Key::new(enc, T_SUBVOL, 0))
            .unwrap()
            .is_none()
    );
    assert_clean(&mut v);

    // All data extents, FS encrypted nodes, AND tag-tree encrypted nodes must be freed.
    let used_after = v.store.committed.total_used_blocks;
    assert_eq!(
        used_after, baseline_used,
        "locked delete leaked blocks (baseline={baseline_used}, after={used_after})"
    );
    assert!(v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));
}

#[test]
fn fsck_locked_and_unlocked_data_and_tag_tree_checks() {
    let setup = || -> (Volume<MemoryDisk>, u64, SlotKey, u64, u64) {
        let mut v = vol_inline(4096, 1024);
        let (enc, key) = create_enc_root(&mut v, b"fsck_dt", 0xd2, 66);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f.bin", 0o644).unwrap();
        v.write_at(f, 0, &[0x61u8; BLOCK * 2]).unwrap();
        v.fallocate(f, 0, (BLOCK * 2) as u64, BLOCK as u64).unwrap();
        let e0 = FileExtent::decode(
            &v.store
                .get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let ep = FileExtent::decode(
            &v.store
                .get(enc, &Key::new(f.ino, T_EXTENT_DATA, (BLOCK * 2) as u64))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        v.sync().unwrap();
        (v, enc, key, e0.disk_start, ep.disk_start)
    };

    // 1. Locked fsck catches CRC32C corruption on encrypted ciphertext block.
    {
        let (mut v, enc, _key, data_blk, _) = setup();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        v.crypt_lock(enc).unwrap();
        let mut raw = [0u8; BLOCK];
        v.store.dev.read_block(data_blk, &mut raw).unwrap();
        raw[17] ^= 1;
        v.store.dev.write_block(data_blk, &raw).unwrap();
        let r = v.check();
        assert!(
            !r.ok(),
            "locked fsck must catch CRC32C mismatch on encrypted data block"
        );
    }

    // 2. Unlocked fsck catches missing tag for a mapped written block.
    {
        let (mut v, enc, _key, data_blk, _) = setup();
        v.store.begin().unwrap();
        v.store.tag_remove_range(enc, data_blk, 1).unwrap();
        v.store.commit((2100, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok(), "unlocked fsck must catch missing data tag");
    }

    // 3. Unlocked fsck catches an orphan tag (no mapped written block).
    {
        let (mut v, enc, _key, data_blk, _) = setup();
        v.store.begin().unwrap();
        v.store
            .tag_insert(enc, data_blk + 500, &[[0x99u8; TAG_LEN]])
            .unwrap();
        v.store.commit((2100, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok(), "unlocked fsck must catch orphan tag");
    }

    // 4. Unlocked fsck catches a stray tag on an unwritten EXT_PREALLOC block.
    {
        let (mut v, enc, _key, _, pre_blk) = setup();
        v.store.begin().unwrap();
        v.store
            .tag_insert(enc, pre_blk, &[[0x77u8; TAG_LEN]])
            .unwrap();
        v.store.commit((2100, 0)).unwrap();
        let r = v.check();
        assert!(
            !r.ok(),
            "unlocked fsck must catch stray tag on preallocated block"
        );
    }

    // 5. Unlocked fsck catches a tag of zeros.
    {
        let (mut v, enc, _key, data_blk, _) = setup();
        v.store.begin().unwrap();
        v.store.tag_insert(enc, data_blk, &[[0; TAG_LEN]]).unwrap();
        v.store.commit((2100, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok(), "unlocked fsck must catch all-zero data tag");
    }
}

#[test]
fn nospace_during_encrypted_data_write_aborts_cleanly() {
    let mut v = vol_inline(1024, 512);
    let (enc, key) = create_enc_root(&mut v, b"nospace_data", 0xd3, 67);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();

    // Write a baseline file and verify it persists intact across the NoSpace failure.
    let base = v.create(root, b"keep.bin", 0o644).unwrap();
    let base_data: Vec<u8> = (0..BLOCK * 4).map(|i| (i * 11) as u8).collect();
    assert_eq!(v.write_at(base, 0, &base_data).unwrap(), base_data.len());

    // Fill the volume nearly to capacity with encrypted data chunks.
    let filler = v.create(root, b"fill.bin", 0o644).unwrap();
    let chunk = vec![0x7au8; BLOCK * 16];
    let mut off = 0u64;
    let mut hit_nospace = false;
    while off < (1024 * BLOCK) as u64 {
        match v.write_at(filler, off, &chunk) {
            Ok(n) => off += n as u64,
            Err(NxfsError::NoSpace) => {
                hit_nospace = true;
                break;
            }
            Err(e) => panic!("unexpected error while filling: {e:?}"),
        }
    }
    assert!(hit_nospace, "nearly full volume must return NoSpace");

    // Attempt one more multi-block encrypted write on a fresh file -> NoSpace,
    // cleanly aborted without corrupting prior state or leaking blocks/tags.
    let snap_before = snapshot_tree(&mut v);
    let extra_res = v
        .create(root, b"extra.bin", 0o644)
        .and_then(|ef| v.write_at(ef, 0, &[0x99u8; BLOCK * 32]).map(|_| ()));
    assert_eq!(extra_res, Err(NxfsError::NoSpace));

    // Verify keep.bin is byte-identical, volume remounts & unlocks cleanly, and fsck passes.
    let mut got_base = vec![0u8; base_data.len()];
    assert_eq!(v.read_at(base, 0, &mut got_base).unwrap(), base_data.len());
    assert_eq!(got_base, base_data);
    assert_clean(&mut v);

    let mut v = Volume::mount(v.unmount().unwrap(), false, (3000, 0)).unwrap();
    assert_clean(&mut v);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_clean(&mut v);
    let snap_after = snapshot_tree(&mut v);
    assert_eq!(
        snap_after.get(&b"/keep.bin"[..]),
        snap_before.get(&b"/keep.bin"[..])
    );
    assert_eq!(
        snap_after.get(&b"/fill.bin"[..]),
        snap_before.get(&b"/fill.bin"[..])
    );
}

// ----------------------------------------------------------------------
// Step 4b: keyed back-references and marks of unfinished work
// ----------------------------------------------------------------------

/// What the plain subvolume item says about marks inside.
pub(super) fn has_work(v: &mut Volume<MemoryDisk>, sv: u64) -> bool {
    v.subvol_item(sv).unwrap().flags & SUBVOL_WORK != 0
}

/// Back-references of every data extent of `sv`.
pub(super) fn data_refs<D: BlockDevice>(v: &mut Volume<D>, sv: u64) -> Vec<(u64, u64, BackRef)> {
    v.store
        .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
        .unwrap()
        .iter()
        .filter(|(k, _)| k.ty == T_EXTENT)
        .map(|(k, val)| (k.objectid, k.offset, ExtentItem::decode(k, val).unwrap()))
        .filter(|(_, _, e)| e.backref.data_subvol() == Some(sv))
        .map(|(s, l, e)| (s, l, e.backref))
        .collect()
}

fn read_all(v: &mut Volume<MemoryDisk>, f: super::fs::InodeRef, n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), n);
    b
}

/// An unlocked encrypted root, selected.
pub(super) fn enc_vol(seed: u8) -> (Volume<MemoryDisk>, u64, SlotKey) {
    let mut v = vol_inline(16_384, 4096);
    let (enc, key) = create_enc_root(&mut v, b"m4", seed, 40);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    (v, enc, key)
}

/// The field for one mark of unfinished work stands inside an encrypted
/// subvolume, not in its item, which everybody can read.
#[test]
fn the_mark_in_the_field_is_inside() {
    let (mut v, enc, key) = enc_vol(0xb7);
    let root = v.root().unwrap();
    v.reclaim_items_per_txn = 4;
    v.reclaim_on_request = true;
    let f = v.create(root, b"gone", 0o644).unwrap();
    for i in 0..24u64 {
        v.write_at(f, i * 3 * BLOCK as u64, &[i as u8; BLOCK])
            .unwrap();
    }
    v.unlink(root, b"gone").unwrap();
    v.store.begin().unwrap();
    assert_eq!(v.store.mark_clear(enc, f.ino), Ok(true));
    assert_eq!(v.store.mark_set_in_field(enc, f.ino), Ok(true));
    v.store.commit((3000, 0)).unwrap();
    assert_eq!(v.store.marks(enc), [f.ino]);
    assert!(has_work(&mut v, enc));
    assert_eq!(v.subvol_item(enc).unwrap().pending_ino, 0);
    assert_clean(&mut v);

    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.into_dev(), false, (5000, 0), &opts).unwrap();
    // Closed: the work waits.
    let _ = v.reclaim(1000);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    assert_eq!(v.store.marks(enc), [f.ino]);
    while v.reclaim(1).unwrap() > 0 || v.reclaim_pending().unwrap() {}
    assert!(v.store.marks(enc).is_empty());
    assert_eq!(v.store.pending_ino(enc), Ok(0));
    assert!(!has_work(&mut v, enc));
    assert!(data_refs(&mut v, enc).is_empty());
    assert_clean(&mut v);
}

#[test]
fn backref_hides_plain_ino_and_offset_on_disk() {
    let (mut v, enc, _key) = enc_vol(0xb1);
    let root = v.root().unwrap();
    v.reclaim_items_per_txn = 4;
    v.reclaim_on_request = true;
    // Separate extents at known offsets, a preallocated one, an xattr value.
    let f = v.create(root, b"big", 0o644).unwrap();
    for i in 0..24u64 {
        v.write_at(f, i * 3 * BLOCK as u64, &[i as u8; BLOCK])
            .unwrap();
    }
    v.fallocate(f, 0, 100 * BLOCK as u64, 4 * BLOCK as u64)
        .unwrap();
    v.set_xattr(f, b"user.x", &[9u8; 9000], 0).unwrap();
    let g = v.create(root, b"gone", 0o644).unwrap();
    v.write_at(g, 0, &[7u8; 3 * BLOCK]).unwrap();
    v.open(g).unwrap();
    v.unlink(root, b"gone").unwrap();
    // More extents than one transaction frees: leaves a truncate marker.
    v.truncate(f, BLOCK as u64).unwrap();

    let refs = data_refs(&mut v, enc);
    assert!(refs.len() > 5);
    for (s, _, b) in &refs {
        assert_eq!(*b, BackRef::Encrypted { subvol: enc }, "extent {s}");
    }
    // Nothing but the owner stands in the open.
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    for (k, val) in items.unwrap() {
        if k.ty == T_EXTENT && refs.iter().any(|r| r.0 == k.objectid) {
            assert_eq!(val[40..], [0; 16], "{k:?}");
        }
    }
    assert_eq!(v.store.marks(enc), [f.ino, g.ino]);
    assert!(has_work(&mut v, enc));
    assert_clean(&mut v);
    // Both are finished later, and every block comes back.
    v.release(g).unwrap();
    while v.reclaim(1).unwrap() > 0 || v.reclaim_pending().unwrap() {}
    assert!(v.store.marks(enc).is_empty());
    assert!(!has_work(&mut v, enc));
    // One file block and the 9,000-byte xattr value are left.
    let left: u64 = data_refs(&mut v, enc).iter().map(|r| r.1).sum();
    assert_eq!(left, 1 + 3);
    assert_clean(&mut v);
}

#[test]
fn closed_orphans_go_one_by_one_and_after_unlocking() {
    let (mut v, enc, key) = enc_vol(0xb2);
    let root = v.root().unwrap();
    let mut open = Vec::new();
    for i in 0..6 {
        let name = format!("f{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i as u8; 2 * BLOCK]).unwrap();
        v.open(f).unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
        open.push(f);
    }
    assert_eq!(v.store.marks(enc).len(), 6);
    assert_clean(&mut v);
    // Closing one in the middle reclaims it and only it.
    v.release(open.remove(2)).unwrap();
    v.release(open.remove(0)).unwrap();
    let left = v.store.marks(enc);
    assert_eq!(left, open.iter().map(|f| f.ino).collect::<Vec<_>>());
    for f in &open {
        assert_eq!(read_all(&mut v, *f, 1).len(), 1, "open orphan readable");
    }
    // A crash with the files open: the rest is reclaimed after unlocking.
    for f in &open {
        v.forget_handle(f.ino);
    }
    v.crypt_lock(enc).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
    assert!(has_work(&mut v, enc));
    v.crypt_unlock(enc, &key).unwrap();
    while v.reclaim(1).unwrap() > 0 {}
    assert!(v.store.marks(enc).is_empty());
    assert!(data_refs(&mut v, enc).is_empty());
    assert_clean(&mut v);
}

#[test]
fn a_split_extent_keeps_its_owner() {
    let (mut v, enc, _key) = enc_vol(0xb3);
    let root = v.root().unwrap();
    let f = v.create(root, b"split", 0o644).unwrap();
    v.write_at(f, 0, &vec![1u8; 9 * BLOCK]).unwrap();
    let before = data_refs(&mut v, enc);
    assert_eq!((before.len(), before[0].1), (1, 9));
    v.write_at(f, 4 * BLOCK as u64, &[2u8; BLOCK]).unwrap();
    let after = data_refs(&mut v, enc);
    assert!(after.len() >= 2, "{after:?}");
    assert!(after.iter().all(|r| r.2 == before[0].2));
    let mut want = vec![1u8; 9 * BLOCK];
    want[4 * BLOCK..5 * BLOCK].fill(2);
    assert_eq!(read_all(&mut v, f, 9 * BLOCK), want);
    assert_clean(&mut v);
}

#[test]
fn many_open_orphans_reclaimed_in_small_steps() {
    for batched in [false, true] {
        let (mut v, enc, key) = enc_vol(0xb4);
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 4000,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let used = |v: &mut Volume<MemoryDisk>| data_refs(v, enc).len();
        let mut fs = Vec::new();
        for i in 0..150 {
            let name = format!("o{i}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[i as u8; BLOCK]).unwrap();
            v.open(f).unwrap();
            v.unlink(root, name.as_bytes()).unwrap();
            fs.push(f);
        }
        v.sync().unwrap();
        assert_eq!(used(&mut v), 150);
        // Every third file closes normally, the others are lost by a crash.
        for (i, f) in fs.iter().enumerate() {
            if i % 3 == 0 {
                v.release(*f).unwrap();
            }
        }
        v.sync().unwrap();
        while v.reclaim(3).unwrap() > 0 {}
        assert_eq!(used(&mut v), 100, "open orphans stay");
        assert_clean(&mut v);
        for f in &fs {
            v.forget_handle(f.ino);
        }
        v.crypt_lock(enc).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        let mut v = Volume::mount(v.unmount().unwrap(), false, (2000, 0)).unwrap();
        assert_eq!(used(&mut v), 100, "locked: nothing reclaimed");
        v.crypt_unlock(enc, &key).unwrap();
        let mut steps = 0;
        while v.reclaim(1).unwrap() > 0 {
            steps += 1;
        }
        assert!(steps > 1 && steps < 60, "packed, bounded steps: {steps}");
        assert_eq!(used(&mut v), 0);
        assert!(!v.reclaim_pending().unwrap());
        assert_clean(&mut v);
    }
}

#[test]
fn fsck_locked_and_unlocked_m4_checks() {
    // Damages one item of a volume that holds an orphan, then checks it both
    // unlocked and locked: `want` = (finding when unlocked, when locked).
    type Damage = fn(&mut Volume<MemoryDisk>, u64, u64);
    let cases: [(&str, Damage, (bool, bool)); 5] = [
        ("nothing", |_, _, _| {}, (false, false)),
        (
            "plain back-reference",
            |v, enc, ino| {
                let (s, l, _) = data_refs(v, enc)[0];
                let k = Key::new(s, T_EXTENT, l);
                let raw = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
                let mut e = ExtentItem::decode(&k, &raw).unwrap();
                e.backref = BackRef::Data {
                    subvol: enc,
                    ino,
                    offset: 0,
                };
                v.store.insert(EXTENT_TREE, k, &e.encode()).unwrap();
            },
            (true, true),
        ),
        (
            "mark of nothing",
            |v, enc, _| v.store.mark_set(enc, 300).unwrap(),
            (true, false),
        ),
        (
            "no mark",
            |v, enc, ino| assert!(v.store.mark_clear(enc, ino).unwrap()),
            (true, false),
        ),
        (
            "no flag",
            |v, enc, _| v.store.work_flag(enc, false).unwrap(),
            (true, false),
        ),
    ];
    for (what, damage, (unlocked, locked)) in cases {
        let (mut v, enc, _key) = enc_vol(0xb5);
        v.reclaim_on_request = true;
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[5u8; 2 * BLOCK]).unwrap();
        v.open(f).unwrap();
        v.unlink(root, b"f").unwrap();
        v.store.begin().unwrap();
        damage(&mut v, enc, f.ino);
        v.store.commit((3000, 0)).unwrap();
        let r = v.check();
        assert_eq!(!r.ok(), unlocked, "{what} unlocked: {:?}", r.problems);
        v.forget_handle(f.ino);
        v.crypt_lock(enc).unwrap();
        let r = v.check();
        assert_eq!(!r.ok(), locked, "{what} locked: {:?}", r.problems);
    }
}

#[test]
fn store_refuses_backrefs_of_the_wrong_kind() {
    let (mut v, enc, _key) = enc_vol(0xb6);
    v.store.begin().unwrap();
    let plain = |subvol| BackRef::Data {
        subvol,
        ino: 300,
        offset: 0,
    };
    let hashed = |subvol| BackRef::Encrypted { subvol };
    for bad in [plain(enc), hashed(FIRST_SUBVOL)] {
        assert_eq!(v.store.alloc_data(1, None, bad), Err(NxfsError::Invalid));
        assert_eq!(
            v.store.alloc_data_contig(1, None, bad),
            Err(NxfsError::Invalid)
        );
    }
    assert!(v.store.alloc_data(1, None, hashed(enc)).is_ok());
    assert!(v.store.alloc_data(1, None, plain(FIRST_SUBVOL)).is_ok());
    v.store.abort();
}

/// Raw change of a tree in its own commit, as an attacker would.
pub(super) fn tamper(v: &mut Volume<MemoryDisk>, f: impl FnOnce(&mut Volume<MemoryDisk>)) {
    v.store.begin().unwrap();
    f(v);
    v.store.commit((3000, 0)).unwrap();
}

#[test]
fn damaged_or_stray_marks_do_not_block_the_volume() {
    let (mut v, enc, _key) = enc_vol(0xc1);
    v.reclaim_on_request = true;
    let root = v.root().unwrap();
    let mut fs = Vec::new();
    for i in 0..20 {
        let name = format!("x{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i as u8; BLOCK]).unwrap();
        v.open(f).unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
        fs.push(f);
    }
    // Finish all but the last ten files.
    let old = v.store.marks(enc);
    for f in &fs[..10] {
        v.release(*f).unwrap();
    }
    v.reclaim(100).unwrap();
    assert_eq!(v.store.marks(enc), old[10..]);
    // Marks of the files that are gone, and one of the others is damaged.
    let bad = old[14];
    tamper(&mut v, |v| {
        for &ino in &old[..10] {
            v.store.mark_set(enc, ino).unwrap();
        }
        let k = Key::new(bad, T_INODE, 0);
        v.store.insert(enc, k, &[9; 20]).unwrap();
    });
    assert!(!v.check().ok());
    for f in &fs[10..] {
        v.forget_handle(f.ino);
    }
    v.reclaim_on_request = false;
    // Every sync works; all marks but the damaged one are finished.
    v.sync().unwrap();
    assert_eq!(v.store.marks(enc), [bad]);
    assert_eq!(data_refs(&mut v, enc).len(), 1);
    assert!(v.deferred_reclaim_errors > 0);
    // Nothing is left that reclamation could do; a caller must not wait for it.
    assert!(!v.reclaim_pending().unwrap());
    assert_eq!(v.damaged_pending(), 1);
    let f = v.create(root, b"after", 0o644).unwrap();
    v.write_at(f, 0, b"still works").unwrap();
    v.fsync(f).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let other = v.snapshot(b"other", false).unwrap();
    v.delete_subvol(other).unwrap();
    v.unmount().unwrap();
}

#[test]
fn reclaim_passes_over_one_damaged_file() {
    let (mut v, enc, _key) = enc_vol(0xc2);
    v.reclaim_on_request = true;
    let root = v.root().unwrap();
    let mut inos = Vec::new();
    for i in 0..12 {
        let name = format!("x{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i as u8; BLOCK]).unwrap();
        v.open(f).unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
        v.forget_handle(f.ino);
        inos.push(f.ino);
    }
    // One cannot be decoded: its reclamation fails, the others' must not.
    let k = Key::new(inos[5], T_INODE, 0);
    tamper(&mut v, |v| v.store.insert(enc, k, &[9; 20]).unwrap());
    assert_eq!(v.reclaim(100).unwrap(), 11);
    assert!(!v.reclaim_pending().unwrap());
    assert_eq!(v.damaged_pending(), 1);
    assert_eq!(v.store.marks(enc), [inos[5]]);
    assert_eq!(data_refs(&mut v, enc).len(), 1);
}

#[test]
fn fsck_compares_backref_owner_with_the_mapping_subvolume() {
    // Three data extents: of a plain file and of two encrypted roots.
    let mut v = vol_inline(16_384, 4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"plain", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 2 * BLOCK]).unwrap();
    let mut encs = Vec::new();
    for seed in [0xc3, 0xc4] {
        let (enc, key) = create_enc_root(&mut v, &[seed], seed, seed);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        let r = v.root().unwrap();
        let f = v.create(r, b"f", 0o644).unwrap();
        v.write_at(f, 0, &[2u8; 2 * BLOCK]).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        encs.push(enc);
    }
    assert_clean(&mut v);
    let base = v.store.dev.clone();
    let hashed = |subvol| BackRef::Encrypted { subvol };
    let plain = BackRef::Data {
        subvol: FIRST_SUBVOL,
        ino: 300,
        offset: 0,
    };
    for (what, sv, to) in [
        ("plain data named encrypted", FIRST_SUBVOL, hashed(encs[0])),
        ("encrypted data named plain", encs[0], plain),
        ("encrypted data of another root", encs[0], hashed(encs[1])),
    ] {
        let (s, l, _) = data_refs(&mut v, sv)[0];
        let k = Key::new(s, T_EXTENT, l);
        let raw = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
        tamper(&mut v, |v| {
            let mut e = ExtentItem::decode(&k, &raw).unwrap();
            e.backref = to;
            v.store.insert(EXTENT_TREE, k, &e.encode()).unwrap();
        });
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains("mapped by subvolume")),
            "{what}: {:?}",
            r.problems
        );
        tamper(&mut v, |v| v.store.insert(EXTENT_TREE, k, &raw).unwrap());
        assert_clean(&mut v);
    }
    // A locked root's back-reference on plain data is found as well.
    drop(v);
    let mut v = Volume::mount(base, false, (4000, 0)).unwrap();
    let (s, l, _) = data_refs(&mut v, FIRST_SUBVOL)[0];
    let k = Key::new(s, T_EXTENT, l);
    tamper(&mut v, |v| {
        let raw = v.store.get(EXTENT_TREE, &k).unwrap().unwrap();
        let mut e = ExtentItem::decode(&k, &raw).unwrap();
        e.backref = hashed(encs[0]);
        v.store.insert(EXTENT_TREE, k, &e.encode()).unwrap();
    });
    assert!(!v.check().ok());
}

#[test]
fn locked_root_never_gets_plain_backrefs_or_marks() {
    let (mut v, enc, _key) = enc_vol(0xc5);
    v.crypt_lock(enc).unwrap();
    v.store.begin().unwrap();
    v.store.select_for_read(enc);
    let b = v.store.data_backref(300, 0);
    assert_eq!(v.store.alloc_data(1, None, b), Err(NxfsError::Locked));
    assert_eq!(
        v.store.alloc_data_contig(1, None, b),
        Err(NxfsError::Locked)
    );
    assert_eq!(v.store.mark_set(enc, 300), Err(NxfsError::Locked));
    v.store.abort();
}

#[test]
fn a_cut_tail_never_brings_old_data_back() {
    type Grow = fn(&mut Volume<MemoryDisk>, super::fs::InodeRef) -> Result<(), NxfsError>;
    let grow: [(&str, Grow); 3] = [
        ("write", |v, f| {
            v.write_at(f, 50 * BLOCK as u64, b"x").map(|_| ())
        }),
        ("truncate", |v, f| v.truncate(f, 50 * BLOCK as u64)),
        ("fallocate", |v, f| {
            v.fallocate(f, 0, 40 * BLOCK as u64, 10 * BLOCK as u64)
        }),
    ];
    {
        for (what, grow) in grow {
            let (mut v, enc, _key) = enc_vol(0xc6);
            v.reclaim_items_per_txn = 4;
            v.reclaim_on_request = true;
            let root = v.root().unwrap();
            let f = v.create(root, b"t", 0o644).unwrap();
            for i in 0..45u64 {
                // Every second block, so each one is its own extent.
                v.write_at(f, i * 2 * BLOCK as u64, &[0xee; BLOCK]).unwrap();
            }
            v.truncate(f, BLOCK as u64).unwrap();
            assert_eq!(v.store.marks(enc), [f.ino]);
            {
                grow(&mut v, f).unwrap();
                let n = v.getattr(f).unwrap().size as usize;
                let b = read_all(&mut v, f, n);
                let old = b[BLOCK..].iter().filter(|&&x| x == 0xee).count();
                assert_eq!(old, 0, "{what}: old data is back");
                assert_clean(&mut v);
            }
        }
    }
}

/// A deletion that a crash cut off begins again where its item says, and an
/// item that says something impossible is reported.
#[test]
fn a_deletion_goes_on_at_its_cursor() {
    let (mut v, enc, _key) = enc_vol(0xc8);
    v.reclaim_on_request = true;
    let root = v.root().unwrap();
    for i in 0..30 {
        let f = v.create(root, format!("d{i}").as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i as u8; 2 * BLOCK]).unwrap();
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.reclaim_items_per_txn = 4;
    v.delete_subvol(enc).unwrap();
    let sv = v.subvol_item(enc).unwrap();
    assert_eq!(sv.cursor, Cursor::BEGIN);
    assert!(sv.root.is_none());
    v.reclaim(1).unwrap();
    let sv = v.subvol_item(enc).unwrap();
    assert!(sv.cursor.key.objectid > 0, "{:?}", sv.cursor);
    assert_eq!(sv.cursor.key.offset, 0);
    assert_clean(&mut v);
    let left = data_refs(&mut v, enc).len();
    assert!(left > 0);

    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.into_dev(), false, (2000, 0), &opts).unwrap();
    v.reclaim_items_per_txn = 4;
    v.reclaim(1).unwrap();
    let next = v.subvol_item(enc).unwrap().cursor;
    assert!(next.key.objectid > sv.cursor.key.objectid);
    assert!(data_refs(&mut v, enc).len() < left);
    while v.reclaim(10).unwrap() > 0 || v.reclaim_pending().unwrap() {}
    assert!(data_refs(&mut v, enc).is_empty());
    assert!(v.subvol_item(enc).is_err());
    assert_clean(&mut v);
}

#[test]
fn reclaims_thousands_of_orphans_on_a_nearly_full_volume() {
    // Keyed order spreads each batch over the whole tree, unlike plain order.
    let mut v = vol_inline(6000, 2048);
    let (enc, key) = create_enc_root(&mut v, b"full", 0xc9, 41);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 2000,
    })
    .unwrap();
    v.reclaim_on_request = true;
    let root = v.root().unwrap();
    for i in 0..2500 {
        let name = format!("orphan-{i:05}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[i as u8; 600]).unwrap();
        v.open(f).unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
        v.forget_handle(f.ino);
    }
    v.sync().unwrap();
    // Fill the rest until nothing more fits.
    let f = v.create(root, b"fill", 0o644).unwrap();
    let mut at = 0u64;
    for n in [64usize, 8, 1] {
        while v.write_at(f, at, &vec![7u8; n * BLOCK]).is_ok() {
            at += (n * BLOCK) as u64;
        }
    }
    v.sync().unwrap();
    assert!(at > 0);
    let before = v.store.marks(enc).len();
    assert_eq!(before, 2500);
    while v.reclaim(8).unwrap() > 0 {}
    assert!(v.store.marks(enc).is_empty());
    assert_eq!(v.deferred_reclaim_errors, 0);
    assert_clean(&mut v);
}
