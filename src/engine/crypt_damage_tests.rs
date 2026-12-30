// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encrypted subvolumes with a part that is damaged, missing, or of a later
//! version: what is said about it, and what goes on beside it.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::closed_node::{close, open};
use super::crypt::SlotKey;
use super::crypt_store_tests::{
    assert_clean, create_enc_root, forge_same_crc_at, node_key, tamper, vol_features,
};
use super::format::{
    BLOCK, FIRST_FREE_INO, FIRST_SUBVOL, Key, NODE_ENCRYPTED, NODE_PLAIN, PROFILE_MIRROR2,
    ROOT_TREE, T_CRYPT_META, T_EXTENT_DATA, T_SUBVOL, TAGGED_PTR_LEN, TreePtr, put_u64,
};
use super::fs::{CryptMetaItem, DataAgg, FileExtent, InodeRef, Volume};
use super::fsck::Report;
use super::node::{Body, Expect, TreeSort};
use super::pool::Pool;
use super::pool_test_help::*;
use super::repair_io_tests::Flaky;
use super::tests::UUID;
use crate::error::NxfsError;
use crate::format::node::{OPEN_HEAD, SEALED_FROM, seal_node};
use crate::storage::{BlockDevice, MemoryDisk};

/// A mirror with an encrypted subvolume that has one file of one block.
struct Mirror {
    members: Vec<MemoryDisk>,
    enc: u64,
    key: SlotKey,
    /// Where each member has the file's block.
    data: [u64; 2],
    /// Where each member has the root node.
    top: [u64; 2],
}

fn mirror(seed: u8) -> Mirror {
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let (enc, key) = create_enc_root(&mut v, b"mirror", seed, seed);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[seed; BLOCK]).unwrap();
    v.sync().unwrap();
    let ext = v.store.get(enc, &Key::new(f.ino, T_EXTENT_DATA, 0));
    let ext = FileExtent::decode(&ext.unwrap().unwrap()).unwrap();
    let top = v.subvol_item(enc).unwrap().root.block;
    // (In this order.)
    let on = |b| [0, 1].map(|m| places(&v, b)[m].1);
    assert_eq!(
        places(&v, top).iter().map(|p| p.0).collect::<Vec<_>>(),
        [0, 1]
    );
    let (data, top) = (on(ext.disk_start), on(top));
    let members = closed(v);
    Mirror {
        members,
        enc,
        key,
        data,
        top,
    }
}

impl Mirror {
    fn block(&self, member: usize, at: u64) -> [u8; BLOCK] {
        let mut b = [0; BLOCK];
        self.members[member].read_block(at, &mut b).unwrap();
        b
    }

    fn put(&mut self, member: usize, at: u64, b: &[u8; BLOCK]) {
        self.members[member].write_block(at, b).unwrap();
    }

    fn flaky(&self) -> Vec<Flaky> {
        self.members.iter().cloned().map(Flaky::new).collect()
    }

    /// The volume with member `away` missing.
    fn mount(&self, away: Option<usize>) -> Volume<Pool<Flaky>> {
        let mut devs = self.flaky();
        if let Some(m) = away {
            devs.remove(m);
        }
        mount(devs, true)
    }

    fn file(&self, v: &mut Volume<Pool<Flaky>>) -> InodeRef {
        v.crypt_unlock(self.enc, &self.key).unwrap();
        v.select_subvol(self.enc).unwrap();
        let root = v.root().unwrap();
        v.lookup(root, b"f").unwrap()
    }
}

/// Reads of the block `at` of member `m` fail from now on.
fn fail(v: &Volume<Pool<Flaky>>, m: usize, at: u64) {
    let dev = v.store.dev.members[m].dev.as_ref().unwrap();
    dev.faults.borrow_mut().blocks = vec![(at, u64::MAX)];
}

