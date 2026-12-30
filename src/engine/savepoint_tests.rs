// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Differential rollback coverage for batched calls.

use alloc::rc::Rc;
use alloc::vec;
use core::cell::Cell;

use super::crypt_repair_tests::fixture;
use super::fs::{Durability, InodeRef, SV, Volume, XATTR_CREATE};
use super::pool::Pool;
use super::pool_test_help::*;
use super::store::Store;
use super::tests::{HKEY, UUID};
use crate::engine::format::FIRST_SUBVOL;
use crate::engine::format::{
    Key, PROFILE_MIRROR2, PROFILE_RAIDZ1, ROOT_TREE, T_ROOT_ITEM, T_XATTR, WITH_LZ4,
};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

#[derive(Clone)]
struct FaultDisk {
    inner: MemoryDisk,
    reads: Rc<Cell<usize>>,
    writes: Rc<Cell<usize>>,
    fail_read: Rc<Cell<Option<usize>>>,
    fail_write: Rc<Cell<Option<usize>>>,
}

impl FaultDisk {
    fn from(inner: MemoryDisk) -> Self {
        Self {
            inner,
            reads: Rc::new(Cell::new(0)),
            writes: Rc::new(Cell::new(0)),
            fail_read: Rc::new(Cell::new(None)),
            fail_write: Rc::new(Cell::new(None)),
        }
    }

    fn arm_read(&self, at: usize) {
        self.reads.set(0);
        self.fail_read.set(Some(at));
    }

    fn arm_write(&self, at: usize) {
        self.writes.set(0);
        self.fail_write.set(Some(at));
    }
}

fn fail_at(counter: &Cell<usize>, armed: &Cell<Option<usize>>) -> bool {
    let n = counter.get();
    counter.set(n + 1);
    if armed.get() == Some(n) {
        armed.set(None);
        true
    } else {
        false
    }
}

impl BlockDevice for FaultDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        if fail_at(&self.reads, &self.fail_read) {
            return Err(libc::EIO);
        }
        self.inner.read_block(b, buf)
    }

    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        if fail_at(&self.writes, &self.fail_write) {
            return Err(libc::EIO);
        }
        self.inner.write_block(b, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn flush(&mut self) -> Result<(), i32> {
        self.inner.flush()
    }

    fn discard(&mut self, start_block: u64, count: u64) -> Result<(), i32> {
        self.inner.discard(start_block, count)
    }
}

#[derive(Default, Debug)]
struct Failures {
    exist: usize,
    not_empty: usize,
    no_space: usize,
    no_data: usize,
    read_io: usize,
    write_io: usize,
}

struct OracleGuard;

impl OracleGuard {
    fn new() -> Self {
        Store::<MemoryDisk>::test_reset_txn_oracle_stats();
        Store::<MemoryDisk>::test_enable_txn_oracle(true);
        Self
    }
}

impl Drop for OracleGuard {
    fn drop(&mut self) {
        Store::<MemoryDisk>::test_enable_txn_oracle(false);
    }
}

fn record<D: BlockDevice, T>(
    v: &mut Volume<D>,
    failures: &mut Failures,
    io_kind: Option<&str>,
    f: impl FnOnce(&mut Volume<D>) -> Result<T, NxfsError>,
) -> Result<T, NxfsError> {
    let before = Store::<D>::test_rollback_assertions();
    let result = f(v);
    if let Err(err) = &result
        && Store::<D>::test_rollback_assertions() > before
    {
        match err {
            NxfsError::Exist => failures.exist += 1,
            NxfsError::NotEmp => failures.not_empty += 1,
            NxfsError::NoSpace => failures.no_space += 1,
            NxfsError::NoData => failures.no_data += 1,
            NxfsError::Io => match io_kind {
                Some("read") => failures.read_io += 1,
                Some("write") => failures.write_io += 1,
                _ => {}
            },
            _ => {}
        }
    }
    result
}

fn batched<D: BlockDevice>(mut v: Volume<D>, max_dirty_nodes: usize) -> Volume<D> {
    v.set_durability(Durability::Batched { max_dirty_nodes })
        .unwrap();
    v
}

fn seeded(mut s: u64) -> impl Iterator<Item = u64> {
    core::iter::from_fn(move || {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        Some(s.wrapping_mul(0x2545_F491_4F6C_DD1D))
    })
}

fn undo_then_repeat<D: BlockDevice, T>(
    v: &mut Volume<D>,
    context: &str,
    op: impl Fn(&mut Volume<D>) -> Result<T, NxfsError>,
) -> T {
    Volume::<D>::test_enable_undo_successful_call(true);
    let forced = op(v);
    Volume::<D>::test_enable_undo_successful_call(false);
    assert_eq!(forced.map(|_| ()), Err(NxfsError::Invalid), "{context}");
    op(v).unwrap()
}

