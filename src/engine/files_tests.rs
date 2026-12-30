// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What repair does with the files of one subvolume (REPAIR 3, step 6), in a plain
//! one and in an unlocked encrypted one.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt_store_tests::{create_enc_root_flags, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

/// A subvolume with files, selected.
struct Files {
    v: Vol,
    sv: u64,
    ctx: &'static str,
    root: InodeRef,
    d: InodeRef,
    f: InodeRef,
    sub: InodeRef,
    link: InodeRef,
    fifo: InodeRef,
}

/// `/d/f` (data, a big attribute, and the name `/hard`), `/d/sub/x`, `/d/link`, and
/// `/fifo`. Once plain and once encrypted. `mask`: of the hashes of names.
fn both(mask: u64) -> Vec<Files> {
    [(false, "plain"), (true, "encrypted")]
        .into_iter()
        .map(|(encrypted, ctx)| {
            let mut v = vol_features(4096, 1024, WITH_INLINE | WITH_LZ4);
            let mut sv = FIRST_SUBVOL;
            if encrypted {
                let (enc, key) = create_enc_root_flags(&mut v, b"vault", 1, 40, 0);
                v.crypt_unlock(enc, &key).unwrap();
                sv = enc;
            }
            v.set_hash_mask_for_tests(mask);
            v.select_subvol(sv).unwrap();
            let root = v.root().unwrap();
            let d = v.mkdir(root, b"d", 0o755).unwrap();
            let f = v.create(d, b"f", 0o644).unwrap();
            v.write_at(f, 0, &vec![3u8; 30_000]).unwrap();
            v.set_xattr(f, b"user.big", &vec![1u8; 9000], 0).unwrap();
            v.link(f, root, b"hard").unwrap();
            let sub = v.mkdir(d, b"sub", 0o755).unwrap();
            let x = v.create(sub, b"x", 0o644).unwrap();
            v.write_at(x, 0, &[8u8; 5000]).unwrap();
            let link = v.symlink(d, b"link", b"sub/x").unwrap();
            let fifo = v.mknod(root, b"fifo", S_IFIFO | 0o644, 0).unwrap();
            clean(&mut v);
            Files {
                v,
                sv,
                ctx,
                root,
                d,
                f,
                sub,
                link,
                fifo,
            }
        })
        .collect()
}

impl Files {
    fn items(&mut self) -> BTreeMap<Key, Vec<u8>> {
        let all = self.v.store.range(self.sv, Key::MIN, Key::MAX, usize::MAX);
        all.unwrap().into_iter().collect()
    }

    /// The items, without what every change of an inode counts.
    fn contents(&mut self) -> BTreeMap<Key, Vec<u8>> {
        let mut all = self.items();
        all.retain(|k, _| k.objectid != 0);
        for (_, v) in all.iter_mut().filter(|(k, _)| k.ty == T_INODE) {
            v[8..16].fill(0);
            v[112..120].fill(0);
        }
        all
    }

    /// Change the tree by hand, in one commit.
    fn edit<T>(&mut self, f: impl FnOnce(&mut Vol, u64) -> T) -> T {
        self.v.sync().unwrap();
        self.v.store.begin().unwrap();
        let r = f(&mut self.v, self.sv);
        self.v.store.commit((1, 0)).unwrap();
        r
    }

    fn repair(&mut self, opts: RepairOptions) -> RepairLog {
        self.v.select_subvol(FIRST_SUBVOL).unwrap();
        let log = self.v.repair(opts).unwrap();
        self.v.select_subvol(self.sv).unwrap();
        for name in ["hard", "\"f\"", "\"sub", "\"link", "user.", "ghost"] {
            let shown = |l: &String| l.contains(name);
            let mut all = log.actions.iter().chain(&log.refused).chain(&log.lost);
            assert!(
                self.sv == FIRST_SUBVOL || !all.any(shown),
                "{name}: {log:#?}"
            );
        }
        log
    }