/// Damaged is what every copy says. One that is missing or cannot be read now
/// may be good.
#[test]
fn an_encrypted_block_is_damaged_only_if_every_copy_was_read() {
    let good = mirror(0x31);
    let read = |m: &Mirror, away: Option<usize>, unread: Option<usize>| {
        let mut v = m.mount(away);
        let f = m.file(&mut v);
        if let Some(u) = unread {
            fail(&v, u, m.data[u]);
        }
        let mut out = [0xee; BLOCK];
        let r = v.read_at(f, 0, &mut out);
        assert!(r.is_err() || out == [0x31; BLOCK]);
        r
    };
    for bad in [0, 1] {
        let mut m = mirror(0x31);
        let other = 1 - bad;
        // The CRC is right and the tag is not: only the key tells.
        let b = m.block(bad, m.data[bad]);
        m.put(bad, m.data[bad], &forge_same_crc_at(&b, 0, 0));
        assert_eq!(read(&m, None, None), Ok(BLOCK));
        assert_eq!(read(&m, Some(other), None), Err(NxfsError::Io), "{bad}");
        assert_eq!(read(&m, None, Some(other)), Err(NxfsError::Io), "{bad}");
        assert_eq!(read(&m, None, Some(bad)), Ok(BLOCK));
        m.put(other, m.data[other], &[0; BLOCK]);
        assert_eq!(read(&m, None, None), Err(NxfsError::Corrupted));
    }
    assert_eq!(read(&good, Some(0), None), Ok(BLOCK));
    assert_eq!(read(&good, Some(0), Some(1)), Err(NxfsError::Io));
}

/// One copy of a node with a wrong tag, or with other content behind a right
/// CRC: the other copy is taken.
#[test]
fn a_node_whose_first_copy_has_a_wrong_tag_is_read_from_the_other() {
    for at in [OPEN_HEAD, SEALED_FROM + 40] {
        for bad in [0, 1] {
            let mut m = mirror(0x32);
            let b = m.block(bad, m.top[bad]);
            m.put(bad, m.top[bad], &forge_same_crc_at(&b, 8, at));
            let mut v = m.mount(None);
            let f = m.file(&mut v);
            let mut out = [0; BLOCK];
            assert_eq!(v.read_at(f, 0, &mut out), Ok(BLOCK));
            assert_eq!(out, [0x32; BLOCK]);
            if bad == 0 {
                assert!(v.store.corrected_reads() > 0);
            }
            // Without the other copy it is not said to be damaged.
            let mut v = m.mount(Some(1 - bad));
            assert_eq!(v.crypt_unlock(m.enc, &m.key), Err(NxfsError::Io));
        }
    }
}

/// A node of a later version is `NotSupported`, whatever the other copies are.
#[test]
fn a_node_of_a_later_version_is_never_called_damaged() {
    let mut m = mirror(0x33);
    let ptr = m.mount(None).subvol_item(m.enc).unwrap().root;
    let mut later = m.block(0, m.top[0]);
    later[50] = 2;
    let ptr = TreePtr {
        crc: seal_node(&mut later),
        ..ptr
    };
    let junk = [0x5a; BLOCK];
    let look = |m: &Mirror, away: Option<usize>, unread: Option<usize>| {
        let v = m.mount(away);
        if let Some(u) = unread {
            fail(&v, u, m.top[u]);
        }
        v.store.check_closed_root(m.enc, &ptr)
    };
    for (a, b) in [(later, junk), (junk, later), (later, later)] {
        m.put(0, m.top[0], &a);
        m.put(1, m.top[1], &b);
        assert_eq!(look(&m, None, None), Err(NxfsError::NotSupported));
        for i in [0, 1] {
            // (If the later one is away, nothing is known.)
            let left = if i == 0 { b } else { a };
            let want = if left == later {
                NxfsError::NotSupported
            } else {
                NxfsError::Io
            };
            assert_eq!(look(&m, Some(i), None), Err(want));
            assert_eq!(look(&m, None, Some(i)), Err(want));
        }
    }
    m.put(0, m.top[0], &junk);
    m.put(1, m.top[1], &junk);
    assert_eq!(look(&m, None, None), Err(NxfsError::Corrupted));
}