fn setup_undo_sequence<D: BlockDevice>(v: &mut Volume<D>, lz4: bool) -> Vec<InodeRef> {
    let root = v.root().unwrap();
    let mut dirs = Vec::new();
    for i in 0..6u8 {
        let name = [b'd', b'0' + i];
        dirs.push(v.mkdir(root, &name, 0o755).unwrap());
    }
    for slot in 0..800usize {
        let dir = dirs[slot % dirs.len()];
        let name = alloc::format!("f{slot:04}");
        let f = v.create(dir, name.as_bytes(), 0o644).unwrap();
        if lz4 && slot % 3 == 0 {
            v.set_compression(f, true).unwrap();
        }
        for (extent, value) in [0x21u8, 0x32, 0x43].into_iter().enumerate() {
            let payload = vec![value; 3 * 1024 + extent * 173];
            v.write_at(f, (extent as u64) * 12 * 1024, &payload)
                .unwrap();
        }
        if slot % 11 == 0 {
            v.set_xattr(f, b"user.seed", &[slot as u8; 9 * 1024], 0)
                .unwrap();
        }
    }
    v.snapshot(b"undo-base", true).unwrap();
    dirs
}

fn run_undo_sequence<D: BlockDevice>(mut v: Volume<D>, dirs: Vec<InodeRef>) {
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1_000_000,
    })
    .unwrap();
    let mut alive = vec![false; 1_200];
    alive[..800].fill(true);
    let mut scratch_dir = false;
    let mut rng = seeded(0x6A09_E667_F3BC_C909);

    for i in 0..5_000usize {
        let pick = rng.next().unwrap() as usize;
        let op = i % 10;
        let find = |want: bool, seed: usize| {
            (0..alive.len())
                .map(|n| (n + seed) % alive.len())
                .find(|&n| alive[n] == want)
                .unwrap()
        };
        let slot = find(true, pick);
        let dir = dirs[slot % dirs.len()];
        let name = alloc::format!("f{slot:04}");
        let context = alloc::format!("i={i} op={op}");
        match op {
            0 => {
                let off = ((pick >> 7) % 24) as u64 * 4096;
                let payload = vec![(i % 251) as u8; 3 * 1024 + (i % 997)];
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dir.ino).unwrap();
                    let f = v.lookup(d, name.as_bytes()).unwrap();
                    v.write_at(f, off, &payload).map(|_| ())
                });
            }
            1 => {
                let size = ((pick >> 9) % (48 * 1024)) as u64;
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dir.ino).unwrap();
                    let f = v.lookup(d, name.as_bytes()).unwrap();
                    v.truncate(f, size)
                });
            }
            2 => {
                let dst = find(true, pick.wrapping_add(7919));
                if dst != slot {
                    let dst_dir = dirs[dst % dirs.len()];
                    let dst_name = alloc::format!("f{dst:04}");
                    undo_then_repeat(&mut v, &context, |v| {
                        let sd = v.inode_ref(dir.ino).unwrap();
                        let dd = v.inode_ref(dst_dir.ino).unwrap();
                        v.rename(sd, name.as_bytes(), dd, dst_name.as_bytes(), 0)
                    });
                    alive[slot] = false;
                }
            }
            3 => {
                let dst = find(false, pick.wrapping_add(3571));
                let dst_dir = dirs[dst % dirs.len()];
                let dst_name = alloc::format!("f{dst:04}");
                undo_then_repeat(&mut v, &context, |v| {
                    let sd = v.inode_ref(dir.ino).unwrap();
                    let dd = v.inode_ref(dst_dir.ino).unwrap();
                    let f = v.lookup(sd, name.as_bytes()).unwrap();
                    v.link(f, dd, dst_name.as_bytes())
                });
                alive[dst] = true;
            }
            4 => {
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dir.ino).unwrap();
                    v.unlink(d, name.as_bytes())
                });
                alive[slot] = false;
            }
            5 => {
                let xname = alloc::format!("user.large{}", i % 7);
                let value = vec![(i % 251) as u8; 18 * 1024 + (i % 1024)];
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dir.ino).unwrap();
                    let f = v.lookup(d, name.as_bytes()).unwrap();
                    v.set_xattr(f, xname.as_bytes(), &value, 0)
                });
            }
            6 => {
                let dst = find(false, pick.wrapping_add(104729));
                let dst_dir = dirs[dst % dirs.len()];
                let dst_name = alloc::format!("f{dst:04}");
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dst_dir.ino).unwrap();
                    v.create(d, dst_name.as_bytes(), 0o644).map(|_| ())
                });
                alive[dst] = true;
            }
            7 => {
                let off = ((pick >> 13) % 32) as u64 * 4096;
                let payload = vec![(i.wrapping_mul(17) % 251) as u8; 7 * 1024];
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dir.ino).unwrap();
                    let f = v.lookup(d, name.as_bytes()).unwrap();
                    v.write_at(f, off, &payload).map(|_| ())
                });
            }
            8 => {
                undo_then_repeat(&mut v, &context, |v| {
                    let d = v.inode_ref(dir.ino).unwrap();
                    v.unlink(d, name.as_bytes())
                });
                alive[slot] = false;
            }
            9 => {
                let root = dirs[0];
                if scratch_dir {
                    undo_then_repeat(&mut v, &context, |v| {
                        let d = v.inode_ref(root.ino).unwrap();
                        v.rmdir(d, b"scratch")
                    });
                } else {
                    undo_then_repeat(&mut v, &context, |v| {
                        let d = v.inode_ref(root.ino).unwrap();
                        v.mkdir(d, b"scratch", 0o755).map(|_| ())
                    });
                }
                scratch_dir = !scratch_dir;
            }
            _ => unreachable!(),
        }
    }
    v.sync().unwrap();
    let report = v.check();
    assert!(report.ok(), "{:#?}", report.problems);
}