    /// Everything can be read as `both` made it.
    fn assert_whole(&mut self) {
        let (v, ctx) = (&mut self.v, self.ctx);
        for (dir, name, is) in [
            (self.root, "d", self.d),
            (self.root, "hard", self.f),
            (self.root, "fifo", self.fifo),
            (self.d, "f", self.f),
            (self.d, "sub", self.sub),
            (self.d, "link", self.link),
        ] {
            assert_eq!(v.lookup(dir, name.as_bytes()), Ok(is), "{ctx} {name}");
        }
        let x = v.lookup(self.sub, b"x").unwrap();
        for (f, len, byte) in [(self.f, 30_000, 3), (x, 5000, 8)] {
            let mut b = vec![0u8; len];
            assert_eq!(v.read_at(f, 0, &mut b).unwrap(), len, "{ctx}");
            assert!(b.iter().all(|&y| y == byte), "{ctx}");
        }
        assert_eq!(v.get_xattr(self.f, b"user.big").unwrap(), [1u8; 9000]);
        assert_eq!(v.readlink(self.link).unwrap(), b"sub/x");
    }
}

/// What a repair did and said, but for the line that is always there.
fn done(log: &RepairLog) -> usize {
    let always = |a: &&String| a.starts_with("bitmaps and numbers of used blocks");
    let acts = log.actions.len() - log.actions.iter().filter(always).count();
    acts + log.refused.len() + log.lost.len()
}

fn set_type(v: &mut Vol, sv: u64, ino: u64, kind: u8) {
    let k = Key::new(ino, T_INODE, 0);
    let mut item = v.store.get(sv, &k).unwrap().unwrap();
    item[33] = item[33] & 0x0f | kind << 4;
    v.store.insert(sv, k, &item).unwrap();
}

/// One wrong bit makes a socket out of a file. Its names and its items know better.
#[test]
fn a_wrong_type_is_corrected() {
    for mut s in both(u64::MAX) {
        let good = s.contents();
        for ino in [s.root, s.d, s.f, s.link, s.fifo].map(|i| i.ino) {
            let is = good[&Key::new(ino, T_INODE, 0)][33] >> 4;
            for kind in (0..16).filter(|k| *k != is) {
                let ctx = format!("{}: inode {ino}: {is} -> {kind}", s.ctx);
                s.edit(|v, sv| set_type(v, sv, ino, kind));
                assert!(!s.v.check().ok(), "{ctx}");
                for opts in [RepairOptions::default(), SALVAGE] {
                    let log = s.repair(opts);
                    assert!(log.after.ok(), "{ctx}: {log:#?}");
                    let first = usize::from(!opts.salvage);
                    assert_eq!(done(&log), first, "{ctx}: {log:#?}");
                }
                assert_eq!(s.contents(), good, "{ctx}");
            }
        }
        s.assert_whole();
    }
}

fn entries_of(all: &BTreeMap<Key, Vec<u8>>, ino: u64) -> Vec<(Key, usize)> {
    let mut at = Vec::new();
    for (k, v) in all {
        match k.ty {
            T_DIR_INDEX if decode_index(v).unwrap().0 == ino => at.push((*k, 8)),
            T_DIR_HASH => {
                let mut p = 1;
                for e in decode_hash(v).unwrap().1 {
                    if e.ino == ino {
                        at.push((*k, p + 8));
                    }
                    p += 18 + e.name.len();
                }
            }
            _ => {}
        }
    }
    at
}

/// The other way round: one entry says something else than the inode and the other
/// ones, or all do, but the inode cannot be that.
#[test]
fn a_wrong_type_in_an_entry_is_corrected() {
    for mut s in both(u64::MAX) {
        let good = s.contents();
        for ino in [s.d, s.f, s.link, s.fifo].map(|i| i.ino) {
            let entries = entries_of(&good, ino);
            assert!(entries.len() >= 2);
            for n in 1..=entries.len() {
                // (A folder is what none of them can be, or a socket.)
                let kind = if ino == s.d.ino { 12 } else { 4 };
                let ctx = format!("{}: inode {ino}, {n} entries", s.ctx);
                s.edit(|v, sv| {
                    for (k, p) in &entries[..n] {
                        let mut item = v.store.get(sv, k).unwrap().unwrap();
                        item[*p] = kind;
                        v.store.insert(sv, *k, &item).unwrap();
                    }
                });
                assert!(!s.v.check().ok(), "{ctx}");
                let log = s.repair(RepairOptions::default());
                assert!(log.after.ok(), "{ctx}: {log:#?}");
                assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
                assert_eq!(s.contents(), good, "{ctx}");
            }
        }
    }
}

