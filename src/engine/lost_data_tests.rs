// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Extents of kind 3 in all calls (REPAIR 5): lost data is never shown as zeros or as
//! good data, and a block of it goes only as a whole.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::send::SendOptions;
use super::store::Class;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;
const B: u64 = BLOCK as u64;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;

/// File blocks `[a, z)` of `f` become lost ones.
fn lose(v: &mut Vol, f: InodeRef, a: u64, z: u64) {
    v.sync().unwrap();
    v.txn_now(Class::Giving, |v| {
        let mut i = v.inode(f.ino)?;
        v.uninline(f.ino, &mut i)?;
        i.blocks -= v.punch(f.ino, a, z)?;
        let e = FileExtent::lost(z - a, v.store.txn_gen());
        let k = Key::new(f.ino, T_EXTENT_DATA, a * B);
        v.store.insert(SV, k, &e.encode())?;
        v.put_inode(f.ino, &mut i)
    })
    .unwrap();
}

/// A file of `size` bytes with the content 7, in which these blocks are lost.
fn file(v: &mut Vol, name: &str, size: usize, lost: (u64, u64)) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name.as_bytes(), 0o644).unwrap();
    v.write_at(f, 0, &vec![7; size]).unwrap();
    lose(v, f, lost.0, lost.1);
    f
}

/// What each block of the file has in its first byte; `None`: it is lost.
fn blocks(v: &mut Vol, f: InodeRef) -> Vec<Option<u8>> {
    let size = v.getattr(f).unwrap().size;
    let mut out = Vec::new();
    for b in 0..size.div_ceil(B) {
        let mut buf = [0; BLOCK];
        out.push(match v.read_at(f, b * B, &mut buf) {
            Ok(n) => {
                assert_eq!(n as u64, B.min(size - b * B));
                assert!(buf[..n].iter().all(|x| *x == buf[0]), "block {b}");
                Some(buf[0])
            }
            Err(e) => {
                assert_eq!(e, NxfsError::Io, "block {b}");
                None
            }
        });
    }
    out
}

/// Nothing is wrong but the lost data, in this many places.
fn only_lost(v: &mut Vol, places: usize, ctx: &str) {
    let r = v.check();
    let lost = |p: &&alloc::string::String| p.contains(": lost data, bytes ");
    assert_eq!(
        r.problems.iter().filter(lost).count(),
        places,
        "{ctx}: {r:#?}"
    );
    assert_eq!(r.problems.len(), places, "{ctx}: {:#?}", r.problems);
}

const L: Option<u8> = None;
const S: Option<u8> = Some(7);
const Z: Option<u8> = Some(0);
const N: Option<u8> = Some(9);

#[test]
fn reading_lost_data_fails_everywhere() {
    let mut v = vol(4096, 1024);
    let f = file(&mut v, "f", 6 * BLOCK, (2, 4));
    assert_eq!(blocks(&mut v, f), [S, S, L, L, S, S]);
    only_lost(&mut v, 1, "");
    // (The inode counts what is mapped.)
    assert_eq!(v.getattr(f).unwrap().blocks, 4);
    let names = v.check().notes;
    assert!(names.iter().any(|n| n.contains("/f (")), "{names:?}");
    let mut buf = vec![0; 6 * BLOCK];
    assert_eq!(v.read_at(f, 0, &mut buf), Err(NxfsError::Io));
    assert_eq!(v.read_at(f, 3 * B + 5, &mut buf[..9]), Err(NxfsError::Io));
    assert_eq!(v.read_at(f, 4 * B, &mut buf), Ok(2 * BLOCK));
    let s = v.snapshot(b"s", true).unwrap();
    let mut out = Vec::new();
    let sent = v.send(s, None, &SendOptions::new(), &mut out);
    assert_eq!(sent, Err(NxfsError::Io));
    let dev = v.unmount().unwrap();
    let mut sc = BootScratch::new();
    let boot = BootVolume::open(&dev, &mut sc).unwrap();
    let at = boot.lookup(b"/f", &mut sc).unwrap();
    for b in 0..6 {
        let r = boot.read(&at, b * B, &mut buf[..BLOCK], &mut sc);
        match b {
            2 | 3 => assert_eq!(r, Err(NxfsError::Io), "block {b}"),
            _ => assert_eq!(r, Ok(BLOCK), "block {b}"),
        }
    }
}

