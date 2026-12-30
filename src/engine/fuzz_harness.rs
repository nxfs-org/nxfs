// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Fuzz entry points (docs/TESTING.md 2), shared by the cargo-fuzz
//! targets in `fuzz/` (coverage-guided, nightly) and by bounded seeded runs
//! in the normal test suite (`fuzz_harness_tests`), so CI exercises the same
//! code on stable.
//!
//! - [`mount_mutated_image`]: input bytes patch a populated volume's nodes,
//!   commit slots and labels (checksums resealed unless the input says not
//!   to), then the image is mounted read-only and read-write, fsck-checked,
//!   read in full and written to. Any outcome but a panic, a hang or an
//!   unbounded allocation is fine.
//! - [`run_op_sequence`]: input bytes become namespace, data and xattr calls
//!   checked against an in-memory model, with remounts. Any divergence from
//!   the model, or an fsck problem, panics.
//!
//! Only built for tests or with `test-internals` on hosted targets.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use std::sync::OnceLock;

use super::format::{RING_SLOTS, label_blocks, slot_blocks};
use super::fs::{FALLOC_KEEP_SIZE, InodeRef, Volume};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk, crc32c};

const UUID: [u8; 16] = [0x5a; 16];
const HKEY: [u8; 16] = [0x11; 16];
const S_IFMT: u32 = 0o170_000;
const S_IFLNK: u32 = 0o120_000;

/// Sparse in-memory device; cloning copies only written blocks.
#[derive(Clone)]
pub struct SparseDisk {
    total: u64,
    blocks: BTreeMap<u64, Box<[u8; BLOCK_SIZE]>>,
}

impl SparseDisk {
    pub fn new(total: u64) -> Self {
        Self {
            total,
            blocks: BTreeMap::new(),
        }
    }
}

impl BlockDevice for SparseDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if b >= self.total {
            return Err(5);
        }
        match self.blocks.get(&b) {
            Some(d) => buf.copy_from_slice(&d[..]),
            None => buf.fill(0),
        }
        Ok(())
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if b >= self.total {
            return Err(5);
        }
        self.blocks.insert(b, Box::new(*buf));
        Ok(())
    }
    fn total_blocks(&self) -> u64 {
        self.total
    }
}

struct Base {
    img: SparseDisk,
    nodes: Vec<u64>,
    meta: Vec<u64>,
    total: u64,
}

fn base() -> &'static Base {
    static BASE: OnceLock<Base> = OnceLock::new();
    BASE.get_or_init(build_base)
}

/// A volume with every kind of item the engine writes: directories, data
/// extents, a hard link, a symlink, small and large xattrs, preallocation,
/// LZ4 extents and a writable snapshot that diverged.
fn build_base() -> Base {
    let mut v = Volume::format_lz4(SparseDisk::new(2048), UUID, HKEY, (1000, 0), 512).unwrap();
    let r = v.root().unwrap();
    let d = v.mkdir(r, b"d", 0o755).unwrap();
    let x = v.create(d, b"x", 0o644).unwrap();
    v.write_at(x, 0, &vec![1u8; 20_000]).unwrap();
    let a = v.create(r, b"a", 0o644).unwrap();
    v.write_at(a, 4096, &vec![2u8; 9_000]).unwrap();
    v.link(a, d, b"a2").unwrap();
    v.symlink(r, b"s", b"d/x").unwrap();
    v.set_xattr(r, b"user.root", &[7u8; 100], 0).unwrap();
    v.set_xattr(a, b"user.big", &[8u8; 9000], 0).unwrap();
    v.set_xattr(a, b"user.small", b"s", 0).unwrap();
    let b = v.create(r, b"b", 0o644).unwrap();
    v.truncate(b, 70_000).unwrap();
    v.fallocate(b, FALLOC_KEEP_SIZE, 0, 40 * 4096).unwrap();
    let z = v.create(r, b"z", 0o644).unwrap();
    v.set_compression(z, true).unwrap();
    v.write_at(z, 0, &vec![3u8; 60_000]).unwrap();
    v.snapshot(b"snap", false).unwrap();
    v.write_at(a, 0, &[6u8; 5000]).unwrap();
    let mut nodes = Vec::new();
    for t in super::fsck::tree_ids(&mut v.store).unwrap() {
        v.store
            .walk(t, &mut |blk, _| {
                nodes.push(blk);
                Ok(())
            })
            .unwrap();
    }
    nodes.sort_unstable();
    nodes.dedup();
    let total = v.store.committed.total_blocks;
    let mut meta: Vec<u64> = (0..RING_SLOTS)
        .flat_map(|i| slot_blocks(total, i))
        .collect();
    meta.extend(label_blocks(total));
    Base {
        img: v.into_dev(),
        nodes,
        meta,
        total,
    }
}