/// Without the inode of the root folder nothing is lost but its owner and mode.
#[test]
fn a_missing_root_folder_is_made_again() {
    for opts in [RepairOptions::default(), SALVAGE] {
        for mut s in both(u64::MAX) {
            let k = Key::new(ROOT_INO, T_INODE, 0);
            s.edit(|v, sv| v.store.delete(sv, &k).unwrap());
            let log = s.repair(opts);
            assert!(log.after.ok(), "{}: {log:#?}", s.ctx);
            assert_eq!(log.lost.len(), 1, "{}: {log:#?}", s.ctx);
            assert!(log.refused.is_empty(), "{}: {log:#?}", s.ctx);
            s.root = s.v.root().unwrap();
            assert_eq!(s.v.getattr(s.root).unwrap().mode, S_IFDIR | 0o700);
            s.assert_whole();
            s.v.create(s.root, b"new", 0o644).unwrap();
            clean(&mut s.v);
            assert_eq!(done(&s.repair(opts)), 0, "{}", s.ctx);
        }
    }
}

/// What a missing inode has left can only go with `--salvage`: no power cut leaves
/// it.
#[test]
fn what_a_missing_inode_has_left_stays() {
    for mut s in both(u64::MAX) {
        for ino in [s.f, s.sub, s.link] {
            let (k, ctx) = (Key::new(ino.ino, T_INODE, 0), format!("{} {ino:?}", s.ctx));
            let good = s.items();
            let used = s.v.statfs().1;
            s.edit(|v, sv| v.store.delete(sv, &k).unwrap());
            for _ in 0..2 {
                let log = s.repair(RepairOptions::default());
                assert!(!log.after.ok(), "{ctx}");
                assert_eq!(done(&log), 1, "{ctx}: {log:#?}");
                assert!(log.refused[0].contains("--salvage removes it"), "{ctx}");
            }
            assert_eq!(s.v.statfs().1, used, "{ctx}");
            let inode = &good[&k];
            s.edit(|v, sv| v.store.insert(sv, k, inode).unwrap());
            assert_eq!(s.items(), good, "{ctx}");
            s.assert_whole();
        }
        let k = Key::new(s.f.ino, T_INODE, 0);
        let used = s.v.statfs().1;
        s.edit(|v, sv| v.store.delete(sv, &k).unwrap());
        let log = s.repair(SALVAGE);
        assert!(log.after.ok(), "{}: {log:#?}", s.ctx);
        assert_eq!(log.lost.len(), 2, "both names: {log:#?}");
        assert_eq!(s.v.lookup(s.d, b"f"), Err(NxfsError::NotFound));
        assert!(s.v.statfs().1 <= used - 8 - 3, "{}", s.ctx);
        assert_eq!(done(&s.repair(SALVAGE)), 0);
    }
}

/// Attributes and names of the same hash stand in a chain of items. Without one of
/// them, or its flag, no search finds what comes after it.
#[test]
fn a_broken_chain_is_closed_again() {
    for ty in [T_XATTR, T_DIR_HASH] {
        for flag in [false, true] {
            for mut s in both(0) {
                let ctx = format!("{} type {ty}, flag {flag}", s.ctx);
                let name = |i: u32| format!("user.{i}{}", "n".repeat(150)).into_bytes();
                let dir = s.v.mkdir(s.root, b"many", 0o755).unwrap();
                for i in 0..90 {
                    match ty {
                        T_XATTR => s.v.set_xattr(dir, &name(i), &i.to_le_bytes(), 0).unwrap(),
                        _ => drop(s.v.create(dir, &name(i), 0o644).unwrap()),
                    }
                }
                clean(&mut s.v);
                let chain: Vec<(Key, Vec<u8>)> = s
                    .items()
                    .into_iter()
                    .filter(|(k, _)| (k.objectid, k.ty) == (dir.ino, ty))
                    .collect();
                assert!(chain.len() > 3, "{ctx}: {}", chain.len());
                let (k, item) = &chain[1];
                s.edit(|v, sv| {
                    if flag {
                        let mut item = item.clone();
                        item[0] &= !HASH_CONT;
                        v.store.insert(sv, *k, &item).unwrap();
                    } else {
                        v.store.delete(sv, k).unwrap();
                    }
                });
                assert!(!s.v.check().ok(), "{ctx}");
                let log = s.repair(RepairOptions::default());
                assert!(log.after.ok(), "{ctx}: {log:#?}");
                assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
                let mut lost = 0;
                for i in 0..90 {
                    let there = match ty {
                        T_XATTR => match s.v.get_xattr(dir, &name(i)) {
                            Ok(value) => {
                                assert_eq!(value, i.to_le_bytes(), "{ctx}");
                                true
                            }
                            Err(e) => {
                                assert_eq!(e, NxfsError::NoData, "{ctx}");
                                false
                            }
                        },
                        _ => s.v.lookup(dir, &name(i)).is_ok(),
                    };
                    lost += u32::from(!there);
                }
                // (Names are in two other places as well.)
                let some = ty == T_XATTR && !flag;
                assert_eq!(lost > 0, some, "{ctx}: {lost}");
                assert_eq!(log.lost.is_empty(), !some, "{ctx}: {log:#?}");
                let log = s.repair(RepairOptions::default());
                assert_eq!(done(&log), 0, "{ctx}: {log:#?}");
            }
        }
    }
}

