// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Bounded-memory fsck. A counting
//! allocator (test binary only) measures the checker's peak heap use per
//! thread, so tests running in parallel do not disturb it.

use core::cell::{Cell, RefCell};
use std::alloc::{GlobalAlloc, Layout, System};

use alloc::{format, string, vec};

use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::BlockBits;

struct Counting;

std::thread_local! {
    static CUR: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
    /// Bytes that no block given back may have, and where the first one was
    /// given back that did.
    static SECRET: Cell<Option<&'static [u8; 8]>> = const { Cell::new(None) };
    /// New memory is zero: what others left in it is not found by `look`.
    static CLEAR: Cell<bool> = const { Cell::new(false) };
    static LEFT: RefCell<Option<string::String>> = const { RefCell::new(None) };
}

/// Look for `SECRET` in a block that is given back.
fn look(p: *const u8, l: Layout) {
    let Ok(Some(secret)) = SECRET.try_with(Cell::get) else {
        return;
    };
    let mut same = 0;
    for i in 0..l.size() {
        // SAFETY: the block is still allocated and has `l.size()` bytes.
        let b = unsafe { p.add(i).read_volatile() };
        same = if b == secret[same] {
            same + 1
        } else {
            usize::from(b == secret[0])
        };
        if same == secret.len() {
            SECRET.set(None);
            let at = std::backtrace::Backtrace::force_capture();
            LEFT.set(Some(format!("{} bytes, at {i}:\n{at}", l.size())));
            return;
        }
    }
}

/// Before anything that a test with `leaves_nothing` allocates.
pub(crate) fn only_clear_memory() {
    CLEAR.set(true);
}

/// Overwrite the new bytes of a block from `from` on, if the test wants it.
fn clear(p: *mut u8, from: usize, size: usize) {
    if CLEAR.try_with(Cell::get) == Ok(true) && from < size {
        // SAFETY: the block has `size` bytes, and nobody has used these yet.
        unsafe { p.add(from).write_bytes(0, size - from) };
    }
}

/// Run `f`: no block it gives back may have `secret` in it.
#[track_caller]
pub(crate) fn leaves_nothing<T>(secret: &'static [u8; 8], f: impl FnOnce() -> T) -> T {
    assert!(secret[1..].iter().all(|&b| b != secret[0]));
    assert!(CLEAR.get(), "only_clear_memory() first");
    LEFT.set(None);
    SECRET.set(Some(secret));
    let out = f();
    SECRET.set(None);
    if let Some(left) = LEFT.take() {
        panic!("{secret:02x?} left in {left}");
    }
    out
}

fn track(add: usize, sub: usize) {
    let _ = CUR.try_with(|c| {
        let v = c.get().saturating_add(add).saturating_sub(sub);
        c.set(v);
        let _ = PEAK.try_with(|p| p.set(p.get().max(v)));
    });
}

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counters are thread-local cells with const initialisers (no allocation,
// no destructor), updated with `try_with` so thread teardown is safe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            clear(p, 0, l.size());
            let _ = ALLOCATED.try_with(|a| a.set(a.get().saturating_add(l.size())));
            track(l.size(), 0);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: forwarded with the caller's layout.
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            let _ = ALLOCATED.try_with(|a| a.set(a.get().saturating_add(l.size())));
            track(l.size(), 0);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        look(p, l);
        // SAFETY: `p` was allocated by `System` with layout `l`.
        unsafe { System.dealloc(p, l) };
        track(0, l.size());
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        look(p, l);
        // SAFETY: `p` was allocated by `System` with layout `l`.
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            clear(q, l.size(), new);
            let _ = ALLOCATED.try_with(|a| a.set(a.get().saturating_add(new)));
            track(new, l.size());
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// `f` allocates for a test device, not for the volume under test.
pub(crate) fn uncounted<T>(f: impl FnOnce() -> T) -> T {
    let was = (CUR.get(), PEAK.get(), ALLOCATED.get());
    let out = f();
    CUR.set(was.0);
    PEAK.set(was.1);
    ALLOCATED.set(was.2);
    out
}

/// Peak heap bytes above the starting level while `f` runs (this thread).
pub(crate) fn peak_of<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = CUR.with(Cell::get);
    PEAK.with(|p| p.set(base));
    let out = f();
    (out, PEAK.with(Cell::get).saturating_sub(base))
}

fn allocated_of<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    ALLOCATED.with(|a| a.set(0));
    let (out, peak) = peak_of(f);
    (out, ALLOCATED.with(Cell::get), peak)
}