impl super::relink::Blocks for SparseDisk {
    fn get(&mut self, block: u64) -> Option<[u8; BLOCK_SIZE]> {
        let mut b = [0; BLOCK_SIZE];
        self.read_block(block, &mut b).ok().map(|()| b)
    }
    fn set(&mut self, block: u64, b: &[u8; BLOCK_SIZE]) {
        self.blocks.insert(block, Box::new(*b));
    }
}

/// Patch the base image as `data` says, then mount and use it. Each 6-byte
/// record is `[kind, idx_lo, idx_hi, pos_lo, pos_hi, value]`: `kind & 7`
/// picks a tree node (0..=5), a commit slot (6) or a label (7); bit 3 XORs
/// instead of storing `value`; bit 6 leaves the checksum stale. With bit 5 in the
/// first record, the parents keep the old CRCs of their nodes: then a changed node
/// is refused as a write that got lost.
pub fn mount_mutated_image(data: &[u8]) {
    let b = base();
    let mut img = b.img.clone();
    let mut touched: Vec<(u64, bool, bool)> = Vec::new();
    for rec in data.as_chunks::<6>().0.iter().take(32) {
        let kind = rec[0];
        let idx = u16::from_le_bytes([rec[1], rec[2]]) as usize;
        let pos = u16::from_le_bytes([rec[3], rec[4]]) as usize % BLOCK_SIZE;
        let node = kind & 7 < 6;
        let blk = if node {
            b.nodes[idx % b.nodes.len()]
        } else {
            b.meta[idx % b.meta.len()]
        };
        let block = img
            .blocks
            .entry(blk)
            .or_insert_with(|| Box::new([0u8; BLOCK_SIZE]));
        if kind & 8 != 0 {
            block[pos] ^= rec[5];
        } else {
            block[pos] = rec[5];
        }
        let stale = kind & 0x40 != 0;
        if let Some(t) = touched.iter_mut().find(|t| t.0 == blk) {
            t.2 |= stale;
        } else {
            touched.push((blk, node, stale));
        }
    }
    for (blk, node, stale) in touched {
        if stale {
            continue;
        }
        let block = img.blocks.get_mut(&blk).expect("touched block");
        if node {
            let c = crc32c(&block[8..]);
            block[4..8].copy_from_slice(&c.to_le_bytes());
        } else {
            let c = crc32c(&block[..BLOCK_SIZE - 4]);
            block[BLOCK_SIZE - 4..].copy_from_slice(&c.to_le_bytes());
        }
    }
    if data.first().is_none_or(|k| k & 0x20 == 0) {
        super::relink::relink_disk(&mut img, b.total);
    }
    if let Ok(mut v) = Volume::mount(img.clone(), true, (9000, 0)) {
        let _ = v.check();
        read_everything(&mut v);
    }
    if let Ok(mut v) = Volume::mount(img, false, (9000, 0)) {
        let _ = v.check();
        read_everything(&mut v);
        if let Ok(r) = v.root()
            && let Ok(f) = v.create(r, b"fuzz-new", 0o644)
        {
            let _ = v.write_at(f, 0, &[0x5a; 5000]);
        }
        let _ = v.reclaim(16);
        let _ = v.check();
        let _ = v.unmount();
    }
}

