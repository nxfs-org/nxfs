// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Engines with a small node cache: the tree nodes every call needs must
//! stay in it, and a commit that frees many extents must not change more
//! nodes than the caller has memory for. Block I/O is counted at the device.

use super::fs::{Durability, InodeRef, MountOptions, Volume};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};
use alloc::rc::Rc;
use alloc::vec;
use core::cell::Cell;

struct Counting {
    dev: MemoryDisk,
    reads: Rc<Cell<u64>>,
    writes: Rc<Cell<u64>>,
}

type IoResult = core::result::Result<(), i32>;

impl BlockDevice for Counting {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> IoResult {
        self.reads.set(self.reads.get() + 1);
        self.dev.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> IoResult {
        self.writes.set(self.writes.get() + 1);
        self.dev.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.dev.total_blocks()
    }
    fn flush(&mut self) -> IoResult {
        self.dev.flush()
    }
}

const NOW: (u64, u32) = (1_800_000_000, 0);
const FILES: usize = 10_000;
const DATA_BLOCKS: u64 = 16_384;

fn name(i: usize) -> alloc::string::String {
    alloc::format!("file-{i:05}")
}

/// A volume with `FILES` empty files in one directory and one 64 MiB file,
/// remounted with a cache of 64 nodes and 192 KiB (an embedded user's caps).
fn small_cache_volume() -> (Volume<Counting>, InodeRef, InodeRef, Rc<Cell<u64>>) {
    let reads = Rc::new(Cell::new(0));
    let dev = Counting {
        dev: MemoryDisk::new(65_536),
        reads: Rc::clone(&reads),
        writes: Rc::default(),
    };
    let mut v = Volume::format(dev, [3; 16], [4; 16], NOW).unwrap();
    let root = v.root().unwrap();
    let dir = v.mkdir(root, b"many", 0o755).unwrap();
    for i in 0..FILES {
        v.create(dir, name(i).as_bytes(), 0o644).unwrap();
    }
    let big = v.create(root, b"big", 0o644).unwrap();
    let chunk = vec![7u8; 56 * 1024];
    let mut off = 0;
    while off < DATA_BLOCKS * BLOCK_SIZE as u64 {
        let n = (DATA_BLOCKS * BLOCK_SIZE as u64 - off).min(chunk.len() as u64) as usize;
        v.write_at(big, off, &chunk[..n]).unwrap();
        off += n as u64;
    }
    let dev = v.unmount().unwrap();
    let o = MountOptions {
        cache_limit: 64,
        cache_bytes: Some(192 * 1024),
        defer_reclaim: true,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let v = Volume::mount_with(dev, false, NOW, &o).unwrap();
    (v, dir, big, reads)
}

#[test]
fn a_small_cache_keeps_the_nodes_every_call_needs() {
    let (mut v, dir, big, reads) = small_cache_volume();

    let r0 = reads.get();
    for i in 0..FILES {
        let f = v.lookup(dir, name(i).as_bytes()).unwrap();
        v.getattr(f).unwrap();
    }
    let stat = (reads.get() - r0) as f64 / FILES as f64;

    let (r0, mut cookie, mut listed) = (reads.get(), 0, 0);
    loop {
        let es = v.readdir(dir, cookie, 64).unwrap();
        let Some(last) = es.last() else { break };
        cookie = last.next;
        listed += es.len();
        for e in &es {
            v.getattr_ino(e.ino).unwrap();
        }
    }
    assert_eq!(listed, FILES);
    let list = (reads.get() - r0) as f64 / FILES as f64;

    let r0 = reads.get();
    let mut buf = [0u8; BLOCK_SIZE];
    for b in 0..DATA_BLOCKS {
        v.read_at(big, b * BLOCK_SIZE as u64, &mut buf).unwrap();
        assert_eq!(buf[0], 7);
    }
    let read = (reads.get() - r0) as f64 / DATA_BLOCKS as f64;

    let r0 = reads.get();
    for i in 0..1000 {
        v.unlink(dir, name(i * 7).as_bytes()).unwrap();
    }
    let unlink = (reads.get() - r0) as f64 / 1000.0;

    // Evicting the lowest cached block gave 10.6, 4.1, 16.1 and 133.6.
    let got = alloc::format!("stat {stat:.2}, list {list:.2}, read {read:.2}, unlink {unlink:.2}");
    assert!(stat < 1.5, "{got}");
    assert!(list < 0.5, "{got}");
    assert!(read < 1.1, "{got}");
    assert!(unlink < 8.0, "{got}");
}

/// Most blocks written by one commit while a file of single-block extents,
/// laid out in random order, is truncated or unlinked, and reclaimed; and
/// the number of commits.
fn scattered_free(cache_limit: usize, unlink: bool) -> (u64, u32) {
    const EXTENTS: u64 = 6000;
    let writes = Rc::new(Cell::new(0));
    let dev = Counting {
        dev: MemoryDisk::new(32_768),
        reads: Rc::default(),
        writes: Rc::clone(&writes),
    };
    let mut v = Volume::format(dev, [3; 16], [4; 16], NOW).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let kept = v.create(root, b"kept", 0o644).unwrap();
    for i in 0..EXTENTS {
        // 2,017 has no factor in common with 6,000: every block once.
        let at = i * 2017 % EXTENTS * BLOCK_SIZE as u64;
        v.write_at(f, at, &[1; BLOCK_SIZE]).unwrap();
        if i % 8 == 0 {
            v.write_at(kept, at, &[2; BLOCK_SIZE]).unwrap();
        }
    }
    let o = MountOptions {
        cache_limit,
        defer_reclaim: true,
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.unmount().unwrap(), false, NOW, &o).unwrap();
    let (mut most, mut commits) = (0, 0);
    let mut count = |v: &mut Volume<Counting>, first: bool| {
        writes.set(0);
        match (first, unlink) {
            (true, true) => v.unlink(root, b"f").unwrap(),
            (true, false) => v.truncate(f, 0).unwrap(),
            _ => drop(v.reclaim(1).unwrap()),
        }
        most = most.max(writes.get());
        commits += 1;
        assert!(commits < 5000, "no progress");
    };
    count(&mut v, true);
    while v.reclaim_pending().unwrap() {
        count(&mut v, false);
    }
    if unlink {
        assert!(v.getattr(f).is_err());
    } else {
        assert_eq!(v.getattr(f).unwrap().blocks, 0);
    }
    let mut buf = [0u8; BLOCK_SIZE];
    for i in (0..EXTENTS).step_by(8) {
        let at = i * 2017 % EXTENTS * BLOCK_SIZE as u64;
        v.read_at(kept, at, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 2));
    }
    assert!(v.check().ok());
    (most, commits)
}

#[test]
fn a_commit_that_frees_scattered_extents_changes_few_nodes() {
    for unlink in [false, true] {
        let (small, small_commits) = scattered_free(64, unlink);
        let (large, large_commits) = scattered_free(4096, unlink);
        let got = alloc::format!(
            "unlink {unlink}: most blocks written per commit: {small} \
             ({small_commits} commits), with a large cache {large} ({large_commits})"
        );
        std::println!("{got}");
        assert!(small <= 90 && large <= 90, "{got}");
        assert!(small_commits < 8 * large_commits, "{got}");
    }
}

/// The budget counts what a batch has changed already. Small files must not
/// leave work for later because of that.
#[test]
fn small_truncates_in_a_full_batch_finish_at_once() {
    let o = MountOptions {
        cache_limit: 64,
        ..MountOptions::default()
    };
    let v = Volume::format(MemoryDisk::new(16_384), [3; 16], [4; 16], NOW).unwrap();
    let mut v = Volume::mount_with(v.unmount().unwrap(), false, NOW, &o).unwrap();
    let root = v.root().unwrap();
    let files: alloc::vec::Vec<InodeRef> = (0..300)
        .map(|i| {
            let f = v.create(root, name(i).as_bytes(), 0o644).unwrap();
            for b in 0..2 {
                v.write_at(f, b * BLOCK_SIZE as u64, &[1; BLOCK_SIZE])
                    .unwrap();
            }
            f
        })
        .collect();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    for f in files {
        v.truncate(f, 0).unwrap();
        assert_eq!(v.getattr(f).unwrap().blocks, 0);
    }
    v.sync().unwrap();
    assert!(!v.reclaim_pending().unwrap());
    assert!(v.check().ok());
}

/// A write moves the nodes it changes out of the cache: no second copy of
/// them stays, and a call that fails, or a snapshot, can still read them.
#[test]
fn changed_nodes_leave_the_cache() {
    let (mut v, dir, big, reads) = small_cache_volume();
    let snap = v.snapshot(b"s", true).unwrap();
    let mut buf = [0u8; BLOCK_SIZE];
    for i in 0..200usize {
        let f = v.lookup(dir, name(i * 40).as_bytes()).unwrap();
        v.write_at(f, 0, &[i as u8; 100]).unwrap();
        assert!(v.create(dir, name(i * 40).as_bytes(), 0o644).is_err());
        v.write_at(big, (i * 61 * BLOCK_SIZE) as u64, &[8; BLOCK_SIZE])
            .unwrap();
        assert!(v.store.cache_bytes() <= 192 * 1024);
        assert!(v.store.cache_accounting_ok());
        let old = v.lookup_in(snap, dir, name(i * 40).as_bytes()).unwrap();
        assert_eq!(v.read_at_in(snap, old, 0, &mut buf).unwrap(), 0);
        let at = (i * 61 * BLOCK_SIZE) as u64;
        v.read_at_in(snap, big, at, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 7));
        v.read_at(big, at, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 8));
    }
    assert!(reads.get() > 0);
    assert!(v.check().ok());
}