const META: Key = Key::new(0, T_CRYPT_META, 0);

/// An unlocked encrypted subvolume, selected, with a file of `blocks` blocks.
fn one_file(seed: u8, blocks: usize) -> (Volume<MemoryDisk>, u64, SlotKey) {
    let mut v = vol_features(8192, 2048, 0);
    let (enc, key) = create_enc_root(&mut v, b"enc", seed, seed);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let data = vec![seed; blocks * BLOCK];
    assert_eq!(v.write_at(f, 0, &data), Ok(data.len()));
    v.sync().unwrap();
    (v, enc, key)
}

fn problems(v: &mut Volume<MemoryDisk>) -> Vec<String> {
    v.check().problems
}

/// The tag tree is encrypted: `CRYPT_META` cannot point to a plain one.
#[test]
fn crypt_meta_points_to_an_encrypted_tag_tree_or_to_none() {
    let mut meta = CryptMetaItem::empty(FIRST_FREE_INO);
    assert_eq!(CryptMetaItem::decode(&meta.encode()), Ok(meta));
    meta.tags = TreePtr::open(100, 7, 0, NODE_ENCRYPTED);
    assert_eq!(CryptMetaItem::decode(&meta.encode()), Ok(meta));
    meta.tags.kind = NODE_PLAIN;
    let raw = meta.encode();
    assert_eq!(CryptMetaItem::decode(&raw), Err(NxfsError::Corrupted));
    let over = CryptMetaItem::empty(FIRST_FREE_INO).encode_over(raw);
    assert_eq!(over, Err(NxfsError::Corrupted));
}

/// The check looks at the `fill` of the pointers in the tag tree too.
#[test]
fn the_check_finds_a_wrong_fill_in_the_tag_tree() {
    let (mut v, enc, key) = one_file(0x41, 512);
    assert_clean(&mut v);
    let mut meta = CryptMetaItem::decode(&v.store.get(enc, &META).unwrap().unwrap()).unwrap();
    assert!(meta.tags.level > 0);
    let put = |v: &mut Volume<MemoryDisk>, meta: &CryptMetaItem| {
        tamper(v, |v| {
            let now = v.store.get(enc, &META).unwrap().unwrap();
            let raw = meta.encode_over(now).unwrap();
            v.store.insert(enc, META, &raw).unwrap();
        });
        v.select_subvol(FIRST_SUBVOL).unwrap();
        v.crypt_lock(enc).unwrap();
        v.crypt_unlock(enc, &key).unwrap();
        problems(v)
    };
    // In the pointer to its root.
    meta.tags.fill = 100;
    let r = put(&mut v, &meta);
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(r[0].contains("tag tree: the pointer to its root has a fill"));
    meta.tags.fill = 0;
    assert_eq!(put(&mut v, &meta), [""; 0]);

    // In a pointer of its root node.
    let mut b = [0; BLOCK];
    let nodes = node_key(0x41);
    v.store.dev.read_block(meta.tags.block, &mut b).unwrap();
    let ask = Expect::root(enc, meta.tags).of(TreeSort::Tags);
    let mut top = open(&nodes, &mut b, &UUID, &ask).unwrap();
    let Body::Internal(children) = &mut top.body else {
        panic!("a leaf");
    };
    children[1].1.fill += 1;
    let child = children[1].1.block;
    top.lay_out(&mut b, &UUID, meta.tags.block, meta.tags.generation)
        .unwrap();
    (meta.tags.crc, meta.tags.tag) = close(&nodes, &mut b).unwrap();
    v.store.dev.write_block(meta.tags.block, &b).unwrap();
    let r = put(&mut v, &meta);
    // (The extent item of the root node has the CRC that it had before.)
    assert_eq!(r.len(), 2, "{r:?}");
    assert!(r[0].contains("tag tree: node") && r[0].contains(&format!("{child}")));
    assert!(r[1].contains("but the node has"), "{r:?}");
}

