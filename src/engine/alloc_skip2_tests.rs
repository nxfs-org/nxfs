// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! As `alloc_skip_tests`, on more kinds of volumes (locality, LZ4, inline
//! data, encryption, a larger one, pools whose members change) and with calls
//! and transactions that allocate and are undone. Besides the bit-for-bit
//! comparison, `Store::full` is checked directly: it never hides a block that
//! a search could hand out. Written by the reviewer of that change.

use alloc::vec;
use alloc::vec::Vec;

use super::alloc_skip_tests::no_chance;
use super::crypt::*;
use super::crypt_store_tests::create_enc_root_flags;
use super::format::*;
use super::fs::TEST_UNDO_SUCCESSFUL_CALL;
use super::fs::*;
use super::pool::PoolOptions;
use super::pool_test_help::{SIZE, closed, new_pool, rebuild, remove, sound};
use super::send::{ReceiveOptions, SendOptions};
use super::store::{BackRef, TEST_CHECK_FULL, TEST_NO_FULL};
use super::tests::{HKEY, UUID};
use crate::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const B: u64 = BLOCK_SIZE as u64;
struct Rng(u64);
impl Rng {
    fn n(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % m
    }
}

#[derive(Clone, Copy)]
struct P {
    files: u64,
    span: u64,
    ops: u64,
}

fn data(r: &mut Rng, blocks: u64) -> Vec<u8> {
    // half of them compress
    let b = r.n(256) as u8;
    let mut d = vec![b; (blocks * B) as usize];
    if r.n(2) == 0 {
        for (i, x) in d.iter_mut().enumerate() {
            *x =
                (r.0 >> (i % 57)) as u8 ^ (i as u32).wrapping_mul(0x9E37_79B1).rotate_left(7) as u8;
        }
    }
    d
}

fn session<D: BlockDevice>(
    v: &mut Volume<D>,
    r: &mut Rng,
    p: P,
    roots: &[u64],
    said: &mut Vec<bool>,
    seed: u64,
) {
    for _ in 0..p.ops {
        if roots.len() > 1 && r.n(12) == 0 {
            let id = roots[r.n(roots.len() as u64) as usize];
            said.push(v.select_subvol(id).is_ok());
        }
        let root = v.root().unwrap();
        let name = alloc::format!("f{}", r.n(p.files)).into_bytes();
        let f = match v.lookup(root, &name) {
            Ok(f) => Ok(f),
            Err(_) => v.create(root, &name, 0o644),
        };
        let Ok(f) = f else {
            said.push(false);
            continue;
        };
        let at = r.n(p.span) * B;
        // Calls and transactions that allocate, then are undone.
        if r.n(8) == 0 {
            TEST_UNDO_SUCCESSFUL_CALL.with(|t| t.set(true));
            for _ in 0..6 {
                let n = 1 + r.n(30);
                let _ = v.write_at(f, r.n(p.span) * B, &data(r, n));
            }
            TEST_UNDO_SUCCESSFUL_CALL.with(|t| t.set(false));
        }
        if r.n(16) == 0 {
            v.commit_batch().unwrap();
            v.store.begin().unwrap();
            for _ in 0..r.n(60) {
                let backref = v.store.data_backref(9, 0);
                if v.store
                    .alloc_data(1 + r.n(3), Some(64 + r.n(4000)), backref)
                    .is_err()
                {
                    break;
                }
            }
            v.store.abort();
        }
        let ok = match r.n(48) {
            0 => v.truncate(f, at + r.n(3) * 1000).is_ok(),
            1 => v.unlink(root, &name).is_ok(),
            2 => v
                .snapshot(alloc::format!("s{}", r.n(3)).as_bytes(), true)
                .is_ok(),
            3 | 4 => {
                let subs: Vec<u64> = v
                    .list_subvols()
                    .unwrap()
                    .iter()
                    .map(|s| s.id)
                    .filter(|i| !roots.contains(i))
                    .collect();
                !subs.is_empty()
                    && v.delete_subvol(subs[r.n(subs.len() as u64) as usize])
                        .is_ok()
            }
            5 | 6 => v.sync().is_ok(),
            7 => v.commit_batch().is_ok(),
            8 => v.fallocate(f, 0, at, (1 + r.n(100)) * B).is_ok(),
            9 => v.fallocate(f, 3, at, 1 + r.n(20) * B).is_ok(),
            10 => v.set_compression(f, r.n(2) == 0).is_ok(),
            11 => v
                .set_xattr(f, b"user.x", &vec![7; 1 + r.n(12000) as usize], 0)
                .is_ok(),
            12 => {
                let g = v.lookup(root, alloc::format!("f{}", r.n(p.files)).as_bytes());
                g.is_ok_and(|g| {
                    v.clone_range(g, at, f, r.n(p.span) * B, (1 + r.n(40)) * B)
                        .is_ok()
                })
            }
            13 => v.write_at(f, at, &vec![1; 12_000 * BLOCK_SIZE]).is_ok(),
            14 if roots.len() == 1 => {
                // Send a snapshot and receive it back into the same volume.
                let subs = v.list_subvols().unwrap();
                match subs
                    .iter()
                    .find(|s| s.id != roots[0] && s.name.starts_with(b"s"))
                {
                    Some(s) => {
                        let mut out = Vec::new();
                        let id = s.id;
                        v.send(id, None, &SendOptions::new(), &mut out).is_ok() && {
                            let nm = alloc::format!("r{}", r.n(2)).into_bytes();
                            v.receive(&mut &out[..], &ReceiveOptions::new().with_name(nm))
                                .is_ok()
                        }
                    }
                    None => false,
                }
            }
            15..=20 => {
                let n = 1 + r.n(90);
                let d = data(r, n);
                v.write_at(f, at, &d).is_ok()
            }
            _ => {
                let n = 1 + r.n(2);
                let d = data(r, n);
                (0..12).all(|_| {
                    let at = r.n(p.span) * B;
                    v.write_at(f, at, &d).is_ok()
                })
            }
        };
        said.push(ok);
    }
    said.push(v.sync().is_ok());
    let c = v.check();
    assert!(c.ok(), "seed {seed}: {:#?}", c.problems);
}