#[test]
fn undo_successful_calls_across_volume_kinds() {
    let _oracle = OracleGuard::new();
    let mut plain = Volume::format(MemoryDisk::new(32_768), UUID, HKEY, (31, 0)).unwrap();
    let plain_dirs = setup_undo_sequence(&mut plain, false);
    run_undo_sequence(plain, plain_dirs);

    let mut lz4 = Volume::format_features(
        MemoryDisk::new(32_768),
        UUID,
        [9; 16],
        (32, 0),
        1024,
        WITH_LZ4,
    )
    .unwrap();
    let lz4_dirs = setup_undo_sequence(&mut lz4, true);
    run_undo_sequence(lz4, lz4_dirs);

    for (profile, sizes) in [
        (PROFILE_MIRROR2, &[32_768usize, 32_768][..]),
        (PROFILE_RAIDZ1, &[32_768, 32_768, 32_768][..]),
    ] {
        let devs = sizes.iter().map(|&n| MemoryDisk::new(n)).collect();
        let mut pool = pool_on(devs, profile);
        let dirs = setup_undo_sequence(&mut pool, false);
        run_undo_sequence(pool, dirs);
    }

    assert!(Store::<MemoryDisk>::test_changed_rollbacks("dirty") >= 1_000);
    assert!(Store::<MemoryDisk>::test_changed_rollbacks("pending_alloc") >= 1_000);
    assert!(Store::<MemoryDisk>::test_changed_rollbacks("allocated") >= 1_000);
    for field in [
        "roots",
        "pending_free",
        "pinned",
        "used",
        "ref_delta",
        "meta_cursor",
        "data_cursor",
    ] {
        std::println!(
            "FORCED_UNDO {field}={}",
            Store::<MemoryDisk>::test_changed_rollbacks(field)
        );
    }
    assert!(
        Store::<MemoryDisk>::test_changed_rollbacks("roots") > 0,
        "roots never changed"
    );
    for field in [
        "pending_free",
        "pinned",
        "used",
        "ref_delta",
        "meta_cursor",
        "data_cursor",
    ] {
        assert!(
            Store::<MemoryDisk>::test_changed_rollbacks(field) >= 100,
            "field {field} changed on only {} forced rollbacks",
            Store::<MemoryDisk>::test_changed_rollbacks(field)
        );
    }
    assert!(Store::<MemoryDisk>::test_last_undo_entries() > 0);
}