/// An old value that a broken chain has hidden, while a new one was written.
#[test]
fn a_hidden_attribute_with_a_new_one_goes() {
    for mut s in both(0) {
        let ino = s.d.ino;
        let k = Key::new(ino, T_XATTR, 7);
        s.v.set_xattr(s.d, b"user.a", b"new", 0).unwrap();
        s.edit(|v, sv| {
            let mut item = vec![0u8];
            let at = Key::new(ino, T_XATTR, 0);
            let all = v.store.get(sv, &at).unwrap().unwrap();
            item.extend_from_slice(&all[1..]);
            let n = item.windows(3).position(|w| w == b"new").unwrap();
            item[n..n + 3].copy_from_slice(b"old");
            v.store.insert(sv, k, &item).unwrap();
        });
        assert!(!s.v.check().ok(), "{}", s.ctx);
        let log = s.repair(RepairOptions::default());
        assert!(log.after.ok(), "{}: {log:#?}", s.ctx);
        assert_eq!(log.lost.len(), 1, "{}: {log:#?}", s.ctx);
        assert_eq!(s.v.get_xattr(s.d, b"user.a").unwrap(), b"new");
        s.assert_whole();
        assert_eq!(done(&s.repair(RepairOptions::default())), 0, "{}", s.ctx);
    }
}

/// Items without an entry, a link without a target, and references back that are
/// there twice, in the wrong place, or that no folder knows.
#[test]
fn what_means_nothing_is_removed() {
    for mut s in both(u64::MAX) {
        let good = s.contents();
        let (f, d) = (s.f.ino, s.d.ino);
        s.edit(|v, sv| {
            for ty in [T_XATTR, T_DIR_HASH] {
                let ino = if ty == T_XATTR { f } else { d };
                v.store.insert(sv, Key::new(ino, ty, 5), &[0]).unwrap();
            }
        });
        let log = s.repair(RepairOptions::default());
        assert!(log.after.ok(), "{}: {log:#?}", s.ctx);
        assert_eq!(done(&log), 1, "{}: {log:#?}", s.ctx);
        assert_eq!(s.contents(), good, "{}", s.ctx);
        let k = Key::new(f, T_INODE_REF, d);
        for (what, k, refs) in [
            (
                "twice",
                k,
                encode_refs(&[(2, b"f".to_vec()), (2, b"f".to_vec())]),
            ),
            (
                "lone",
                k,
                encode_refs(&[(2, b"f".to_vec()), (4, b"ghost".to_vec())]),
            ),
            (
                "elsewhere",
                Key::new(f, T_INODE_EXTREF, 77),
                encode_extrefs(&[(d, 2, b"f".to_vec())]),
            ),
        ] {
            let ctx = format!("{} {what}", s.ctx);
            assert_eq!(
                good[&Key::new(f, T_INODE_REF, d)],
                encode_refs(&[(2, b"f".to_vec())])
            );
            s.edit(|v, sv| v.store.insert(sv, k, &refs).unwrap());
            assert!(!s.v.check().ok(), "{ctx}");
            let log = s.repair(RepairOptions::default());
            assert!(log.after.ok(), "{ctx}: {log:#?}");
            assert_eq!(done(&log), 1, "{ctx}: {log:#?}");
            assert_eq!(s.contents(), good, "{ctx}");
        }
        let k = Key::new(s.link.ino, T_EXTENT_DATA, 0);
        s.edit(|v, sv| v.store.delete(sv, &k).unwrap());
        let log = s.repair(RepairOptions::default());
        assert!(log.after.ok(), "{}: {log:#?}", s.ctx);
        assert_eq!(log.lost.len(), 1, "{}: {log:#?}", s.ctx);
        assert!(log.lost[0].contains("lost its target"), "{log:#?}");
        assert_eq!(s.v.lookup(s.d, b"link"), Err(NxfsError::NotFound));
        assert!(s.items().keys().all(|k| k.objectid != s.link.ino));
        assert_eq!(done(&s.repair(RepairOptions::default())), 0, "{}", s.ctx);
    }
}