fn dur(r: &mut Rng) -> Durability {
    if r.n(4) == 0 {
        Durability::PerCall
    } else {
        Durability::Batched {
            max_dirty_nodes: [32, 64, 512, 4096][r.n(4) as usize],
        }
    }
}

const KINDS: u64 = 8;

fn run(seed: u64, full_search: bool) -> (Vec<MemoryDisk>, Vec<bool>) {
    TEST_NO_FULL.with(|t| t.set(full_search));
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut said = Vec::new();
    let kind = seed % KINDS;
    let small = P {
        files: 6,
        span: 700,
        ops: 200,
    };
    let disks = match kind {
        // single: plain / locality / inline+lz4 / encrypted / large
        0..=3 => {
            let (blocks, p) = if kind == 0 {
                (
                    40_000,
                    P {
                        files: 4,
                        span: 9000,
                        ops: 900,
                    },
                )
            } else {
                (4500 + r.n(6000), small)
            };
            let mut v = Volume::format_features(
                MemoryDisk::new(blocks as usize),
                UUID,
                HKEY,
                (1000, 0),
                1024,
                if kind == 1 { 0 } else { WITH_INLINE | WITH_LZ4 },
            )
            .unwrap();
            let mut roots = vec![FIRST_SUBVOL];
            let mut key = None;
            if kind == 3 {
                let (id, k) = create_enc_root_flags(&mut v, b"vault", 5, 40, CRYPT_FLAG_LZ4);
                roots.push(id);
                key = Some(k);
            }
            let mut d = v.unmount().unwrap();
            for round in 0..3 {
                let opts = MountOptions {
                    locality: kind == 1,
                    ..no_chance()
                };
                let mut v = Volume::mount_with(d, false, (2000, 0), &opts).unwrap();
                if let Some(k) = &key {
                    v.crypt_unlock(roots[1], k).unwrap();
                }
                v.set_durability(dur(&mut r)).unwrap();
                session(&mut v, &mut r, p, &roots, &mut said, seed);
                if round == 1 && kind != 3 {
                    // Lose some free runs, then rebuild the free space and
                    // go on in the same session.
                    v.set_durability(Durability::PerCall).unwrap();
                    let mut lost = false;
                    for _ in 0..20 {
                        let free = v.store.free_runs().unwrap();
                        let mut runs = Vec::new();
                        for _ in 0..3 {
                            let at = FIRST_DATA_BLOCK + r.n(3000);
                            runs.extend(free.iter().find(|x| x.0 >= at));
                        }
                        // (The commit can need one of them itself. Then others.)
                        match v.store.test_mark(&runs, true) {
                            Err(NxfsError::NoSpace) => v.store.abort(),
                            r => {
                                r.unwrap();
                                lost = true;
                                break;
                            }
                        }
                    }
                    assert!(lost, "seed {seed}");
                    let log = v.repair(RepairOptions::default()).unwrap();
                    assert!(log.after.ok(), "seed {seed}: {:#?}", log.after.problems);
                    v.set_durability(dur(&mut r)).unwrap();
                    session(&mut v, &mut r, p, &roots, &mut said, seed);
                }
                // Some sessions end in a crash.
                d = if r.n(3) == 0 {
                    v.into_dev()
                } else {
                    v.unmount().unwrap()
                };
            }
            vec![d]
        }
        _ => {
            let profile = [
                PROFILE_MIRROR2,
                PROFILE_RAIDZ1,
                PROFILE_MIRROR3,
                PROFILE_RAIDZ2,
            ][kind as usize - 4];
            let mount = |devs, degraded| {
                let o = PoolOptions {
                    degraded,
                    ..PoolOptions::default()
                };
                Volume::mount_pool_with(devs, (2000, 0), &no_chance(), &o).unwrap()
            };
            let mut m = closed(new_pool(4, profile));
            for round in 0..3u8 {
                let mut v = mount(m, false);
                v.set_durability(dur(&mut r)).unwrap();
                session(&mut v, &mut r, small, &[FIRST_SUBVOL], &mut said, seed);
                if round == 0 {
                    said.push(v.add_member(MemoryDisk::new(SIZE), [0x91; 16]).is_ok());
                    session(&mut v, &mut r, small, &[FIRST_SUBVOL], &mut said, seed);
                    said.push(remove(&mut v, 1).is_ok());
                }
                if round == 1 {
                    // One is away for a while, and is rebuilt.
                    let mut some = closed(v);
                    let away = some.remove(2);
                    v = mount(some, true);
                    v.set_durability(dur(&mut r)).unwrap();
                    session(&mut v, &mut r, small, &[FIRST_SUBVOL], &mut said, seed);
                    some = closed(v);
                    some.push(away);
                    v = mount(some, false);
                    v.set_durability(dur(&mut r)).unwrap();
                    v.rebuild(20).unwrap();
                    session(&mut v, &mut r, small, &[FIRST_SUBVOL], &mut said, seed);
                    assert_eq!(rebuild(&mut v).lost, 0);
                }
                session(&mut v, &mut r, small, &[FIRST_SUBVOL], &mut said, seed);
                sound(&mut v, "session");
                m = closed(v);
            }
            m
        }
    };
    TEST_NO_FULL.with(|t| t.set(false));
    (disks, said)
}