/// A commit completes the pointers that it changed. What stands beside them may
/// be damaged or of a later version.
#[test]
fn a_commit_leaves_the_items_alone_that_it_did_not_change() {
    let (mut v, enc, _key) = one_file(0x42, 1);
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let (beside, _) = create_enc_root(&mut v, b"beside", 0x43, 0x43);
    let at = Key::new(beside, T_SUBVOL, 0);
    let good = v.store.get(ROOT_TREE, &at).unwrap().unwrap();
    let kind = (0..TAGGED_PTR_LEN)
        .find(|&i| {
            let mut x = good.clone();
            x[i] = 3;
            TreePtr::decode_tagged(&x) == Err(NxfsError::NotSupported)
        })
        .unwrap();
    let mut later = good.clone();
    later[kind] = 3;
    let mut damaged = good.clone();
    damaged[kind] = 0;
    assert_eq!(TreePtr::decode_tagged(&damaged), Err(NxfsError::Corrupted));
    let short = good[..10].to_vec();
    for raw in [later, damaged, short, good] {
        tamper(&mut v, |v| {
            v.store.insert(ROOT_TREE, at, &raw).unwrap();
        });
        // In the same leaf of the root tree, for a plain and an encrypted one.
        for sv in [FIRST_SUBVOL, enc] {
            v.select_subvol(sv).unwrap();
            let root = v.root().unwrap();
            let f = v.create(root, b"new", 0o644).unwrap();
            v.write_at(f, 0, b"what is new").unwrap();
            v.unlink(root, b"new").unwrap();
            v.sync().unwrap();
        }
        assert_eq!(v.store.get(ROOT_TREE, &at), Ok(Some(raw)));
    }

    // The same beside a damaged `CRYPT_META`, which does not stop the reading.
    let good = v.store.get(enc, &META).unwrap().unwrap();
    let mut raw = good.clone();
    raw[16 + kind] = 0;
    for raw in [raw, good[..20].to_vec(), good] {
        tamper(&mut v, |v| {
            v.store.insert(enc, META, &raw).unwrap();
        });
        tamper(&mut v, |v| {
            let k = Key::new(1, 0xee, 0);
            v.store.insert(enc, k, b"beside").unwrap();
            assert!(v.store.delete(enc, &k).unwrap());
        });
        assert_eq!(v.store.get(enc, &META), Ok(Some(raw)));
    }
    assert_clean(&mut v);
}

/// Change the open bytes of the root node of `enc`, as whoever has its key can.
fn change_top(v: &mut Volume<MemoryDisk>, enc: u64, seed: u8, f: impl FnOnce(&mut [u8; BLOCK])) {
    let mut sv = v.subvol_item(enc).unwrap();
    let (at, generation) = (sv.root.block, sv.root.generation);
    let mut b = [0; BLOCK];
    let nodes = node_key(seed);
    v.store.dev.read_block(at, &mut b).unwrap();
    let ask = Expect::root(enc, sv.root).of(TreeSort::Encrypted);
    let top = open(&nodes, &mut b, &UUID, &ask).unwrap();
    top.lay_out(&mut b, &UUID, at, generation).unwrap();
    f(&mut b);
    (sv.root.crc, sv.root.tag) = close(&nodes, &mut b).unwrap();
    v.store.dev.write_block(at, &b).unwrap();
    tamper(v, |v| {
        let at = Key::new(enc, T_SUBVOL, 0);
        v.store.insert(ROOT_TREE, at, &sv.encode()).unwrap();
    });
    v.store.test_node_cache().clear();
}

