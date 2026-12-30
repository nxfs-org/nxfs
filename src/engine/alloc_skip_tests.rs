// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The free-space search skips stretches it already found full
//! (`Store::full`). That may only make it faster: every allocation must be
//! the one a search of all free space makes.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::pool::PoolOptions;
use super::pool_test_help::*;
use super::store::TEST_NO_FULL;
use super::tests::{HKEY, UUID};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

struct Rng(u64);
impl Rng {
    fn n(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % m
    }
}

/// Two runs of the same calls give the same bytes: also the same session numbers.
pub(super) fn no_chance() -> MountOptions {
    MountOptions {
        random: Some(|b| {
            b.fill(7);
            true
        }),
        ..MountOptions::default()
    }
}

/// A random run of overwrites, truncates, deletes, snapshots, failing calls,
/// commits and remounts; the members at the end, and what the calls said.
fn run(seed: u64, full_search: bool) -> (Vec<MemoryDisk>, Vec<bool>) {
    TEST_NO_FULL.with(|t| t.set(full_search));
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut said = Vec::new();
    // A single device, small enough to run full, or a pool.
    let kind = r.n(5);
    let devs: Vec<MemoryDisk> = match kind {
        0 | 1 => vec![MemoryDisk::new(4000 + r.n(6000) as usize)],
        _ => disks(4),
    };
    let durability = if r.n(3) == 0 {
        Durability::PerCall
    } else {
        Durability::Batched {
            max_dirty_nodes: [64, 512, 4096][r.n(3) as usize],
        }
    };
    macro_rules! session {
        ($v:ident) => {{
            $v.set_durability(durability).unwrap();
            let root = $v.root().unwrap();
            for _ in 0..250 {
                let name = alloc::format!("f{}", r.n(6)).into_bytes();
                let f = match $v.lookup(root, &name) {
                    Ok(f) => Ok(f),
                    Err(_) => $v.create(root, &name, 0o644),
                };
                let Ok(f) = f else {
                    said.push(false);
                    continue;
                };
                let at = r.n(700) * BLOCK_SIZE as u64;
                let blk = [r.n(256) as u8; BLOCK_SIZE];
                let ok = match r.n(40) {
                    0 => $v.truncate(f, at).is_ok(),
                    1 => $v.unlink(root, &name).is_ok(),
                    2 => $v
                        .snapshot(alloc::format!("s{}", r.n(4)).as_bytes(), true)
                        .is_ok(),
                    3 => {
                        let subs = $v.list_subvols().unwrap();
                        let x = subs[r.n(subs.len() as u64) as usize].id;
                        $v.delete_subvol(x).is_ok()
                    }
                    4 | 5 => $v.sync().is_ok(),
                    6 => $v.fallocate(f, 0, at, 60 * BLOCK_SIZE as u64).is_ok(),
                    7 => $v
                        .fallocate(f, 3, at, 1 + r.n(20) * BLOCK_SIZE as u64)
                        .is_ok(),
                    // More than fits: the call fails and is rolled back.
                    8 => $v.write_at(f, at, &vec![1; 12_000 * BLOCK_SIZE]).is_ok(),
                    9..=12 => $v
                        .write_at(f, at, &vec![blk[0]; (1 + r.n(90) as usize) * BLOCK_SIZE])
                        .is_ok(),
                    _ => {
                        // The case this is for: scattered single blocks.
                        (0..12).all(|_| {
                            let at = r.n(700) * BLOCK_SIZE as u64;
                            $v.write_at(f, at, &blk).is_ok()
                        })
                    }
                };
                said.push(ok);
            }
            $v.sync().unwrap();
            let c = $v.check();
            assert!(c.ok(), "seed {seed}: {:#?}", c.problems);
        }};
    }
    let disks = if kind <= 1 {
        let mut d = devs.into_iter().next().unwrap();
        d = Volume::format_with(d, UUID, HKEY, (1000, 0), 1024)
            .unwrap()
            .unmount()
            .unwrap();
        for _ in 0..2 {
            let mut v = Volume::mount_with(d, false, (2000, 0), &no_chance()).unwrap();
            session!(v);
            d = v.unmount().unwrap();
        }
        vec![d]
    } else {
        let profile = [PROFILE_MIRROR2, PROFILE_RAIDZ2, PROFILE_RAIDZ1][kind as usize - 2];
        let mut m = closed(pool_on(devs, profile));
        for _ in 0..2 {
            let o = PoolOptions::default();
            let mut v = Volume::mount_pool_with(m, (2000, 0), &no_chance(), &o).unwrap();
            session!(v);
            m = closed(v);
        }
        m
    };
    TEST_NO_FULL.with(|t| t.set(false));
    (disks, said)
}

#[test]
fn skipping_full_stretches_changes_no_allocation() {
    let var = std::env::var("NXFS_ALLOC_SKIP_SEEDS").unwrap_or_default();
    let mut nums = var.split(',').filter_map(|s| s.parse::<u64>().ok());
    let (first, count) = (nums.next().unwrap_or(1), nums.next().unwrap_or(8));
    for seed in first..first + count {
        let (a, said_a) = run(seed, false);
        let (b, said_b) = run(seed, true);
        assert!(said_a == said_b, "seed {seed}: a call ended differently");
        let (mut x, mut y) = ([0u8; BLOCK_SIZE], [0u8; BLOCK_SIZE]);
        for (m, (a, b)) in a.iter().zip(&b).enumerate() {
            for k in 0..a.total_blocks() {
                a.read_block(k, &mut x).unwrap();
                b.read_block(k, &mut y).unwrap();
                assert!(x == y, "seed {seed}, device {m}: block {k} differs");
            }
        }
    }
}