/// A volume with one file of `mib` MiB written in 1 MiB steps.
fn volume_with_file(mib: usize) -> Volume<crate::storage::MemoryDisk> {
    let mut v = vol(24_576, 8192);
    let root = v.root().unwrap();
    let f = v.create(root, b"big", 0o644).unwrap();
    let chunk = vec![0x5au8; 1 << 20];
    for i in 0..mib {
        v.write_at(f, (i << 20) as u64, &chunk).unwrap();
    }
    clean(&mut v);
    v
}

#[test]
fn block_bits_set_test_and_iterate() {
    let mut b = BlockBits::default();
    assert!(b.insert(5));
    assert!(!b.insert(5));
    assert_eq!(b.insert_run(4, 4), 1);
    assert!(b.contains(7) && !b.contains(8));
    let far = 3 * super::store::BITS_CHUNK + 1;
    b.insert(far);
    assert_eq!(b.iter_set().collect::<vec::Vec<_>>(), vec![4, 5, 6, 7, far]);
    assert_eq!(
        b.bytes(),
        2 * super::format::BLOCK,
        "two lazily allocated chunks"
    );
}

#[test]
fn fsck_memory_does_not_grow_with_mapped_data_blocks() {
    // Once the data pass kept several map entries per mapped
    // block (on the order of 100 bytes each). Now mappings are runs and
    // per-block facts are window bitmaps. What remains per block is the
    // window's checksum items (4 bytes per block), so memory is bounded by
    // the window, not the volume.
    let mut small = volume_with_file(32);
    let mut large = volume_with_file(64);
    let g = u64::from(large.store.label.block_group_blocks);
    let win = super::fsck::CheckOptions { window_blocks: g };
    let (rs, ps) = peak_of(|| small.check());
    let (rl, pl) = peak_of(|| large.check());
    let (rws, pws) = peak_of(|| small.check_with(&win));
    let (rwl, pwl) = peak_of(|| large.check_with(&win));
    for r in [&rs, &rl, &rws, &rwl] {
        assert!(r.ok(), "{:?}", r.problems);
    }
    let more = 8192u64;
    let grow = pl.saturating_sub(ps) as u64;
    let grow_w = pwl.saturating_sub(pws) as u64;
    std::println!(
        "fsck peak heap, one window: 32 MiB file {ps} B, 64 MiB file {pl} B ({} B per added block)",
        grow / more
    );
    std::println!(
        "fsck peak heap, one group ({g} blocks) per window: 32 MiB file {pws} B, 64 MiB file {pwl} B (growth {grow_w} B)"
    );
    assert!(grow < 8 * more, "{grow} bytes for {more} more blocks");
    assert!(grow_w < 16 * 1024, "windowed growth {grow_w} bytes");
}