/// `one_file` with so many more that the tree has more than one level.
fn many_files(seed: u8) -> (Volume<MemoryDisk>, u64) {
    let (mut v, enc, _key) = one_file(seed, 1);
    let root = v.root().unwrap();
    for i in 0..200 {
        let name = format!("a rather long name of a file {i:04}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    v.sync().unwrap();
    assert!(v.subvol_item(enc).unwrap().root.level > 0);
    (v, enc)
}

/// Nothing plain is taken inside an encrypted tree, also not from somebody who
/// can write the encrypted node above it.
#[test]
fn a_plain_child_is_refused_in_an_encrypted_tree() {
    for (plain_ptr, plain_node) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut v, enc) = many_files(0x47);
        let mut children = Vec::new();
        v.store
            .walk(enc, &mut |_, n| {
                if let Body::Internal(c) = &n.body {
                    children.extend(c.iter().copied());
                }
                Ok(())
            })
            .unwrap();
        let (asked, p) = children[1];
        let mut new = p;
        if plain_ptr {
            new.kind = NODE_PLAIN;
        }
        if plain_node {
            // The same items in a plain node that is right in itself, with its
            // CRC in the pointer.
            let mut b = [0; BLOCK];
            v.store.dev.read_block(p.block, &mut b).unwrap();
            let high = children.get(2).map(|c| c.0);
            let ask = Expect::child(enc, p, asked, high).of(TreeSort::Encrypted);
            let mut n = open(&node_key(0x47), &mut b, &UUID, &ask).unwrap();
            n.sort = TreeSort::Plain;
            n.lay_out(&mut b, &UUID, p.block, p.generation).unwrap();
            new.crc = seal_node(&mut b);
            v.store.dev.write_block(p.block, &b).unwrap();
        }
        change_top(&mut v, enc, 0x47, |b| {
            let mut old = [0; TAGGED_PTR_LEN];
            p.encode_tagged(&mut old);
            let at = b.windows(old.len()).position(|w| w == old).unwrap();
            new.encode_tagged(&mut b[at..at + TAGGED_PTR_LEN]);
        });
        let got = v.store.get(enc, &asked);
        if plain_ptr || plain_node {
            assert_eq!(got, Err(NxfsError::Corrupted), "{plain_ptr} {plain_node}");
            assert!(!v.check().ok());
        } else {
            assert!(got.unwrap().is_some());
            assert_clean(&mut v);
        }
    }
}

/// With a feature that this version does not know, an encrypted node with
/// another owner is one of a later version. Without, it is damage.
#[test]
fn a_node_with_another_owner_may_be_of_a_later_version() {
    for (later, want) in [
        (false, NxfsError::Corrupted),
        (true, NxfsError::NotSupported),
    ] {
        let (mut v, enc, _key) = one_file(0x44, 1);
        change_top(&mut v, enc, 0x44, |b| put_u64(b, 32, enc + 1));
        v.store.test_set_later(later);
        assert_eq!(v.root(), Err(want));
    }
}

/// A `CRYPT_META` of a later version is not called damaged, and its fields are
/// not compared with anything.
#[test]
fn the_check_tells_a_later_crypt_meta_from_a_damaged_one() {
    let (mut v, enc, _key) = one_file(0x45, 1);
    let good = v.store.get(enc, &META).unwrap().unwrap();
    let check = |v: &mut Volume<MemoryDisk>, version: u8| {
        let mut raw = good.clone();
        raw[0] = version;
        tamper(v, |v| {
            v.store.insert(enc, META, &raw).unwrap();
        });
        // (`check` goes no further than the trees, if they have a problem.)
        let mut names = Report::default();
        v.check_namespace(&mut names, &mut DataAgg::default(), false)
            .unwrap();
        let mut all = problems(v);
        all.extend(names.problems);
        all.join("\n")
    };
    let r = check(&mut v, 2);
    let n = r.matches("this version does not know its T_CRYPT_META item");
    assert_eq!(n.count(), 2, "{r}");
    for no in ["bad T_CRYPT_META", "malformed", "next_ino"] {
        assert!(!r.contains(no), "{r}");
    }
    let r = check(&mut v, 0);
    assert!(r.contains("T_CRYPT_META item missing or malformed"), "{r}");
    assert!(r.contains("bad T_CRYPT_META item"), "{r}");
    assert!(!r.contains("does not know"), "{r}");
    assert_eq!(check(&mut v, 1), "");
}