fn seeds(def: u64) -> core::ops::Range<u64> {
    let var = std::env::var("NXFS_ALLOC_SKIP_SEEDS").unwrap_or_default();
    let mut nums = var.split(',').filter_map(|s| s.parse::<u64>().ok());
    let (first, count) = (nums.next().unwrap_or(1), nums.next().unwrap_or(def));
    first..first + count
}

fn differs(
    a: &(Vec<MemoryDisk>, Vec<bool>),
    b: &(Vec<MemoryDisk>, Vec<bool>),
) -> Option<std::string::String> {
    if a.1 != b.1 {
        return Some("a call ended differently".into());
    }
    let (mut x, mut y) = ([0u8; BLOCK_SIZE], [0u8; BLOCK_SIZE]);
    let mut n = 0;
    for (a, b) in a.0.iter().zip(&b.0) {
        for k in 0..a.total_blocks() {
            a.read_block(k, &mut x).unwrap();
            b.read_block(k, &mut y).unwrap();
            n += u64::from(x != y);
        }
    }
    (n > 0).then(|| std::format!("{n} blocks differ"))
}

#[test]
fn skipping_full_stretches_changes_no_allocation_on_more_volumes() {
    for seed in seeds(KINDS) {
        TEST_CHECK_FULL.with(|c| c.set(true));
        let a = run(seed, false);
        TEST_CHECK_FULL.with(|c| c.set(false));
        let b = run(seed, true);
        if let Some(d) = differs(&a, &b) {
            panic!("seed {seed}, kind {}: {d}", seed % KINDS);
        }
    }
}