/// Move the name of folder `child` into folder `to`, without a question.
fn move_folder(s: &mut Files, child: InodeRef, to: InodeRef, keep: bool) {
    let all = s.items();
    let index = 1000 + child.ino;
    s.edit(|v, sv| {
        v.store.select_for_read(sv);
        if !keep {
            for (k, val) in &all {
                let of_child = match k.ty {
                    T_DIR_INDEX => decode_index(val).unwrap().0 == child.ino,
                    T_DIR_HASH => decode_hash(val).unwrap().1[0].ino == child.ino,
                    T_INODE_REF => k.objectid == child.ino,
                    _ => false,
                };
                if of_child {
                    v.store.delete(sv, k).unwrap();
                }
            }
        }
        let ty = file_type(S_IFDIR);
        let e = HashEntry {
            ino: child.ino,
            ty,
            index,
            name: b"moved".to_vec(),
        };
        let k = Key::new(to.ino, T_DIR_INDEX, index);
        v.store
            .insert(sv, k, &encode_index(child.ino, ty, b"moved"))
            .unwrap();
        v.insert_hash_entry(to.ino, e).unwrap();
        v.add_ref(child.ino, to.ino, index, b"moved").unwrap();
    });
}

/// Folders that lead only to each other are found, and what is in them.
#[test]
fn a_circle_of_folders_is_opened() {
    // (d/sub with d in itself, in sub, or below that; and once with the old name.)
    for depth in 0..4 {
        for keep in [false, true] {
            for mut s in both(u64::MAX) {
                let ctx = format!("{}: depth {depth}, keep {keep}", s.ctx);
                let mut to = if depth == 0 { s.d } else { s.sub };
                for _ in 1..depth {
                    to = s.v.mkdir(to, b"deeper", 0o755).unwrap();
                }
                let d = s.d;
                move_folder(&mut s, d, to, keep);
                assert!(!s.v.check().ok(), "{ctx}");
                let log = s.repair(RepairOptions::default());
                if keep {
                    // Two names, both can be used, and nothing says which is right.
                    assert!(!log.after.ok(), "{ctx}: {log:#?}");
                } else {
                    assert!(log.after.ok(), "{ctx}: {log:#?}");
                    assert!(log.refused.is_empty(), "{ctx}: {log:#?}");
                    s.root = s.v.lookup(s.root, b"lost+found").unwrap();
                    let d = format!("{}", s.d.ino);
                    assert_eq!(s.v.lookup(s.root, d.as_bytes()), Ok(s.d), "{ctx}");
                }
                assert_eq!(s.v.lookup(s.d, b"f"), Ok(s.f), "{ctx}");
                assert_eq!(s.v.lookup(s.d, b"sub"), Ok(s.sub), "{ctx}");
            }
        }
    }
}

/// Data behind the end that no mark tells of.
#[test]
fn data_behind_the_end_gets_a_mark() {
    for mut s in both(u64::MAX) {
        let k = Key::new(s.f.ino, T_INODE, 0);
        s.edit(|v, sv| {
            let mut item = v.store.get(sv, &k).unwrap().unwrap();
            item[16..24].copy_from_slice(&0u64.to_le_bytes());
            v.store.insert(sv, k, &item).unwrap();
        });
        let used = s.v.statfs().1;
        let log = s.repair(RepairOptions::default());
        assert!(log.after.ok(), "{}: {log:#?}", s.ctx);
        assert!(log.after.pending.is_empty(), "{}: {log:#?}", s.ctx);
        assert_eq!(s.v.getattr(s.f).unwrap().blocks, 0, "{}", s.ctx);
        assert!(s.v.statfs().1 < used, "{}", s.ctx);
        assert_eq!(done(&s.repair(RepairOptions::default())), 0, "{}", s.ctx);
    }
}