#[test]
fn a_lost_block_is_written_only_as_a_whole() {
    let mut v = vol(4096, 1024);
    let size = 5 * BLOCK + 100;
    let f = file(&mut v, "f", size, (1, 6));
    let all = [S, L, L, L, L, L];
    for (at, len) in [
        (B + 1, BLOCK - 1),
        (B, BLOCK - 1),
        (3, 2 * BLOCK),
        (5 * B, 99),
        (5 * B + 1, BLOCK),
        (size as u64, 1),
    ] {
        assert_eq!(v.write_at(f, at, &vec![9; len]), Err(NxfsError::Io));
        assert_eq!(blocks(&mut v, f), all, "{at}, {len}");
        assert_eq!(v.getattr(f).unwrap().size, size as u64);
    }
    only_lost(&mut v, 1, "");
    v.write_at(f, 3 * B, &[9; BLOCK]).unwrap();
    assert_eq!(blocks(&mut v, f), [S, L, L, N, L, L]);
    only_lost(&mut v, 2, "cut in the middle");
    // The last one: up to the end of the file.
    v.write_at(f, 5 * B, &[9; 100]).unwrap();
    assert_eq!(blocks(&mut v, f), [S, L, L, N, L, N]);
    v.write_at(f, B, &[9; 4 * BLOCK]).unwrap();
    assert_eq!(blocks(&mut v, f), [S, N, N, N, N, N]);
    clean(&mut v);
}

/// All of a small file is written anew, also where it can be inside the inode's items.
#[test]
fn a_small_lost_file_can_be_written_anew() {
    for inline in [false, true] {
        let mut v = vol(4096, 1024);
        v.set_inline(inline);
        let f = file(&mut v, "f", 300, (0, 1));
        assert_eq!(v.write_at(f, 0, &[9; 299]), Err(NxfsError::Io));
        assert_eq!(v.write_at(f, 300, &[9; 20]), Err(NxfsError::Io));
        v.write_at(f, 0, &[9; 300]).unwrap();
        assert_eq!(blocks(&mut v, f), [N]);
        clean(&mut v);
        lose(&mut v, f, 0, 1);
        v.truncate(f, 0).unwrap();
        v.write_at(f, 0, &[9; 20]).unwrap();
        assert_eq!(blocks(&mut v, f), [N]);
        clean(&mut v);
    }
}

#[test]
fn a_file_with_lost_data_gets_shorter_and_longer() {
    let mut v = vol(4096, 1024);
    let f = file(&mut v, "f", 8 * BLOCK, (2, 8));
    v.truncate(f, 5 * B + 9).unwrap();
    assert_eq!(blocks(&mut v, f), [S, S, L, L, L, L]);
    only_lost(&mut v, 1, "shorter");
    v.truncate(f, 9 * B).unwrap();
    assert_eq!(blocks(&mut v, f), [S, S, L, L, L, L, Z, Z, Z]);
    v.write_at(f, 10 * B, &[9; 5]).unwrap();
    assert_eq!(blocks(&mut v, f)[..7], [S, S, L, L, L, L, Z]);
    only_lost(&mut v, 1, "longer");
    v.truncate(f, 2 * B).unwrap();
    clean(&mut v);
    // Any length, and no room is needed for it.
    v.truncate(f, 1 << 45).unwrap();
    lose(&mut v, f, 2, 1 << 33);
    only_lost(&mut v, 1, "long");
    v.truncate(f, 1 << 40).unwrap();
    only_lost(&mut v, 1, "long");
    let root = v.root().unwrap();
    v.unlink(root, b"f").unwrap();
    v.reclaim(u64::MAX).unwrap();
    clean(&mut v);
}