/// Free space in single blocks: a compressed chunk, which must be in one
/// piece, has no place, but the same data uncompressed has.
#[test]
fn compressible_data_is_written_when_free_space_is_in_pieces() {
    for enc in [false, true] {
        let mut v =
            Volume::format_features(MemoryDisk::new(8192), UUID, HKEY, (1000, 0), 1024, WITH_LZ4)
                .unwrap();
        if enc {
            let (id, key) = create_enc_root_flags(&mut v, b"vault", 5, 40, CRYPT_FLAG_LZ4);
            v.crypt_unlock(id, &key).unwrap();
            v.select_subvol(id).unwrap();
        }
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 512,
        })
        .unwrap();
        let root = v.root().unwrap();
        // Two files whose blocks alternate, until the volume is full; then
        // one of them goes.
        let (a, b) = (
            v.create(root, b"a", 0o644).unwrap(),
            v.create(root, b"b", 0o644).unwrap(),
        );
        let mut n = 0u64;
        while v.write_at(a, n * B, &[1; BLOCK_SIZE]).is_ok()
            && v.write_at(b, n * B, &[2; BLOCK_SIZE]).is_ok()
        {
            n += 1;
        }
        v.unlink(root, b"b").unwrap();
        for _ in 0..6 {
            v.sync().unwrap();
            v.create(root, b"x", 0o644).unwrap();
            v.sync().unwrap();
            v.unlink(root, b"x").unwrap();
        }
        let f = v.create(root, b"text", 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        // Compresses to a few blocks, not to one.
        let text: Vec<u8> = (0..16 * BLOCK_SIZE as u32)
            .map(|i| {
                if i % 4 == 0 {
                    (i.wrapping_mul(0x9E37_79B1) >> 24) as u8
                } else {
                    7
                }
            })
            .collect();
        for k in 0..20u64 {
            assert_eq!(
                v.write_at(f, k * 16 * B, &text),
                Ok(text.len()),
                "encrypted {enc}, chunk {k}, {} blocks available",
                v.store.data_available()
            );
        }
        v.sync().unwrap();
        let mut back = vec![0; text.len()];
        v.read_at(f, 5 * 16 * B, &mut back).unwrap();
        assert!(back == text);
        assert!(v.check().ok());
    }
}

/// Many rewrites of the same few blocks make few dirty nodes, but hold a
/// block each until the batch commits: it must not grow without limit.
#[test]
fn a_batch_of_small_rewrites_is_committed_in_time() {
    let mut v = Volume::format(MemoryDisk::new(200_000), UUID, HKEY, (1000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1 << 20,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.sync().unwrap();
    let before = v.store.generation();
    for i in 0..60_000u64 {
        v.write_at(f, i % 8 * B, &[i as u8; 100]).unwrap();
    }
    let commits = v.store.generation() - before;
    assert!((2..40).contains(&commits), "{commits} commits");
    v.sync().unwrap();
    assert!(v.check().ok());
}

/// The last free row of a full raidz pool is found, wherever in it the search begins.
#[test]
fn the_last_free_row_is_found_from_a_hint_inside_it() {
    let mut v = new_pool(4, PROFILE_RAIDZ1);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut end = 0;
    for blocks in [48, 3] {
        while v.write_at(f, end * B, &vec![1; (blocks * B) as usize]) == Ok((blocks * B) as usize) {
            end += blocks;
        }
    }
    v.sync().unwrap();
    v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 48 * B, 3 * B)
        .unwrap();
    // (Freed blocks are held back for some commits.)
    for mode in 0..6 {
        v.setattr(f, Some(0o600 | mode), None, None, None, None)
            .unwrap();
        v.sync().unwrap();
    }
    v.store.begin().unwrap();
    let runs = v.store.free_runs().unwrap();
    let rows: Vec<_> = runs
        .into_iter()
        .filter_map(|(s, len)| v.store.raidz_at(s).map(|z| (s, len, z)))
        .collect();
    let [(row, 3, (chunk, _, 3))] = rows[..] else {
        panic!("not one free row: {rows:?}");
    };
    assert_eq!((row - chunk) % 3, 0);
    let owner = BackRef::Data {
        subvol: FIRST_SUBVOL,
        ino: f.ino,
        offset: 48 * B,
    };
    v.store.abort();
    for hint in row - 1..row + 4 {
        for one_piece in [false, true] {
            v.store.begin().unwrap();
            let got = match one_piece {
                true => v.store.alloc_data_contig(2, Some(hint), owner),
                false => v.store.alloc_data(1, Some(hint), owner).map(|r| r.0),
            };
            assert_eq!(got, Ok(row), "hint {hint}, in one piece: {one_piece}");
            v.store.abort();
        }
    }
}