/// Read every subvolume's tree: attributes, data (bounded per file), xattrs
/// and symlink targets. Bounded even on a corrupted image whose directory
/// cookies do not advance.
fn read_everything<D: BlockDevice>(v: &mut Volume<D>) {
    let Ok(svs) = v.list_subvols() else {
        read_tree(v);
        return;
    };
    for sv in svs.iter().take(8) {
        if sv.deleting || v.select_subvol(sv.id).is_err() {
            continue;
        }
        read_tree(v);
    }
}

fn read_tree<D: BlockDevice>(v: &mut Volume<D>) {
    let Ok(root) = v.root() else { return };
    let mut dirs = vec![(root, 0u32)];
    let mut budget = 2_000u32;
    let mut buf = vec![0u8; 64 * 1024];
    while let Some((d, depth)) = dirs.pop() {
        let mut cookie = 0;
        while let Ok(ents) = v.readdir(d, cookie, 64) {
            if ents.is_empty() {
                break;
            }
            let mut advanced = false;
            for e in ents {
                if budget == 0 {
                    return;
                }
                budget -= 1;
                advanced |= e.next > cookie;
                cookie = cookie.max(e.next);
                let Ok(r) = v.lookup(d, &e.name) else {
                    continue;
                };
                let Ok(a) = v.getattr(r) else { continue };
                let _ = v.list_xattr(r).map(|names| {
                    for n in names.iter().take(16) {
                        let _ = v.get_xattr(r, n);
                    }
                });
                if a.is_dir() {
                    if depth < 16 {
                        dirs.push((r, depth + 1));
                    }
                } else if a.mode & S_IFMT == S_IFLNK {
                    let _ = v.readlink(r);
                } else {
                    let mut off = 0u64;
                    while off < a.size.min(1 << 20) {
                        match v.read_at(r, off, &mut buf) {
                            Ok(n) if n > 0 => off += n as u64,
                            _ => break,
                        }
                    }
                }
            }
            if !advanced {
                break;
            }
        }
    }
}

const NAMES: [&str; 9] = ["a", "b", "c", "d", "e", "d/a", "d/b", "e/a", "e/f"];

#[derive(Clone, Debug, PartialEq)]
enum Ent {
    File {
        data: Vec<u8>,
        xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
    },
    Dir,
}

type Model = BTreeMap<&'static str, Ent>;

fn parent(p: &str) -> Option<&str> {
    p.split_once('/').map(|(d, _)| d)
}

fn parent_ok(m: &Model, p: &str) -> bool {
    parent(p).is_none_or(|d| matches!(m.get(d), Some(Ent::Dir)))
}

fn split<D: BlockDevice>(v: &mut Volume<D>, p: &str) -> Option<(InodeRef, Vec<u8>)> {
    let root = v.root().unwrap();
    match p.split_once('/') {
        Some((d, n)) => Some((v.lookup(root, d.as_bytes()).ok()?, n.as_bytes().to_vec())),
        None => Some((root, p.as_bytes().to_vec())),
    }
}

fn file<D: BlockDevice>(v: &mut Volume<D>, p: &str) -> InodeRef {
    let (d, n) = split(v, p).expect("parent of a model file");
    v.lookup(d, &n).unwrap()
}

/// Compare the volume's whole namespace, contents and xattrs with the model.
fn assert_matches<D: BlockDevice>(v: &mut Volume<D>, m: &Model, ctx: &str) {
    let mut got = Model::new();
    for &p in NAMES.iter() {
        let Some((d, n)) = split(v, p) else { continue };
        let Ok(r) = v.lookup(d, &n) else { continue };
        let a = v.getattr(r).unwrap();
        if a.is_dir() {
            got.insert(p, Ent::Dir);
        } else {
            let mut data = vec![0u8; a.size as usize];
            assert_eq!(v.read_at(r, 0, &mut data).unwrap(), data.len(), "{ctx}");
            let mut xattrs = BTreeMap::new();
            for name in v.list_xattr(r).unwrap() {
                let val = v.get_xattr(r, &name).unwrap();
                xattrs.insert(name, val);
            }
            got.insert(p, Ent::File { data, xattrs });
        }
    }
    // Nothing outside the name pool exists.
    let root = v.root().unwrap();
    let mut seen = 0;
    for &p in NAMES.iter() {
        if parent(p).is_none() && got.contains_key(p) {
            seen += 1;
        }
    }
    assert_eq!(
        v.readdir(root, 0, 64).unwrap().len(),
        seen,
        "{ctx}: root entries"
    );
    assert!(got == *m, "{ctx}: volume differs from model");
    let r = v.check();
    assert!(r.ok(), "{ctx}: fsck: {:#?}", r.problems);
}