/// A per-volume node-cache cap bounds the heap of a mounted
/// volume. With a 64-node cap, reading every file of a 2,000-file volume
/// and writing 64 KiB calls stay within a few hundred KiB; the volume is
/// correct under a cap of 1 node (every node read from the device).
#[test]
fn node_cache_cap_bounds_heap_and_keeps_the_volume_correct() {
    let mut v = vol(16_384, 4096);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for d in 0..10u32 {
        let dd = v
            .mkdir(root, alloc::format!("d{d}").as_bytes(), 0o755)
            .unwrap();
        for i in 0..200u32 {
            let f = v
                .create(dd, alloc::format!("f{i:05}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &vec![i as u8; 8192]).unwrap();
            files.push((d, i));
        }
    }
    let dev = v.unmount().unwrap();
    for cap in [64usize, 1] {
        let mut v = Volume::mount(dev.clone(), false, (5000, 0)).unwrap();
        v.set_cache_limit(cap);
        let root = v.root().unwrap();
        let (_, p_read) = peak_of(|| {
            let mut buf = vec![0u8; 8192];
            for (d, i) in &files {
                let dd = v.lookup(root, alloc::format!("d{d}").as_bytes()).unwrap();
                let f = v.lookup(dd, alloc::format!("f{i:05}").as_bytes()).unwrap();
                v.read_at(f, 0, &mut buf).unwrap();
                assert!(buf.iter().all(|&x| x == *i as u8));
            }
        });
        let big = v.create(root, b"big", 0o644).unwrap();
        let k64 = vec![7u8; 64 * 1024];
        let (_, p_write) = peak_of(|| {
            for j in 0..32u64 {
                v.write_at(big, j * 65536, &k64).unwrap();
            }
        });
        std::println!(
            "R1 cap {cap}: read-all peak {} KiB, 64 KiB writes peak {} KiB",
            p_read / 1024,
            p_write / 1024
        );
        if cap == 64 {
            assert!(p_read < 400 * 1024, "read peak {} KiB", p_read / 1024);
            assert!(p_write < 600 * 1024, "write peak {} KiB", p_write / 1024);
        }
        clean(&mut v);
        let mut v = Volume::mount(v.unmount().unwrap(), false, (6000, 0)).unwrap();
        v.set_cache_limit(cap);
        clean(&mut v);
    }
}

/// Heap bytes in use on this thread now (counting allocator).
pub(crate) fn in_use() -> usize {
    CUR.with(Cell::get)
}

#[test]
fn savepoint_create_allocation_baseline() {
    const BEFORE_ALLOCATED: [usize; 3] = [525_685, 1_871_390, 3_692_947];
    const BEFORE_PEAK: [usize; 3] = [461_810, 1_818_380, 3_633_817];
    let mut after_allocated = [0usize; 3];
    let mut after_peak = [0usize; 3];
    let mut undo_entries = [0usize; 3];
    for n in [1_000usize, 4_000, 8_000] {
        let index = match n {
            1_000 => 0,
            4_000 => 1,
            8_000 => 2,
            _ => unreachable!(),
        };
        let mut v = vol(65_536, 1024);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 100_000,
        })
        .unwrap();
        let root = v.root().unwrap();
        for i in 0..n {
            let name = alloc::format!("f{i:05}");
            v.create(root, name.as_bytes(), 0o644).unwrap();
        }
        let name = alloc::format!("measured-{n}");
        let (_, allocated, peak) = allocated_of(|| v.create(root, name.as_bytes(), 0o644).unwrap());
        after_allocated[index] = allocated;
        after_peak[index] = peak;
        undo_entries[index] =
            super::store::Store::<crate::storage::MemoryDisk>::test_last_undo_entries();
        std::println!(
            "SAVEPOINT_COST n={n} before_allocated_bytes={} before_peak_heap_bytes={} after_allocated_bytes={allocated} after_peak_heap_bytes={peak} undo_entries={}",
            BEFORE_ALLOCATED[index],
            BEFORE_PEAK[index],
            undo_entries[index]
        );
    }
    assert!(
        after_allocated[2] <= after_allocated[0] * 3 / 2,
        "8k allocation {} B grew beyond 1.5x 1k {} B",
        after_allocated[2],
        after_allocated[0]
    );
    assert!(
        after_allocated[2] < 128 * 1024,
        "8k create allocated {} B",
        after_allocated[2]
    );
    assert!(
        undo_entries[2] <= undo_entries[0],
        "journal entries grew with batch: {undo_entries:?}"
    );
    assert!(
        undo_entries[1] <= undo_entries[0] + 2,
        "journal entries unexpectedly grew: {undo_entries:?}"
    );
    assert!(
        after_peak[2] > 0,
        "counting allocator did not observe the measured create"
    );
}