#[test]
fn holes_and_reserved_space_in_lost_data() {
    let mut v = vol(4096, 1024);
    let f = file(&mut v, "f", 7 * BLOCK + 50, (1, 8));
    let lost = [S, L, L, L, L, L, L, L];
    for mode in [
        PUNCH,
        FALLOC_ZERO_RANGE,
        FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
    ] {
        for (at, len) in [
            (B + 9, 3 * B),
            (B, 3 * B + 9),
            (2 * B + 1, 5),
            (6 * B, B + 49),
        ] {
            let ctx = format!("{mode:x}, {at}, {len}");
            assert_eq!(v.fallocate(f, mode, at, len), Err(NxfsError::Io), "{ctx}");
            assert_eq!(blocks(&mut v, f), lost, "{ctx}");
        }
    }
    only_lost(&mut v, 1, "");
    // Space is reserved around it.
    v.fallocate(f, 0, 0, 10 * B).unwrap();
    assert_eq!(blocks(&mut v, f), [S, L, L, L, L, L, L, L, Z, Z]);
    v.truncate(f, 7 * B + 50).unwrap();
    assert_eq!(v.seek_data(f, 0), Ok(0));
    assert_eq!(v.seek_data(f, B + 3), Ok(B + 3));
    assert_eq!(v.seek_hole(f, 0), Ok(7 * B + 50));
    v.fallocate(f, PUNCH, 2 * B, B).unwrap();
    assert_eq!(v.seek_hole(f, 0), Ok(2 * B));
    assert_eq!(v.seek_data(f, 2 * B), Ok(3 * B));
    v.fallocate(f, FALLOC_ZERO_RANGE, 4 * B, B).unwrap();
    // To the end of the file is all of the last block.
    v.fallocate(f, PUNCH, 7 * B, 50).unwrap();
    assert_eq!(blocks(&mut v, f), [S, L, Z, L, Z, L, L, Z]);
    only_lost(&mut v, 3, "");
    v.fallocate(f, PUNCH, B, 6 * B).unwrap();
    clean(&mut v);
}

#[test]
fn lost_data_is_not_cloned() {
    let mut v = vol(4096, 1024);
    let from = file(&mut v, "from", 6 * BLOCK, (2, 4));
    let root = v.root().unwrap();
    let to = v.create(root, b"to", 0o644).unwrap();
    v.write_at(to, 0, &[9; 6 * BLOCK]).unwrap();
    // As far as it is there.
    assert_eq!(v.clone_range(from, 0, to, 0, 6 * B), Ok(2 * B));
    assert_eq!(blocks(&mut v, to), [S, S, N, N, N, N]);
    assert_eq!(
        v.clone_range(from, 2 * B, to, 2 * B, 4 * B),
        Err(NxfsError::Io)
    );
    assert_eq!(v.clone_range(from, 3 * B + 1, to, 1, 9), Err(NxfsError::Io));
    assert_eq!(blocks(&mut v, to), [S, S, N, N, N, N]);
    only_lost(&mut v, 1, "");
    // Onto it.
    assert_eq!(v.clone_range(to, 3 * B, from, 3 * B, B), Ok(B));
    assert_eq!(v.clone_range(to, 4 * B, from, 2 * B, 9), Err(NxfsError::Io));
    assert_eq!(blocks(&mut v, from), [S, S, L, N, S, S]);
    assert_eq!(v.clone_range(to, 2 * B, from, 2 * B, B), Ok(B));
    clean(&mut v);
}

/// Each block of the model: what all of its bytes are, or it is lost.
#[derive(Clone)]
struct Model {
    bytes: Vec<u8>,
    lost: Vec<bool>,
}

impl Model {
    fn resize(&mut self, size: usize) {
        self.bytes.resize(size, 0);
        self.lost.resize(size.div_ceil(BLOCK), false);
    }