/// Run the calls `data` encodes (4 bytes each) against a fresh volume and
/// the model; panics on any divergence.
pub fn run_op_sequence(data: &[u8]) {
    let mut v = Volume::format_with(MemoryDisk::new(2048), UUID, HKEY, (1000, 0), 512).unwrap();
    let mut m = Model::new();
    for (i, rec) in data.as_chunks::<4>().0.iter().take(96).enumerate() {
        let (op, x, y, z) = (rec[0] % 12, rec[1], rec[2], rec[3]);
        let p = NAMES[x as usize % NAMES.len()];
        let q = NAMES[y as usize % NAMES.len()];
        let ctx = alloc::format!("op {i} ({op}, {p}, {q}, {z})");
        v.set_now((2000 + i as u64, 0)).unwrap();
        match op {
            0 | 1 => {
                let ok = parent_ok(&m, p) && !m.contains_key(p);
                let res = split(&mut v, p).map(|(d, n)| {
                    if op == 0 {
                        v.create(d, &n, 0o644).map(|_| ())
                    } else {
                        v.mkdir(d, &n, 0o755).map(|_| ())
                    }
                });
                let done = matches!(res, Some(Ok(())));
                assert_eq!(done, ok, "{ctx}: create/mkdir");
                if ok {
                    let e = if op == 0 {
                        Ent::File {
                            data: Vec::new(),
                            xattrs: BTreeMap::new(),
                        }
                    } else {
                        Ent::Dir
                    };
                    m.insert(p, e);
                }
            }
            2 => {
                let Some(Ent::File { data, .. }) = m.get_mut(p) else {
                    continue;
                };
                let off = y as usize * 509;
                let len = z as usize * 97 + 1;
                let f = file(&mut v, p);
                let byte = (i as u8).wrapping_add(1);
                v.write_at(f, off as u64, &vec![byte; len]).unwrap();
                if data.len() < off + len {
                    data.resize(off + len, 0);
                }
                data[off..off + len].fill(byte);
            }
            3 => {
                let Some(Ent::File { data, .. }) = m.get_mut(p) else {
                    continue;
                };
                let size = u16::from_le_bytes([y, z]) as usize * 7;
                let f = file(&mut v, p);
                v.truncate(f, size as u64).unwrap();
                data.resize(size, 0);
            }
            4 | 5 => {
                let want_file = op == 4;
                let ok = match m.get(p) {
                    Some(Ent::File { .. }) => want_file,
                    Some(Ent::Dir) => !want_file && !m.keys().any(|k| parent(k) == Some(p)),
                    None => false,
                };
                let res = split(&mut v, p).map(|(d, n)| {
                    if want_file {
                        v.unlink(d, &n)
                    } else {
                        v.rmdir(d, &n)
                    }
                });
                assert_eq!(matches!(res, Some(Ok(()))), ok, "{ctx}: unlink/rmdir");
                if ok {
                    m.remove(p);
                }
            }
            6 => {
                // Rename a file onto an absent name or another file.
                if p == q
                    || !matches!(m.get(p), Some(Ent::File { .. }))
                    || !parent_ok(&m, q)
                    || matches!(m.get(q), Some(Ent::Dir))
                {
                    continue;
                }
                let (da, na) = split(&mut v, p).unwrap();
                let (db, nb) = split(&mut v, q).unwrap();
                v.rename(da, &na, db, &nb, 0).unwrap();
                let e = m.remove(p).unwrap();
                m.insert(q, e);
            }
            7 => {
                let Some(Ent::File { xattrs, .. }) = m.get_mut(p) else {
                    continue;
                };
                let name = alloc::format!("user.k{}", y % 4).into_bytes();
                let val = vec![z; (z as usize % 8) * 700];
                let f = file(&mut v, p);
                v.set_xattr(f, &name, &val, 0).unwrap();
                xattrs.insert(name, val);
            }
            8 => {
                let Some(Ent::File { xattrs, .. }) = m.get_mut(p) else {
                    continue;
                };
                let name = alloc::format!("user.k{}", y % 4).into_bytes();
                let f = file(&mut v, p);
                let res = v.remove_xattr(f, &name);
                assert_eq!(
                    res.is_ok(),
                    xattrs.remove(&name).is_some(),
                    "{ctx}: removexattr"
                );
            }
            9 => {
                // Punch or zero a range (size unchanged).
                let Some(Ent::File { data, .. }) = m.get_mut(p) else {
                    continue;
                };
                let off = y as usize * 509;
                let len = z as usize * 211 + 1;
                let f = file(&mut v, p);
                let mode = if i % 2 == 0 {
                    FALLOC_KEEP_SIZE | super::fs::FALLOC_PUNCH_HOLE
                } else {
                    FALLOC_KEEP_SIZE | super::fs::FALLOC_ZERO_RANGE
                };
                v.fallocate(f, mode, off as u64, len as u64).unwrap();
                let end = (off + len).min(data.len());
                if off < end {
                    data[off..end].fill(0);
                }
            }
            10 => {
                v = Volume::mount(v.into_dev(), false, (3000 + i as u64, 0)).unwrap();
                assert_matches(&mut v, &m, &ctx);
            }
            _ => {
                let _ = v.reclaim(1 + z as u64 % 8);
            }
        }
    }
    assert_matches(&mut v, &m, "end");
    let mut v = Volume::mount(v.into_dev(), false, (9000, 0)).unwrap();
    assert_matches(&mut v, &m, "after final remount");
}