/// A cache bounded only in nodes is not
/// bounded in bytes (a leaf of many small items costs up to about 9 KiB).
/// `MountOptions::cache_bytes` / `set_cache_bytes` bound it in bytes for any
/// on-disk state: here leaves of many small items (a 4,000-entry
/// directory). The cache never holds more than the limit, its accounting
/// matches the cached nodes, the heap a full read keeps is within the
/// limit, and the limit acts at mount, after commits and when lowered.
#[test]
fn cache_bytes_bounds_the_node_cache_for_any_tree_shape() {
    const BUDGET: usize = 64 * 1024;
    let mut v = vol(16_384, 4096);
    let root = v.root().unwrap();
    for i in 0..4000u32 {
        v.create(root, alloc::format!("e{i:04}").as_bytes(), 0o644)
            .unwrap();
    }
    let dev = v.unmount().unwrap();
    let read_all = |v: &mut Volume<crate::storage::MemoryDisk>| {
        let root = v.root().unwrap();
        let mut cookie = 0;
        let mut n = 0;
        loop {
            let ents = v.readdir(root, cookie, 256).unwrap();
            let Some(last) = ents.last() else { break };
            cookie = last.next;
            for e in &ents {
                if e.name.starts_with(b"e") {
                    let r = v.lookup(root, &e.name).unwrap();
                    v.getattr(r).unwrap();
                    n += 1;
                }
            }
        }
        assert_eq!(n, 4000);
    };
    // Without a byte limit the same read caches far more.
    let mut v = Volume::mount(dev.clone(), false, (5000, 0)).unwrap();
    read_all(&mut v);
    let unbounded = v.cache_bytes();
    assert!(v.store.cache_accounting_ok());
    drop(v);
    assert!(unbounded > 4 * BUDGET, "unbounded cache {unbounded} B");
    // With it: bounded at mount, through a full read, after commits.
    let opts = MountOptions {
        cache_bytes: Some(BUDGET),
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (5000, 0), &opts).unwrap();
    assert!(v.cache_bytes() <= BUDGET);
    let before = in_use();
    read_all(&mut v);
    let kept = in_use().saturating_sub(before);
    assert!(v.cache_bytes() <= BUDGET, "cache {} B", v.cache_bytes());
    assert!(v.store.cache_accounting_ok());
    assert!(
        kept <= BUDGET,
        "a full read keeps {kept} B, limit {BUDGET} B"
    );
    let root = v.root().unwrap();
    for i in 0..300u32 {
        v.create(root, alloc::format!("n{i:04}").as_bytes(), 0o644)
            .unwrap();
    }
    v.sync().unwrap();
    assert!(
        v.cache_bytes() <= BUDGET,
        "after commits {} B",
        v.cache_bytes()
    );
    assert!(v.store.cache_accounting_ok());
    // Lowered at run time: takes effect at once.
    v.set_cache_bytes(Some(16 * 1024));
    assert!(v.cache_bytes() <= 16 * 1024);
    assert!(v.store.cache_accounting_ok());
    read_all(&mut v);
    assert!(v.cache_bytes() <= 16 * 1024);
    // A limit below one node's size: nothing is cached, and reads stay
    // correct (every node from the device).
    v.set_cache_bytes(Some(100));
    assert_eq!(v.store.cache_len(), 0);
    read_all(&mut v);
    assert_eq!(
        v.cache_bytes(),
        0,
        "a node larger than the limit was cached"
    );
    assert_eq!(v.store.cache_len(), 0);
    // Both limits together: the node cap binds first here, then the byte
    // cap does.
    v.set_cache_bytes(Some(BUDGET));
    v.set_cache_limit(4);
    read_all(&mut v);
    assert!(v.store.cache_len() <= 4, "{} nodes", v.store.cache_len());
    assert!(v.cache_bytes() <= BUDGET);
    v.set_cache_limit(4096);
    v.set_cache_bytes(Some(8 * 1024));
    read_all(&mut v);
    assert!(v.cache_bytes() <= 8 * 1024, "{} B", v.cache_bytes());
    assert!(v.store.cache_len() >= 1, "small nodes still fit");
    assert!(v.store.cache_accounting_ok());
    v.set_cache_bytes(None);
    clean(&mut v);
    let mut v = Volume::mount(v.unmount().unwrap(), false, (6000, 0)).unwrap();
    clean(&mut v);
    std::println!(
        "R1b cache_bytes {BUDGET} B: unbounded read caches {unbounded} B; bounded read keeps {kept} B"
    );
}