/// A node that was read as the child of another one is in the cache. Asked for
/// as a root, it is not taken from there without a look at its limits.
#[test]
fn a_cached_child_is_not_a_root() {
    let (mut v, enc) = many_files(0x46);
    let whole = v.subvol_item(enc).unwrap();
    let mut children = Vec::new();
    v.store
        .walk(enc, &mut |_, n| {
            if let Body::Internal(c) = &n.body {
                children.extend(c.iter().map(|(_, p)| *p));
            }
            Ok(())
        })
        .unwrap();
    // All of them are in the cache now, the first one with the lowest limit of
    // all, the last one with the highest.
    for p in [children[0], children[1], children[children.len() - 1]] {
        let mut sv = whole.clone();
        sv.root = TreePtr { fill: 0, ..p };
        let put = |v: &mut Volume<MemoryDisk>, sv: &super::fs::SubvolItem| {
            tamper(v, |v| {
                let at = Key::new(enc, T_SUBVOL, 0);
                v.store.insert(ROOT_TREE, at, &sv.encode()).unwrap();
            });
        };
        put(&mut v, &sv);
        for _ in 0..2 {
            let r = v.store.get(enc, &META);
            assert_eq!(r, Err(NxfsError::Corrupted));
        }
        put(&mut v, &whole);
        assert!(v.store.get(enc, &META).unwrap().is_some());
    }
    assert_clean(&mut v);
}

/// An encrypted block without a checksum, of which one copy is bad and the other
/// one cannot be had now: that one may be good, so the data is not called damaged.
#[test]
fn a_block_without_a_checksum_is_damaged_only_if_every_copy_was_read() {
    let mut m = mirror(0x32);
    let mut v = mount(m.members.clone(), false);
    v.crypt_unlock(m.enc, &m.key).unwrap();
    v.select_subvol(m.enc).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f").unwrap();
    let ext = v.store.get(m.enc, &Key::new(f.ino, T_EXTENT_DATA, 0));
    let ext = FileExtent::decode(&ext.unwrap().unwrap()).unwrap();
    let (at, made) = (ext.disk_start, ext.generation);
    let tag = v.store.tag_get_shared(m.enc, at).unwrap().unwrap();
    v.store.begin().unwrap();
    v.store.csum_clear(at, 1).unwrap();
    v.store.commit((3000, 0)).unwrap();
    m.members = closed(v);
    let good = m.block(0, m.data[0]);
    let enc = m.enc;
    let crc = |v: &Volume<Pool<Flaky>>| v.store.authenticated_crc(enc, at, made, &tag);
    for bad in [0, 1] {
        let other = 1 - bad;
        m.put(bad, m.data[bad], &[0x55; BLOCK]);
        let mount = |m: &Mirror, away| {
            let mut v = m.mount(away);
            v.crypt_unlock(m.enc, &m.key).unwrap();
            v
        };
        let right = crate::storage::crc32c(&good);
        assert_eq!(crc(&mount(&m, None)), Ok(right), "{bad}");
        assert_eq!(crc(&mount(&m, Some(other))), Err(NxfsError::Io), "{bad}");
        let v = mount(&m, None);
        fail(&v, other, m.data[other]);
        assert_eq!(crc(&v), Err(NxfsError::Io), "{bad}");
        // The repair says the same.
        let mut v = super::pool_test_help::mount(m.flaky(), false);
        v.crypt_unlock(m.enc, &m.key).unwrap();
        fail(&v, other, m.data[other]);
        let opts = super::fs::RepairOptions {
            trust_data: true,
            ..Default::default()
        };
        let said = v.repair(opts).unwrap().refused;
        let of = |what: &str| said.iter().any(|l| l.contains(what));
        assert!(of("cannot be read, or is on"), "{said:#?}");
        assert!(!of("does not match its tag"), "{said:#?}");
        m.put(other, m.data[other], &[0; BLOCK]);
        assert_eq!(crc(&mount(&m, None)), Err(NxfsError::Corrupted));
        m.put(bad, m.data[bad], &good);
        m.put(other, m.data[other], &good);
    }
}