/// Writes of any offset and length: whole blocks come straight from the
/// caller's memory, the rest through a buffer. The file must match a copy,
/// and one call must not take more device calls than its three parts need.
#[test]
fn writes_at_any_offset_match_a_copy() {
    let writes = Rc::new(Cell::new(0));
    let dev = Counting {
        dev: MemoryDisk::new(16_384),
        reads: Rc::default(),
        writes: Rc::clone(&writes),
    };
    let mut v = Volume::format(dev, [3; 16], [4; 16], NOW).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut copy: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut x = 0x5EED_1234_ABCD_0001u64;
    let mut below = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n as u64) as usize
    };
    for i in 0..400 {
        let mut off = below(300_000);
        let mut len = 1 + below([100, 5_000, 40_000, 200_000][i % 4]);
        if i % 3 == 0 {
            off -= off % BLOCK_SIZE;
        }
        if i % 5 == 0 {
            len = len.next_multiple_of(BLOCK_SIZE);
        }
        let data: alloc::vec::Vec<u8> = (0..len).map(|j| (i * 7 + j * 13) as u8).collect();
        assert_eq!(v.write_at(f, off as u64, &data).unwrap(), len);
        if copy.len() < off + len {
            copy.resize(off + len, 0);
        }
        copy[off..off + len].copy_from_slice(&data);
        if i % 20 == 0 || i > 390 {
            let mut got = vec![0u8; copy.len()];
            assert_eq!(v.read_at(f, 0, &mut got).unwrap(), copy.len());
            assert!(got == copy, "write {i}: {off} + {len}");
        }
    }
    assert!(v.check().ok());
}