/// The transient heap of one call, measured (not capped) on one fixture: a
/// fragmented volume like NexOS's budget fixture: 3,000 single-block holes
/// left by a deleted file, 1,500 files diverged from a snapshot that is deleted with
/// its drop pending (`reclaim_on_request`). Measured with no cache (the
/// call's own nodes only) and with a 64 KiB byte limit (plus what the call
/// leaves cached), for the first commit after a fresh mount, a second one,
/// and the cold first operations NexOS reported.
#[test]
fn call_transients_on_a_fragmented_volume_are_measured() {
    let mut v = vol(32_768, 4096);
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    for i in 0..3000u64 {
        v.write_at(a, i * 4096, &[1u8; 4096]).unwrap();
        v.write_at(b, i * 4096, &[2u8; 4096]).unwrap();
    }
    v.unlink(root, b"b").unwrap(); // 3,000 single-block holes
    let big = v.create(root, b"big", 0o644).unwrap();
    v.write_at(big, 0, &vec![9u8; 8 << 20]).unwrap();
    let d = v.mkdir(root, b"set", 0o755).unwrap();
    for i in 0..1500u32 {
        let f = v
            .create(d, alloc::format!("f{i:05}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, &[3u8; 3000]).unwrap();
    }
    let s = v.snapshot(b"s", true).unwrap();
    for i in 0..1500u32 {
        let f = v.lookup(d, alloc::format!("f{i:05}").as_bytes()).unwrap();
        v.write_at(f, 0, &[4u8; 3000]).unwrap();
    }
    let on_request = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.unmount().unwrap(), false, (5000, 0), &on_request).unwrap();
    v.delete_subvol(s).unwrap();
    assert!(v.reclaim_pending().unwrap());
    let base = v.unmount().unwrap();
    type Op = fn(&mut Volume<crate::storage::MemoryDisk>);
    let ops: [(&str, Op); 6] = [
        ("first commit (create)", |v| {
            let root = v.root().unwrap();
            v.create(root, b"new", 0o644).unwrap();
        }),
        ("unlink closed 8 MiB", |v| {
            let root = v.root().unwrap();
            v.unlink(root, b"big").unwrap();
        }),
        ("rename", |v| {
            let root = v.root().unwrap();
            v.rename(root, b"big", root, b"big2", 0).unwrap();
        }),
        ("rename-over", |v| {
            let root = v.root().unwrap();
            v.rename(root, b"big", root, b"a", 0).unwrap();
        }),
        ("shrinking truncate, 3,000 extents", |v| {
            let root = v.root().unwrap();
            let a = v.lookup(root, b"a").unwrap();
            v.truncate(a, 0).unwrap();
        }),
        ("reclaim(1) step", |v| {
            v.reclaim(1).unwrap();
        }),
    ];
    for (cap, bytes) in [(0usize, None), (4096, Some(64 * 1024))] {
        for (name, op) in ops {
            let o = MountOptions {
                cache_limit: cap,
                cache_bytes: bytes,
                ..on_request
            };
            let mut v = Volume::mount_with(base.clone(), false, (6000, 0), &o).unwrap();
            let before = in_use();
            let ((), peak) = peak_of(|| op(&mut v));
            let kept = in_use().saturating_sub(before);
            // A second, warm commit.
            let root = v.root().unwrap();
            let ((), warm) = peak_of(|| {
                v.create(root, b"warm", 0o644).unwrap();
            });
            std::println!(
                "TRANSIENT cap {cap} bytes {bytes:?}: {name}: peak {} KiB, kept {} KiB, next commit peak {} KiB",
                peak / 1024,
                kept / 1024,
                warm / 1024
            );
            // A ceiling for this fixture only (not a bound for every
            // on-disk state: `docs/API.md` 7).
            assert!(peak < 768 * 1024, "{name}: peak {} KiB", peak / 1024);
            if let Some(b) = bytes {
                assert!(v.cache_bytes() <= b);
            } else {
                assert_eq!(v.cache_bytes(), 0);
            }
        }
    }
}

/// Mount's fallback past a newer commit slot whose
/// trees fail validation emptied the cache but kept its byte total, so the
/// older slot started with phantom bytes: `cache_bytes()` over-reported and
/// the byte limit shrank. Here the newer slot's group tree is damaged,
/// after other roots were read and cached; the mounted older slot's
/// accounting must match its cache.
#[test]
fn mount_fallback_resets_the_cache_byte_count() {
    use super::format::GROUP_TREE;
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..50u32 {
        v.create(root, alloc::format!("a{i:03}").as_bytes(), 0o644)
            .unwrap();
    }
    let older = v.store.generation();
    v.create(root, b"newer", 0o644).unwrap();
    let newer = v.store.generation();
    assert!(newer > older);
    let group_root = v.store.root_of(GROUP_TREE).unwrap().block;
    let mut dev = v.unmount().unwrap();
    let mut b = [0u8; crate::storage::BLOCK_SIZE];
    crate::storage::BlockDevice::read_block(&dev, group_root, &mut b).unwrap();
    b[200] ^= 0xff; // the node's CRC no longer matches
    crate::storage::BlockDevice::write_block(&mut dev, group_root, &b).unwrap();
    for bytes in [None, Some(1 << 20)] {
        let opts = MountOptions {
            cache_bytes: bytes,
            ..MountOptions::default()
        };
        let v = Volume::mount_with(dev.clone(), false, (5000, 0), &opts).unwrap();
        assert!(v.store.generation() < newer, "fell back to an older slot");
        assert!(v.store.is_read_only());
        assert!(
            v.store.cache_accounting_ok(),
            "cache_bytes {} after fallback ({bytes:?})",
            v.cache_bytes()
        );
    }
}