#[test]
fn rollback_restores_dirty_nodes_byte_for_byte() {
    let mut v = batched(
        Volume::format(MemoryDisk::new(32_768), UUID, HKEY, (1, 0)).unwrap(),
        50_000,
    );
    let root = v.root().unwrap();
    for i in 0..200 {
        let name = alloc::format!("before-{i:03}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }

    let before = v.store.test_dirty_images();
    let savepoint = v.store.savepoint().expect("batched transaction");
    for i in 0..4 {
        v.store
            .insert(ROOT_TREE, Key::new(900_000 + i, T_ROOT_ITEM, 0), &[])
            .unwrap();
    }
    v.store.rollback(savepoint);

    assert_eq!(v.store.test_dirty_images(), before);
}

#[test]
fn deterministic_batched_calls_restore_every_txn_field() {
    let _oracle = OracleGuard::new();
    let disk = FaultDisk::from(MemoryDisk::new(16_384));
    let mut v = batched(
        Volume::format(disk.clone(), UUID, HKEY, (1, 0)).unwrap(),
        50_000,
    );
    let root = v.root().unwrap();
    let f = v.create(root, b"f0", 0o644).unwrap();
    let d = v.mkdir(root, b"d0", 0o755).unwrap();
    v.mkdir(d, b"child", 0o755).unwrap();
    v.write_at(f, 0, b"base").unwrap();
    v.set_xattr(f, b"user.keep", b"value", 0).unwrap();

    let mut failures = Failures::default();
    let mut rng = seeded(0xD1B5_4A32_D192_ED03);
    for i in 0..2_000u64 {
        let pick = rng.next().unwrap();
        let name = alloc::format!("f{}", (pick >> 8) % 32);
        let op = pick % 12;
        let inject_read = i % 17 == 0;
        if inject_read {
            disk.arm_read(((i / 17) % 12) as usize);
        }
        let io_kind = inject_read.then_some("read");
        let res = match op {
            0 => record(&mut v, &mut failures, io_kind, |v| {
                v.create(root, name.as_bytes(), 0o644).map(|_| ())
            }),
            1 => record(&mut v, &mut failures, io_kind, |v| {
                v.mkdir(root, name.as_bytes(), 0o755).map(|_| ())
            }),
            2 => record(&mut v, &mut failures, io_kind, |v| {
                v.write_at(f, (pick >> 16) % 8_192, &[i as u8; 193])
                    .map(|_| ())
            }),
            3 => record(&mut v, &mut failures, io_kind, |v| {
                v.truncate(f, (pick >> 24) % 12_000)
            }),
            4 => record(&mut v, &mut failures, io_kind, |v| {
                let target = if i % 2 == 0 {
                    b"f1".as_slice()
                } else {
                    b"gone"
                };
                v.rename(root, name.as_bytes(), root, target, 0)
            }),
            5 => record(&mut v, &mut failures, io_kind, |v| {
                v.link(f, root, name.as_bytes())
            }),
            6 => record(&mut v, &mut failures, io_kind, |v| {
                v.unlink(root, name.as_bytes())
            }),
            7 => record(&mut v, &mut failures, io_kind, |v| v.rmdir(root, b"d0")),
            8 => record(&mut v, &mut failures, io_kind, |v| {
                v.set_xattr(f, b"user.keep", b"replace", 0)
                    .and_then(|_| v.remove_xattr(f, b"user.missing"))
            }),
            9 => record(&mut v, &mut failures, io_kind, |v| {
                v.set_xattr(f, b"user.created", &[i as u8; 1_200], XATTR_CREATE)
            }),
            10 => record(&mut v, &mut failures, io_kind, |v| {
                v.create(root, b"f0", 0o644).map(|_| ())
            }),
            _ => record(&mut v, &mut failures, io_kind, |v| {
                v.rename(root, b"missing", root, b"target", 0)
            }),
        };
        let _ = res;
    }

    assert!(failures.exist >= 10, "{failures:?}");
    assert!(failures.not_empty >= 10, "{failures:?}");
    assert!(failures.no_data >= 10, "{failures:?}");
    assert!(failures.read_io >= 1, "{failures:?}");
    let snap = v.snapshot(b"snap", false).unwrap();
    assert!(v.snapshot(b"snap", false) == Err(NxfsError::Exist));
    assert!(snap > 0);
    v.select_subvol(snap).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"after-snapshot", 0o644).unwrap();
}

#[test]
fn small_volume_no_space_and_io_failures_are_observed() {
    let _oracle = OracleGuard::new();
    let mut v = batched(
        Volume::format_with(MemoryDisk::new(1024), UUID, HKEY, (1, 0), 1024).unwrap(),
        10_000,
    );
    let root = v.root().unwrap();
    let f = v.create(root, b"fill", 0o644).unwrap();
    let mut failures = Failures::default();
    let payload = vec![0xA5; 4 * 1024];
    let mut saw_no_space = 0;
    for i in 0..2_000u64 {
        let result = record(&mut v, &mut failures, None, |v| {
            v.write_at(f, i * payload.len() as u64, &payload)
                .map(|_| ())
        });
        if result == Err(NxfsError::NoSpace) {
            saw_no_space += 1;
            break;
        }
    }
    assert!(saw_no_space >= 1);
    let mut no_space_calls = 0;
    let mut no_space_kinds = [0usize; 4];
    for i in 0..80usize {
        let result = match i % 4 {
            0 => {
                let name = alloc::format!("full-file-{i}");
                v.create(root, name.as_bytes(), 0o644).map(|_| ())
            }
            1 => {
                let name = alloc::format!("full-dir-{i}");
                v.mkdir(root, name.as_bytes(), 0o755).map(|_| ())
            }
            2 => v.set_xattr(
                f,
                alloc::format!("user.full-{i}").as_bytes(),
                &[i as u8; 1200],
                0,
            ),
            _ => v
                .write_at(f, (100_000 + i * payload.len()) as u64, &payload)
                .map(|_| ()),
        };
        if result == Err(NxfsError::NoSpace) {
            no_space_calls += 1;
            no_space_kinds[i % 4] += 1;
        }
    }
    assert!(no_space_calls >= 30, "NoSpace calls={no_space_calls}");
    assert!(
        no_space_kinds.iter().filter(|&&count| count > 0).count() >= 3,
        "NoSpace kinds={no_space_kinds:?}"
    );

    let mut base = Volume::format(MemoryDisk::new(4096), [1; 16], [2; 16], (2, 0)).unwrap();
    let base_root = base.root().unwrap();
    base.create(base_root, b"target", 0o644).unwrap();
    let dev = base.unmount().unwrap();
    let mut injected_read = 0;
    for at in 0..32usize {
        let disk = FaultDisk::from(dev.clone());
        let mut fault = batched(Volume::mount(disk.clone(), false, (3, 0)).unwrap(), 10_000);
        let root = fault.root().unwrap();
        let target = fault.lookup(root, b"target").unwrap();
        fault.create(root, b"warm", 0o644).unwrap();
        fault.set_cache_limit(0);
        disk.arm_read(at);
        let result = record(&mut fault, &mut failures, Some("read"), |v| {
            v.write_at(target, 0, b"read fault").map(|_| ())
        });
        if result == Err(NxfsError::Io) {
            injected_read += 1;
        }
    }
    assert!(injected_read >= 4, "read errors={injected_read}");
    assert!(failures.read_io >= 2, "{failures:?}");

    let mut write_failures = 0;
    for at in 0..16usize {
        let disk = FaultDisk::from(dev.clone());
        let mut fault = batched(Volume::mount(disk.clone(), false, (4, 0)).unwrap(), 1);
        disk.arm_write(at);
        let root = fault.root().unwrap();
        let before = Store::<FaultDisk>::test_rollback_assertions();
        let result = fault.create(root, b"write-fault", 0o644);
        if result == Err(NxfsError::Io) {
            write_failures += 1;
            assert_eq!(
                Store::<FaultDisk>::test_rollback_assertions(),
                before,
                "commit-time write failure must not rollback the expired savepoint"
            );
            assert!(!fault.store.in_txn());
        }
    }
    assert!(write_failures >= 1, "write errors={write_failures}");
}

#[test]
fn every_mutating_call_rolls_back_at_each_reachable_read_failure() {
    let _oracle = OracleGuard::new();
    let mut base = Volume::format(MemoryDisk::new(16_384), [1; 16], [2; 16], (10, 0)).unwrap();
    let root = base.root().unwrap();
    let file = base.create(root, b"file", 0o644).unwrap();
    base.write_at(file, 0, &[0x44; 8_000]).unwrap();
    base.set_xattr(file, b"user.old", b"value", 0).unwrap();
    let clean_dir = base.mkdir(root, b"clean-dir", 0o755).unwrap();
    base.create(clean_dir, b"rename-src", 0o644).unwrap();
    base.create(clean_dir, b"rename-dst", 0o644).unwrap();
    base.create(clean_dir, b"unlink-target", 0o644).unwrap();
    base.mkdir(clean_dir, b"empty-dir", 0o755).unwrap();
    let snapshot = base.snapshot(b"mutation-target", false).unwrap();
    let dev = base.unmount().unwrap();

    for op in 0..10usize {
        let disk = FaultDisk::from(dev.clone());
        let mut v = batched(
            Volume::mount(disk.clone(), false, (20, 0)).unwrap(),
            100_000,
        );
        let root = v.root().unwrap();
        for i in 0..1_000u32 {
            let name = alloc::format!("batch-{op}-{i}");
            v.create(root, name.as_bytes(), 0o644).unwrap();
        }
        v.set_cache_limit(0);
        v.select_subvol(snapshot).unwrap();
        let target_root = v.root().unwrap();
        let file = v.lookup(target_root, b"file").unwrap();
        let clean_dir = v.lookup(target_root, b"clean-dir").unwrap();
        let mut failures = Failures::default();
        let mut injected = 0usize;
        let mut at = 0usize;
        loop {
            disk.arm_read(at);
            let result = record(&mut v, &mut failures, Some("read"), |v| match op {
                0 => v.create(clean_dir, b"new-file", 0o644).map(|_| ()),
                1 => v.write_at(file, 2, b"changed").map(|_| ()),
                2 => v.truncate(file, 20),
                3 => v.rename(clean_dir, b"rename-src", clean_dir, b"rename-dst", 0),
                4 => v.link(file, clean_dir, b"new-link"),
                5 => v.unlink(clean_dir, b"unlink-target"),
                6 => v.mkdir(clean_dir, b"new-dir", 0o755).map(|_| ()),
                7 => v.rmdir(clean_dir, b"empty-dir"),
                8 => v.set_xattr(file, b"user.new", b"value", 0),
                9 => v.remove_xattr(file, b"user.old"),
                _ => unreachable!(),
            });
            let fired = disk.fail_read.get().is_none();
            match result {
                Err(NxfsError::Io) => {
                    injected += 1;
                    at += 1;
                }
                Ok(()) if fired => {
                    v.store.abort();
                    v.select_subvol(FIRST_SUBVOL).unwrap();
                    let origin_root = v.root().unwrap();
                    for i in 0..1_000u32 {
                        let name = alloc::format!("batch-retry-{op}-{at}-{i}");
                        v.create(origin_root, name.as_bytes(), 0o644).unwrap();
                    }
                    v.select_subvol(snapshot).unwrap();
                    at += 1;
                }
                Ok(()) => break,
                Err(err) => panic!("op {op}, read {at}: unexpected {err:?}"),
            }
            assert!(at < 1_000, "op {op} never exhausted its reads");
        }
        assert!(
            injected >= 1,
            "op {op} performed no failing device read (reads={})",
            disk.reads.get()
        );
        assert!(
            failures.read_io >= 1,
            "op {op} had no call-level read rollback"
        );
    }

    assert!(Store::<FaultDisk>::test_changed_rollbacks_total() >= 10);
    for field in [
        "dirty",
        "roots",
        "allocated",
        "pending_alloc",
        "pending_free",
        "used",
        "ref_delta",
        "meta_cursor",
        "data_cursor",
    ] {
        assert!(
            Store::<FaultDisk>::test_changed_rollbacks(field) >= 1,
            "no non-vacuous rollback changed {field}"
        );
    }
    assert!(Store::<FaultDisk>::test_poisoned_rollbacks() >= 1);
}

#[test]
fn pool_rollback_preserves_new_chunk_and_txn_state() {
    let _oracle = OracleGuard::new();
    let mut v = new_pool(2, PROFILE_MIRROR2);
    let root = v.root().unwrap();
    let f = v.create(root, b"file", 0o644).unwrap();
    let data = vec![0x5A; 40_000];
    let mut boundary = None;
    for i in 0..600u64 {
        v.write_at(f, i * data.len() as u64, &data).unwrap();
        let chunks = v.store.dev.chunks.len();
        let mut probe = mount(members_of(&v), false);
        let probe_root = probe.root().unwrap();
        let probe_file = probe.lookup(probe_root, b"file").unwrap();
        probe
            .write_at(probe_file, (i + 1) * data.len() as u64, &data)
            .unwrap();
        if probe.store.dev.chunks.len() > chunks {
            boundary = Some((i + 1, members_of(&v)));
            break;
        }
    }
    let (offset, baseline_members) = boundary.expect("write never reached pool-growth boundary");
    let baseline_chunks = v.store.dev.chunks.len();
    let mut failures = Failures::default();
    let mut candidate = batched(mount(baseline_members, false), 100_000);
    let root = candidate.root().unwrap();
    candidate.store.begin().unwrap();
    assert_eq!(candidate.store.test_new_chunks_len(), 0);
    let before = Store::<Pool<MemoryDisk>>::test_rollback_assertions();
    let result = record(&mut candidate, &mut failures, None, |v| {
        // (More than before: this one meets no old block to replace.)
        v.write_at(root, offset * data.len() as u64, &data.repeat(8))
            .map(|_| ())
    });
    assert_eq!(result, Err(NxfsError::IsDir));
    assert!(Store::<Pool<MemoryDisk>>::test_rollback_assertions() > before);
    // The growth committed on its own, before the call: rolling the call
    // back neither undoes it nor leaves it in the batch.
    assert_eq!(candidate.store.test_new_chunks_len(), 0);
    assert!(candidate.store.dev.chunks.len() > baseline_chunks);
}

fn members_of(v: &Volume<Pool<MemoryDisk>>) -> Vec<MemoryDisk> {
    let devs = v.members().iter().map(|member| member.dev.clone());
    devs.collect::<Option<_>>().unwrap()
}

/// Single items are journaled one by one, whole nodes as copies: any mix of
/// inserts, replacements and deletions, with splits, merges and a new or
/// lost root in between, is undone exactly.
#[test]
fn rollback_undoes_any_mix_of_item_and_node_changes() {
    let mut rng = seeded(0x5EED_0BAD_CAFE_F00D);
    let mut next = move |n: u64| rng.next().unwrap() % n;
    let (mut grown, mut shrunk) = (0, 0);
    for round in 0..200u64 {
        let mut v = batched(
            Volume::format(MemoryDisk::new(8192), UUID, HKEY, (1, 0)).unwrap(),
            50_000,
        );
        // The first change of a batch starts its transaction.
        let root = v.root().unwrap();
        v.create(root, b"a", 0o644).unwrap();
        // The value size decides how soon leaves split.
        let size = [0, 40, 400, 1500][round as usize % 4];
        // (A type that has no pointer: a commit would follow it.)
        let key = |i: u64| Key::new(900_000 + i, 250, 0);
        let before = next(300);
        for i in 0..before {
            let val = vec![i as u8; next(size + 1) as usize];
            v.store.insert(ROOT_TREE, key(i * 3), &val).unwrap();
        }
        if round % 3 == 0 {
            v.sync().unwrap();
            v.create(root, b"b", 0o644).unwrap();
        }
        let images = v.store.test_dirty_images();
        let nodes = images.len();
        let savepoint = v.store.savepoint().expect("batched transaction");
        // (Many new items, or nearly all go.)
        let (calls, deleted) = [(400, 4), (2000, 19)][round as usize % 2];
        for _ in 0..next(calls) {
            let k = key(next(900));
            if next(20) < deleted {
                v.store.delete(ROOT_TREE, &k).unwrap();
            } else {
                let val = vec![7; next(size + 1) as usize];
                v.store.insert(ROOT_TREE, k, &val).unwrap();
            }
        }
        let now = v.store.test_dirty_images().len();
        grown += usize::from(now > nodes + 2);
        shrunk += usize::from(now < nodes);
        v.store.rollback(savepoint);
        assert_eq!(v.store.test_dirty_images(), images, "round {round}");
        v.sync().unwrap();
        for i in 0..before {
            let got = v.store.get(ROOT_TREE, &key(i * 3)).unwrap().unwrap();
            assert!(got.iter().all(|&b| b == i as u8));
        }
    }
    assert!(grown > 20 && shrunk > 3, "{grown} grown, {shrunk} shrunk");
}

/// If an undo event does not fit, no later call may make the damage durable.
#[cfg(not(debug_assertions))]
#[test]
fn a_call_that_cannot_be_undone_is_never_committed() {
    let disk = MemoryDisk::new(8192);
    let mut v = batched(Volume::format(disk, UUID, HKEY, (1, 0)).unwrap(), 50_000);
    let root = v.root().unwrap();
    v.create(root, b"a", 0o644).unwrap();
    v.sync().unwrap();
    v.create(root, b"b", 0o644).unwrap();
    let savepoint = v.store.savepoint().expect("batched transaction");
    v.store.test_break_undo();
    v.store.rollback(savepoint);
    let _ = v.create(root, b"c", 0o644);
    assert!(v.sync().is_err());
    let mut v = Volume::mount(v.into_dev(), false, (2, 0)).unwrap();
    assert!(v.check().ok());
    assert!(v.lookup(root, b"a").is_ok());
    assert!(v.lookup(root, b"b").is_err());
}

/// Changing one leaf again and again in a call keeps the undo small.
#[test]
fn undo_of_many_changes_to_a_leaf_is_bounded() {
    let mut v = batched(
        Volume::format(MemoryDisk::new(8192), UUID, HKEY, (1, 0)).unwrap(),
        50_000,
    );
    let root = v.root().unwrap();
    v.create(root, b"a", 0o644).unwrap();
    let key = Key::new(900_000, T_ROOT_ITEM, 0);
    v.store.insert(ROOT_TREE, key, &[1; 1000]).unwrap();
    let images = v.store.test_dirty_images();
    let savepoint = v.store.savepoint().expect("batched transaction");
    for i in 0..5_000 {
        let val = [i as u8; 1000];
        v.store.insert(ROOT_TREE, key, &val).unwrap();
    }
    assert!(v.store.test_undo_entries() < 40);
    v.store.rollback(savepoint);
    assert_eq!(v.store.test_dirty_images(), images);
}

/// The same mix in an unlocked encrypted subvolume, against the oracle that
/// compares every field of the transaction, child tags included; then real
/// calls that fail there.
#[test]
fn rollback_undoes_any_mix_of_changes_in_an_encrypted_tree() {
    let _oracle = OracleGuard::new();
    let mut f = fixture(3);
    f.v.select_subvol(f.enc).unwrap();
    let mut v = batched(f.v, 50_000);
    let root = v.root().unwrap();
    let mut rng = seeded(0x0E2C_5EED_0BAD_CAFE);
    let mut next = move |n: u64| rng.next().unwrap() % n;
    let mut inner = 0;
    for round in 0..120u64 {
        v.create(root, alloc::format!("r{round}").as_bytes(), 0o644)
            .unwrap();
        let size = [0, 40, 400, 1200][round as usize % 4];
        let key = |i: u64| Key::new(1 << 40 | i, T_XATTR, 0);
        let before = v.store.test_txn_snapshot();
        let nodes = v.store.test_dirty_images().len();
        let savepoint = v.store.savepoint().expect("batched transaction");
        for _ in 0..next(300) {
            let k = key(next(600));
            if next(5) < 2 {
                v.store.delete(SV, &k).unwrap();
            } else {
                let val = vec![7; next(size + 1) as usize];
                v.store.insert(SV, k, &val).unwrap();
            }
        }
        inner += usize::from(v.store.test_dirty_images().len() > nodes + 1);
        v.store.rollback(savepoint);
        v.store
            .test_assert_txn_restored(&before, &alloc::format!("round {round}"));
        // Real calls that fail after some of their changes, or at once.
        let name = alloc::format!("r{}", next(round + 1));
        assert!(v.create(root, name.as_bytes(), 0o644).is_err());
        assert!(v.rename(root, b"gone", root, b"r0", 0).is_err());
        if round % 7 == 0 {
            v.sync().unwrap();
        }
    }
    assert!(inner > 20, "{inner}");
    v.sync().unwrap();
    for round in 0..120 {
        let name = alloc::format!("r{round}");
        assert!(v.lookup(root, name.as_bytes()).is_ok());
    }
    assert!(v.check().ok());
}

/// If an encrypted subvolume cannot be marked as deleted, it stays as it was:
/// unlocked.
#[test]
fn a_failed_deletion_does_not_lock_an_encrypted_subvolume() {
    let disk = FaultDisk::from(MemoryDisk::new(8192));
    let mut v = Volume::format_with(disk, UUID, HKEY, (1000, 0), 1024).unwrap();
    let (id, key) = super::crypt_store_tests::create_enc_root(&mut v, b"e", 0x51, 4);
    v.crypt_unlock(id, &key).unwrap();
    v.sync().unwrap();
    v.store.dev.arm_write(0);
    v.delete_subvol(id).unwrap_err();
    assert!(v.crypt_is_unlocked(id));
    v.delete_subvol(id).unwrap();
    assert!(!v.crypt_is_unlocked(id));
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// A snapshot makes older preallocated space unfit for writing in place. The mounted
/// volume must know that whenever the call says that the snapshot was made, also if
/// the device cannot read a block at some moment: else a write changes the snapshot.
#[test]
fn a_read_error_in_a_snapshot_does_not_open_it_for_writes() {
    let mut base = Volume::format(MemoryDisk::new(16_384), [1; 16], [2; 16], (10, 0)).unwrap();
    let root = base.root().unwrap();
    let file = base.create(root, b"file", 0o644).unwrap();
    base.fallocate(file, 0, 0, 64 * BLOCK_SIZE as u64).unwrap();
    let dev = base.unmount().unwrap();

    let mut failed = 0usize;
    let mut made = 0usize;
    for at in 0..1_000usize {
        let disk = FaultDisk::from(dev.clone());
        let mut v = Volume::mount(disk.clone(), false, (20, 0)).unwrap();
        v.set_cache_limit(0);
        let root = v.root().unwrap();
        let file = v.lookup(root, b"file").unwrap();
        disk.arm_read(at);
        let result = v.snapshot(b"snap", true);
        let fired = disk.fail_read.get().is_none();
        disk.fail_read.set(None);
        match result {
            Ok(snap) => {
                made += 1;
                let item = v.subvol_item(FIRST_SUBVOL).unwrap();
                assert_eq!(v.sv_last_snapshot, item.last_snapshot, "read {at}");
                v.write_at(file, 0, &[7; BLOCK_SIZE]).unwrap();
                v.select_subvol(snap).unwrap();
                let root = v.root().unwrap();
                let old = v.lookup(root, b"file").unwrap();
                let mut have = [1; BLOCK_SIZE];
                v.read_at(old, 0, &mut have).unwrap();
                assert!(have.iter().all(|&b| b == 0), "read {at}");
            }
            Err(NxfsError::Io) => failed += 1,
            Err(e) => panic!("read {at}: {e:?}"),
        }
        if !fired {
            break;
        }
    }
    assert!(failed >= 1 && made >= 1, "{failed} failed, {made} made");
}