    /// `[from, to)` is written, or set to zeros. `false`: it has a part of a lost block.
    fn put(&mut self, from: usize, to: usize, x: u8, grow: bool) -> bool {
        let size = self.bytes.len();
        let end = if grow { to } else { to.min(size) };
        if from >= end {
            return true;
        }
        for b in from / BLOCK..end.div_ceil(BLOCK) {
            let whole = from <= b * BLOCK && end >= size.min((b + 1) * BLOCK);
            if self.lost.get(b) == Some(&true) && !whole {
                return false;
            }
        }
        if end > size {
            self.resize(end);
        }
        self.lost[from / BLOCK..end.div_ceil(BLOCK)].fill(false);
        self.bytes[from..end].fill(x);
        true
    }

    fn same(&self, v: &mut Vol, tree: u64, f: InodeRef, ctx: &str) {
        let mut buf = [0; BLOCK];
        for (b, lost) in self.lost.iter().enumerate() {
            let want = &self.bytes[b * BLOCK..self.bytes.len().min((b + 1) * BLOCK)];
            match v.read_at_in(tree, f, (b * BLOCK) as u64, &mut buf) {
                Err(e) => assert!(*lost && e == NxfsError::Io, "{ctx}: block {b}: {e:?}"),
                Ok(n) => {
                    assert!(!lost, "{ctx}: block {b} is not lost any more");
                    assert!(buf[..n] == *want, "{ctx}: block {b}");
                }
            }
        }
    }
}