/// Fuzz entry point for `Volume::receive`: feeds arbitrary bytes (and mutated
/// copies of a valid send stream) into `receive`. Must never panic and must
/// leave the destination volume `fsck`-clean.
pub fn receive_fuzzed_stream(data: &[u8]) {
    static SAMPLE_STREAM: OnceLock<Vec<u8>> = OnceLock::new();
    let sample = SAMPLE_STREAM.get_or_init(|| {
        let mut src = Volume::format_with(
            SparseDisk::new(2048),
            [0x61; 16],
            [0x62; 16],
            (1000, 0),
            512,
        )
        .unwrap();
        let r = src.root().unwrap();
        let d = src.mkdir(r, b"d", 0o755).unwrap();
        let f = src.create(d, b"f", 0o644).unwrap();
        src.write_at(f, 0, &[0x42; 5000]).unwrap();
        src.set_xattr(f, b"nex.k", b"v", 0).unwrap();
        let s1 = src.snapshot(b"s1", true).unwrap();
        let mut out = Vec::new();
        src.send(
            s1,
            None,
            &super::send::SendOptions::new().with_lz4(true),
            &mut out,
        )
        .unwrap();
        out
    });

    let mut dst = Volume::format_with(SparseDisk::new(2048), UUID, HKEY, (2000, 0), 512).unwrap();
    // 1. Feed raw fuzz bytes directly.
    let mut raw = data;
    let _ = dst.receive(&mut raw, &super::send::ReceiveOptions::new());
    let rep = dst.check();
    assert!(rep.ok(), "fsck after raw fuzz stream: {:#?}", rep.problems);

    // 2. Patch a valid stream using `data` as (offset, xor) pairs and feed it.
    if !data.is_empty() {
        let mut mutated = sample.clone();
        for pair in data.as_chunks::<3>().0.iter().take(16) {
            let pos = usize::from(u16::from_le_bytes([pair[0], pair[1]])) % mutated.len();
            mutated[pos] ^= pair[2];
        }
        let mut slice = mutated.as_slice();
        let _ = dst.receive(
            &mut slice,
            &super::send::ReceiveOptions::new().with_name(b"mut".to_vec()),
        );
        let rep = dst.check();
        assert!(
            rep.ok(),
            "fsck after mutated fuzz stream: {:#?}",
            rep.problems
        );
    }
}