#[test]
fn shrink_evicts_clean_nodes_and_keeps_dirty_ones() {
    let (mut v, dir, _big, reads) = small_cache_volume();
    for i in 0..FILES {
        let _ = v.lookup(dir, name(i).as_bytes()).unwrap();
    }
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    let f = v.create(dir, b"uncommitted", 0o644).unwrap();
    let payload = vec![0x3cu8; 2 * BLOCK_SIZE];
    assert_eq!(v.write_at(f, 0, &payload).unwrap(), payload.len());
    assert!(v.store.in_txn());

    // Counted now: the write took the nodes it changed out of the cache.
    let before = v.cache_nodes();
    let bytes_before = v.store.cache_bytes();
    let dirty = v.store.dirty_len();
    assert!(before > 20, "cache should be populated: {before}");
    assert!(dirty > 0);

    let freed = v.shrink_cache(5);
    assert_eq!(freed, 5);
    assert_eq!(v.cache_nodes(), before - 5);
    assert!(v.store.cache_bytes() < bytes_before);
    assert!(v.store.cache_accounting_ok());

    let rest = v.shrink_cache(usize::MAX);
    assert_eq!(rest, before - 5);
    assert_eq!(v.cache_nodes(), 0);
    assert_eq!(v.store.cache_bytes(), 0);
    assert!(v.store.cache_accounting_ok());
    assert_eq!(v.shrink_cache(10), 0);
    assert_eq!(v.store.dirty_len(), dirty);

    // Uncommitted data and directory entry stay intact in the transaction.
    assert!(v.store.in_txn());
    let found = v.lookup(dir, b"uncommitted").unwrap();
    assert_eq!(found, f);
    let mut got = vec![0u8; payload.len()];
    assert_eq!(v.read_at(f, 0, &mut got).unwrap(), payload.len());
    assert_eq!(got, payload);

    v.sync().unwrap();
    assert!(v.check().ok());
    let r0 = reads.get();
    let _ = v.lookup(dir, name(0).as_bytes()).unwrap();
    assert!(reads.get() > r0);
    assert!(v.cache_nodes() > 0);
}

#[test]
fn shrink_respects_second_chance_order() {
    let (mut v, dir, _big, reads) = small_cache_volume();
    v.shrink_cache(usize::MAX);
    assert_eq!(v.cache_nodes(), 0);

    let hot_name = name(FILES - 1);
    let _ = v.lookup(dir, hot_name.as_bytes()).unwrap();
    let _ = v.lookup(dir, hot_name.as_bytes()).unwrap();
    let before_hot = v.cache_nodes();
    assert!(before_hot > 0);

    for i in 0..FILES {
        if v.cache_nodes() >= before_hot + 8 {
            break;
        }
        let _ = v.lookup(dir, name(i).as_bytes()).unwrap();
    }
    let filled = v.cache_nodes();
    assert!(
        filled >= before_hot + 8,
        "filled {filled}, base {before_hot}"
    );

    // Cold leaves (used == false) are evicted before the hot leaf (used == true).
    assert_eq!(v.shrink_cache(4), 4);
    assert_eq!(v.cache_nodes(), filled - 4);
    assert!(v.store.cache_accounting_ok());
    let r0 = reads.get();
    let _ = v.lookup(dir, hot_name.as_bytes()).unwrap();
    assert_eq!(reads.get(), r0, "hot leaf should survive partial shrink");

    let left = v.cache_nodes();
    assert_eq!(v.shrink_cache(usize::MAX), left);
    assert_eq!(v.cache_nodes(), 0);
    assert_eq!(v.store.cache_bytes(), 0);
    assert!(v.store.cache_accounting_ok());
    let r1 = reads.get();
    let _ = v.lookup(dir, hot_name.as_bytes()).unwrap();
    assert!(reads.get() > r1, "full shrink must drop hot leaf too");
}