/// Calls at random on files with lost blocks, against a model.
#[test]
fn random_calls_on_lost_data_match_a_model() {
    let (mut refused, mut done, mut cloned) = (0, 0, 0);
    for seed in 0..60u64 {
        let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 1) | 1;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut v = vol(8192, 1024);
        v.set_inline(seed % 2 == 0);
        if seed % 3 == 0 {
            v.set_reclaim_items_per_txn(4).unwrap();
        }
        if seed % 4 == 1 {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 40,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let mut files = Vec::new();
        for name in [b"a", b"b"] {
            let f = v.create(root, name, 0o644).unwrap();
            v.set_compression(f, seed % 5 == 2).unwrap();
            let none = Model {
                bytes: Vec::new(),
                lost: Vec::new(),
            };
            files.push((f, none));
        }
        let mut snaps: Vec<(u64, InodeRef, Model)> = Vec::new();
        for step in 0..100u64 {
            let a = below(2) as usize;
            let (f, mut m) = files[a].clone();
            let size = m.bytes.len() as u64;
            let odd = |b: &mut dyn FnMut(u64) -> u64| if b(2) == 0 { b(B) } else { 0 };
            let off = below(20) * B + odd(&mut below);
            let len = 1 + match below(3) {
                0 => below(100),
                1 => below(6 * B),
                _ => (1 + below(6)) * B - 1,
            };
            let end = (off + len) as usize;
            let what = below(9);
            let ctx = format!("seed {seed}, step {step}, call {what} at {off}, {len} of {size}");
            let fill = step as u8 + 1;
            let (r, ok) = match what {
                0..=1 => {
                    let r = v.write_at(f, off, &vec![fill; len as usize]).map(|n| {
                        assert_eq!(n as u64, len, "{ctx}");
                    });
                    (r, m.put(off as usize, end, fill, true))
                }
                2 => {
                    let r = v.truncate(f, off);
                    m.resize(off as usize);
                    (r, true)
                }
                3 => {
                    let r = v.fallocate(f, PUNCH, off, len);
                    (r, m.put(off as usize, end, 0, false))
                }
                4 => {
                    let r = v.fallocate(f, FALLOC_ZERO_RANGE, off, len);
                    let ok = m.put(off as usize, end, 0, false);
                    m.resize(m.bytes.len().max(end));
                    (r, ok)
                }
                5 => {
                    let r = v.fallocate(f, 0, off, len);
                    m.resize(m.bytes.len().max(end));
                    (r, true)
                }
                6 if size > 0 => {
                    // Something is lost.
                    let from = below(size.div_ceil(B));
                    let to = (from + 1 + below(4)).min(size.div_ceil(B));
                    lose(&mut v, f, from, to);
                    m.lost[from as usize..to as usize].fill(true);
                    (Ok(()), true)
                }
                7 if snaps.len() < 3 => {
                    let id = v.snapshot(format!("s{step}").as_bytes(), true).unwrap();
                    snaps.push((id, f, m.clone()));
                    (Ok(()), true)
                }
                8 => {
                    let (to, mut t) = files[1 - a].clone();
                    let at = below(20) * B + if off.is_multiple_of(B) { 0 } else { below(B) };
                    let n = v.clone_range(f, off, to, at, len);
                    let from = |n: u64| (off / B) as usize..(off + n).div_ceil(B) as usize;
                    let all = len.min(size.saturating_sub(off));
                    let got = *n.as_ref().unwrap_or(&0);
                    cloned += u64::from(got > 0 && got < all);
                    if got > 0 {
                        assert!(!m.lost[from(got)].iter().any(|l| *l), "{ctx}");
                        let bytes = m.bytes[off as usize..(off + got) as usize].to_vec();
                        assert!(t.put(at as usize, (at + got) as usize, 0, true), "{ctx}");
                        t.bytes[at as usize..(at + got) as usize].copy_from_slice(&bytes);
                    }
                    if got < all {
                        let hit = m.lost[from(all)].iter().any(|l| *l);
                        let mut rest = t.clone();
                        let (a, z) = (at + got, at + all);
                        let whole = rest.put(a as usize, z as usize, 0, true);
                        assert!(hit || !whole, "{ctx}: {n:?}");
                        assert!(got > 0 || n == Err(NxfsError::Io), "{ctx}: {n:?}");
                    }
                    files[1 - a].1 = t;
                    (Ok(()), true)
                }
                _ => continue,
            };
            match ok {
                true => assert_eq!(r, Ok(()), "{ctx}"),
                false => assert_eq!(r, Err(NxfsError::Io), "{ctx}"),
            }
            if ok {
                files[a].1 = m;
                done += 1;
            } else {
                refused += 1;
            }
            for (f, m) in &files {
                assert_eq!(v.getattr(*f).unwrap().size, m.bytes.len() as u64, "{ctx}");
                m.same(&mut v, FIRST_SUBVOL, *f, &ctx);
            }
            if step % 25 == 24 {
                v.sync().unwrap();
                let r = v.check();
                let lost = |p: &alloc::string::String| p.contains(": lost data, bytes ");
                assert!(r.problems.iter().all(lost), "{ctx}: {:#?}", r.problems);
                let any = files.iter().any(|(_, m)| m.lost.contains(&true))
                    || snaps.iter().any(|(_, _, m)| m.lost.contains(&true));
                assert!(!any || !r.problems.is_empty(), "{ctx}");
            }
        }
        let mut v = Volume::mount(v.unmount().unwrap(), false, (5, 0)).unwrap();
        let ctx = format!("seed {seed}, mounted again");
        for (f, m) in &files {
            m.same(&mut v, FIRST_SUBVOL, *f, &ctx);
        }
        for (id, f, m) in &snaps {
            m.same(&mut v, *id, *f, &ctx);
        }
        // A repair leaves it alone.
        let log = v.repair(RepairOptions::default()).unwrap();
        super::repair_lost_tests::assert_idle(&log, &ctx);
        for (f, m) in &files {
            m.same(&mut v, FIRST_SUBVOL, *f, &ctx);
        }
        for (id, ..) in &snaps {
            v.delete_subvol(*id).unwrap();
        }
        for name in [b"a", b"b"] {
            v.unlink(root, name).unwrap();
        }
        v.reclaim(u64::MAX).unwrap();
        clean(&mut v);
        assert!(v.extent_maps().data_extents.is_empty(), "{ctx}");
    }
    assert!(
        refused > 100 && done > 2000 && cloned > 10,
        "{refused} {done} {cloned}"
    );
}
