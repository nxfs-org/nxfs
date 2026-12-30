// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Fixed stack-budget verification for core NXFS operations.
//!
//! Measures high-water thread stack usage (bytes below caller SP, via `0xA5`
//! stack painting on an isolated thread) across baseline and kernel-module
//! operations on both
//! `MemoryDisk` (which may inline block reads) and `OpaqueDev` (an
//! `#[inline(never)]` block device modeling a driver such as NVMe):
//! 1. `mount` clean
//! 2. `mount` unclean (active ring + pending snapshot drop)
//! 3. `check()`
//! 4. one `reclaim(1)` step
//! 5. `create` forcing a B-tree leaf+parent split (`level 1 -> 2`)

use core::hint::black_box;
use std::sync::OnceLock;
use std::vec::Vec;

use super::format::FIRST_SUBVOL;
use super::fs::{Durability, MountOptions, Volume};
use super::tests::{HKEY, UUID};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

/// Opaque device wrapper whose `BlockDevice` methods are never inlined,
/// modeling a separate driver stack frame and preventing LTO from folding
/// block I/O buffers into `Volume`/`Store` frames.
#[derive(Clone)]
struct OpaqueDev {
    inner: MemoryDisk,
    state: [u64; 32],
}

impl OpaqueDev {
    fn new(inner: MemoryDisk) -> Self {
        Self {
            inner,
            state: [0; 32],
        }
    }
}

impl BlockDevice for OpaqueDev {
    #[inline(never)]
    fn read_block(&self, block_id: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        black_box(&self.state);
        self.inner.read_block(block_id, buf)
    }

    #[inline(never)]
    fn write_block(&mut self, block_id: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        black_box(&self.state);
        self.inner.write_block(block_id, buf)
    }

    #[inline(never)]
    fn total_blocks(&self) -> u64 {
        black_box(&self.state);
        self.inner.total_blocks()
    }

    #[inline(never)]
    fn flush(&mut self) -> Result<(), i32> {
        black_box(&self.state);
        self.inner.flush()
    }

    #[inline(never)]
    fn copies(&self, block: u64) -> usize {
        self.inner.copies(block)
    }

    #[inline(never)]
    fn read_copy(&self, block_id: u64, copy: usize, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.read_copy(block_id, copy, buf)
    }

    #[inline(never)]
    fn discard(&mut self, start_block: u64, count: u64) -> Result<(), i32> {
        self.inner.discard(start_block, count)
    }
}

/// Returns `(stack_addr, stack_size, caller_sp)` for the current pthread.
#[inline(never)]
unsafe fn current_stack_region() -> (*mut u8, usize, usize) {
    let mut marker: u8 = 0;
    let sp = (&raw mut marker) as usize;
    // SAFETY: `pthread_getattr_np` initializes `attr` for the calling thread
    // and `pthread_attr_destroy` releases it before returning.
    unsafe {
        let mut attr: libc::pthread_attr_t = core::mem::zeroed();
        let rc = libc::pthread_getattr_np(libc::pthread_self(), &mut attr);
        assert_eq!(rc, 0, "pthread_getattr_np failed: {rc}");
        let mut stack_addr: *mut libc::c_void = core::ptr::null_mut();
        let mut stack_size: libc::size_t = 0;
        let rc2 = libc::pthread_attr_getstack(&attr, &mut stack_addr, &mut stack_size);
        libc::pthread_attr_destroy(&mut attr);
        assert_eq!(rc2, 0, "pthread_attr_getstack failed: {rc2}");
        (stack_addr.cast::<u8>(), stack_size, sp)
    }
}

#[inline(never)]
fn call_isolated<R>(f: impl FnOnce() -> R) -> R {
    black_box(f())
}

/// Runs `f` on a fresh thread with `0xA5` stack painting and returns `(result,
/// peak_bytes_below_sp)`.
#[inline(never)]
fn measure_stack_peak<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> (R, usize) {
    const THREAD_STACK: usize = if cfg!(debug_assertions) {
        2 * 1024 * 1024
    } else {
        512 * 1024
    };
    const MARGIN_BOTTOM: usize = 32 * 1024;
    const MARGIN_TOP: usize = 512;

    let h = std::thread::Builder::new()
        .name("stack-paint".into())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            // SAFETY: queries only the calling thread's own pthread stack bounds.
            let (base, _size, sp) = unsafe { current_stack_region() };
            let low = (base as usize).saturating_add(MARGIN_BOTTOM);
            let high = sp.saturating_sub(MARGIN_TOP);
            assert!(high > low, "bad paint bounds: low={low:#x} high={high:#x}");
            // SAFETY: `[low, high)` lies strictly inside this thread's unused
            // stack below the current frame.
            unsafe {
                let mut p = high as *mut u8;
                while (p as usize) > low {
                    p = p.sub(1);
                    core::ptr::write_volatile(p, 0xA5);
                }
            }
            let out = call_isolated(f);
            let mut lowest_touched = sp;
            // SAFETY: `[low, high)` remains valid stack memory for reading back
            // the `0xA5` sentinel after `call_isolated` returns.
            unsafe {
                let mut p = low as *const u8;
                while (p as usize) < high {
                    if core::ptr::read_volatile(p) != 0xA5 {
                        lowest_touched = p as usize;
                        break;
                    }
                    p = p.add(1);
                }
            }
            (out, sp.saturating_sub(lowest_touched))
        })
        .expect("spawn stack measurement thread");
    h.join().expect("stack measurement thread panicked")
}

/// Runs `f` on a real 128 KiB thread stack (optimized builds) to prove the
/// operation fits in a 128 KiB stack end-to-end.
#[inline(never)]
fn verify_fits_128k<R: Send + 'static>(label: &str, f: impl FnOnce() -> R + Send + 'static) {
    if cfg!(debug_assertions) {
        return;
    }
    let h = std::thread::Builder::new()
        .name("stack-128k".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let _ = call_isolated(f);
        })
        .unwrap_or_else(|e| panic!("{label}: spawn 128 KiB thread: {e}"));
    h.join()
        .unwrap_or_else(|_| panic!("{label}: panicked on 128 KiB thread"));
}

#[derive(Clone)]
struct Fixtures {
    clean_1500: MemoryDisk,
    unclean_pending: MemoryDisk,
    reclaim_pending: MemoryDisk,
    pre_split: MemoryDisk,
    split_name: Vec<u8>,
}

fn on_request_opts() -> MountOptions {
    MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    }
}

fn build_fixtures() -> Fixtures {
    // 1. Clean 1,500-file volume (also used for clean mount and check()).
    let clean_1500 = {
        let mut v = Volume::format(MemoryDisk::new(32_768), UUID, HKEY, (1000, 0)).unwrap();
        let root = v.root().unwrap();
        for i in 0..1500u32 {
            let name = alloc::format!("f{i:05}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[i as u8; 3000]).unwrap();
        }
        v.unmount().unwrap()
    };

    // 2. Unclean volume with an active commit ring + pending snapshot drop + orphans.
    let unclean_pending = {
        let mut v =
            Volume::mount_with(clean_1500.clone(), false, (2000, 0), &on_request_opts()).unwrap();
        let root = v.root().unwrap();
        for round in 0..8u8 {
            let f = v.lookup(root, b"f00000").unwrap();
            v.write_at(f, 0, &[round; 16 * 4096]).unwrap();
        }
        let s = v.snapshot(b"snap", false).unwrap();
        for i in 10..60u32 {
            let name = alloc::format!("f{i:05}");
            let f = v.lookup(root, name.as_bytes()).unwrap();
            v.write_at(f, 0, &[0x99; 4096]).unwrap();
            v.unlink(root, name.as_bytes()).unwrap();
        }
        v.delete_subvol(s).unwrap();
        v.into_dev()
    };

    // 3. Volume with scattered unlinked orphans + snapshot drop for reclaim(1).
    let reclaim_pending = {
        let mut v =
            Volume::mount_with(clean_1500.clone(), false, (2000, 0), &on_request_opts()).unwrap();
        let root = v.root().unwrap();
        let s = v.snapshot(b"snap_r", true).unwrap();
        for idx in 0..200u32 {
            let i = idx * 7;
            let name = alloc::format!("f{i:05}");
            v.unlink(root, name.as_bytes()).unwrap();
        }
        v.delete_subvol(s).unwrap();
        v.unmount().unwrap()
    };

    // 4. Volume poised one `create()` before a level 1 -> 2 B-tree internal split.
    let (pre_split, split_name) = {
        let mut v = Volume::format(MemoryDisk::new(16_384), UUID, HKEY, (1000, 0)).unwrap();
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 4096,
        })
        .unwrap();
        let root = v.root().unwrap();
        let mut trigger_name = Vec::new();
        for i in 0..4000u32 {
            let mut name = alloc::format!("split_{i:05}_").into_bytes();
            name.resize(240, b'x');
            let sp = if v.store.root_of(FIRST_SUBVOL).unwrap().level == 1 {
                v.store.test_full_savepoint()
            } else {
                None
            };
            v.create(root, &name, 0o644).unwrap();
            if v.store.root_of(FIRST_SUBVOL).unwrap().level == 2 {
                let sp = sp.expect("level 1 -> 2 transition without level-1 savepoint");
                v.store.test_full_rollback(sp);
                trigger_name = name;
                break;
            }
        }
        assert!(
            !trigger_name.is_empty(),
            "failed to reach level 1 -> 2 split within 4000 creates"
        );
        assert_eq!(v.store.root_of(FIRST_SUBVOL).unwrap().level, 1);
        v.set_durability(Durability::PerCall).unwrap();
        assert_eq!(v.store.root_of(FIRST_SUBVOL).unwrap().level, 1);
        let img = v.unmount().unwrap();
        (img, trigger_name)
    };

    Fixtures {
        clean_1500,
        unclean_pending,
        reclaim_pending,
        pre_split,
        split_name,
    }
}

fn fixtures() -> &'static Fixtures {
    static FIX: OnceLock<Fixtures> = OnceLock::new();
    FIX.get_or_init(build_fixtures)
}

#[inline(never)]
fn op_mount_clean<D: BlockDevice>(dev: D) -> Volume<D> {
    Volume::mount(dev, false, (5000, 0)).unwrap()
}

#[inline(never)]
fn op_mount_ro_clean<D: BlockDevice>(dev: D) -> Volume<D> {
    Volume::mount(dev, true, (5000, 0)).unwrap()
}

#[inline(never)]
fn op_mount_unclean<D: BlockDevice>(dev: D) -> Volume<D> {
    Volume::mount(dev, false, (5000, 0)).unwrap()
}

#[inline(never)]
fn op_check<D: BlockDevice>(v: &mut Volume<D>) -> bool {
    v.check().ok()
}

#[inline(never)]
fn op_reclaim_one<D: BlockDevice>(v: &mut Volume<D>) -> u64 {
    v.reclaim(1).unwrap()
}

#[inline(never)]
fn op_create_split<D: BlockDevice>(v: &mut Volume<D>, name: &[u8]) {
    let root = v.root().unwrap();
    let before = v.store.root_of(FIRST_SUBVOL).unwrap().level;
    assert_eq!(before, 1);
    v.create(root, name, 0o644).unwrap();
    let after = v.store.root_of(FIRST_SUBVOL).unwrap().level;
    assert_eq!(after, 2, "expected level 1 -> 2 split on create");
}

#[inline(never)]
fn op_lookup<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    black_box(v.lookup(root, b"f00750").unwrap());
}

#[inline(never)]
fn op_getattr<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    black_box(v.getattr(f).unwrap());
}

#[inline(never)]
fn op_read<D: BlockDevice>(v: &mut Volume<D>, buf: &mut [u8]) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    black_box(v.read_at(f, 0, buf).unwrap());
}

#[inline(never)]
fn op_write_split<D: BlockDevice>(v: &mut Volume<D>, data: &[u8]) {
    let root = v.root().unwrap();
    let f = v.create(root, b"stack-write-split", 0o600).unwrap();
    black_box(v.write_at(f, 0, data).unwrap());
}

#[inline(never)]
fn op_unlink<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    v.unlink(root, b"f00750").unwrap();
    black_box(());
}

#[inline(never)]
fn op_rename<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    v.rename(root, b"f00750", root, b"stack-renamed", 0)
        .unwrap();
    black_box(());
}

#[inline(never)]
fn op_readdir<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    black_box(v.readdir(root, 0, 128).unwrap());
}

#[inline(never)]
fn op_fsync<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    v.fsync(f).unwrap();
    black_box(());
}

#[inline(never)]
fn op_truncate<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"stack-truncate").unwrap();
    v.truncate(f, 1).unwrap();
    black_box(());
}

#[inline(never)]
fn op_setattr<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    black_box(
        v.setattr(f, Some(0o640), None, None, None, Some((5000, 1)))
            .unwrap(),
    );
}

#[inline(never)]
fn op_xattr_set<D: BlockDevice>(v: &mut Volume<D>, value: &[u8]) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    v.set_xattr(f, b"user.stack", value, 0).unwrap();
    black_box(());
}

#[inline(never)]
fn op_xattr_get<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    black_box(v.get_xattr(f, b"user.stack").unwrap());
}

#[derive(Clone, Copy)]
enum BuildKind {
    Debug,
    Release,
    NexosSim,
}

fn active_build_kind() -> BuildKind {
    if cfg!(debug_assertions) {
        BuildKind::Debug
    } else if std::env::var("NXFS_STACK_PROFILE").as_deref() == Ok("nexos-sim") {
        BuildKind::NexosSim
    } else {
        BuildKind::Release
    }
}

struct Budgets {
    mount_ro_clean: usize,
    mount_clean: usize,
    mount_unclean: usize,
    check: usize,
    reclaim_one: usize,
    create_split: usize,
}

fn budgets_for(kind: BuildKind, opaque: bool) -> Budgets {
    match (kind, opaque) {
        (BuildKind::NexosSim, true) => Budgets {
            mount_ro_clean: 12 * 1024,
            mount_clean: 43_000,
            mount_unclean: 43_000,
            check: 18_000,
            reclaim_one: 10_500,
            create_split: 13_000,
        },
        (BuildKind::NexosSim, false) => Budgets {
            mount_ro_clean: 12 * 1024,
            mount_clean: 42_000,
            mount_unclean: 42_000,
            check: 18_000,
            reclaim_one: 10_000,
            create_split: 14_000,
        },
        (BuildKind::Release, true) => Budgets {
            mount_ro_clean: 12 * 1024,
            mount_clean: 42_000,
            mount_unclean: 41_000,
            check: 17_000,
            reclaim_one: 9_000,
            create_split: 19_500,
        },
        (BuildKind::Release, false) => Budgets {
            mount_ro_clean: 12 * 1024,
            mount_clean: 35_000,
            mount_unclean: 34_000,
            check: 17_000,
            reclaim_one: 8_500,
            create_split: 19_500,
        },
        // Unoptimized `debug` builds hold large unmerged frames.
        (BuildKind::Debug, true) => Budgets {
            mount_ro_clean: 176 * 1024,
            mount_clean: 176 * 1024,
            mount_unclean: 176 * 1024,
            check: 96 * 1024,
            reclaim_one: 80 * 1024,
            create_split: 80 * 1024,
        },
        (BuildKind::Debug, false) => Budgets {
            mount_ro_clean: 176 * 1024,
            mount_clean: 176 * 1024,
            mount_unclean: 176 * 1024,
            check: 96 * 1024,
            reclaim_one: 80 * 1024,
            create_split: 80 * 1024,
        },
    }
}

/// The limits were measured on x86-64. Frames on other processors differ a little: on
/// ARM, one call takes up to 680 bytes more.
const OTHER_PROCESSOR: usize = if cfg!(target_arch = "x86_64") {
    0
} else {
    1024
};

/// At most about a tenth above what was measured, so that growth is seen. The limit that
/// counts is the stack of a kernel thread, 16 KiB, with what its caller has on it already.
fn kernel_budget(kind: BuildKind, opaque: bool, op: &str) -> usize {
    if matches!(kind, BuildKind::Debug) {
        return 128 * 1024;
    }
    match (kind, opaque, op) {
        (BuildKind::Release, true, "lookup") => 3_700,
        (BuildKind::Release, true, "getattr") => 3_900,
        (BuildKind::Release, true, "read") => 10_500,
        (BuildKind::Release, true, "write_alloc_split") => 21_000,
        (BuildKind::Release, true, "unlink") => 10_500,
        (BuildKind::Release, true, "rename") => 11_200,
        (BuildKind::Release, true, "readdir") => 4_100,
        (BuildKind::Release, true, "fsync_commit") => 8_200,
        (BuildKind::Release, true, "truncate_block") => 10_300,
        (BuildKind::Release, true, "setattr") => 10_300,
        (BuildKind::Release, true, "xattr_set_extent") => 16_000,
        (BuildKind::Release, true, "xattr_get_extent") => 3_200,
        (BuildKind::Release, false, "lookup") => 3_700,
        (BuildKind::Release, false, "getattr") => 3_900,
        (BuildKind::Release, false, "read") => 10_000,
        (BuildKind::Release, false, "write_alloc_split") => 21_000,
        (BuildKind::Release, false, "unlink") => 10_300,
        (BuildKind::Release, false, "rename") => 11_000,
        (BuildKind::Release, false, "readdir") => 4_000,
        (BuildKind::Release, false, "fsync_commit") => 8_200,
        (BuildKind::Release, false, "truncate_block") => 10_600,
        (BuildKind::Release, false, "setattr") => 10_300,
        (BuildKind::Release, false, "xattr_set_extent") => 16_000,
        (BuildKind::Release, false, "xattr_get_extent") => 3_200,
        (BuildKind::NexosSim, true, "lookup") => 3_600,
        (BuildKind::NexosSim, true, "getattr") => 3_900,
        (BuildKind::NexosSim, true, "read") => 5_300,
        (BuildKind::NexosSim, true, "write_alloc_split") => 9_300,
        (BuildKind::NexosSim, true, "unlink") => 8_900,
        (BuildKind::NexosSim, true, "rename") => 8_900,
        (BuildKind::NexosSim, true, "readdir") => 3_800,
        (BuildKind::NexosSim, true, "fsync_commit") => 7_800,
        (BuildKind::NexosSim, true, "truncate_block") => 9_900,
        (BuildKind::NexosSim, true, "setattr") => 9_400,
        (BuildKind::NexosSim, true, "xattr_set_extent") => 9_000,
        (BuildKind::NexosSim, true, "xattr_get_extent") => 3_700,
        (BuildKind::NexosSim, false, "lookup") => 3_300,
        (BuildKind::NexosSim, false, "getattr") => 3_600,
        (BuildKind::NexosSim, false, "read") => 4_900,
        (BuildKind::NexosSim, false, "write_alloc_split") => 9_900,
        (BuildKind::NexosSim, false, "unlink") => 9_000,
        (BuildKind::NexosSim, false, "rename") => 9_400,
        (BuildKind::NexosSim, false, "readdir") => 3_700,
        (BuildKind::NexosSim, false, "fsync_commit") => 7_800,
        (BuildKind::NexosSim, false, "truncate_block") => 10_000,
        (BuildKind::NexosSim, false, "setattr") => 10_000,
        (BuildKind::NexosSim, false, "xattr_set_extent") => 9_200,
        (BuildKind::NexosSim, false, "xattr_get_extent") => 3_400,
        _ => panic!("missing stack budget for {op}"),
    }
}

fn measure_device_suite<D, F>(
    dev_name: &str,
    opaque: bool,
    wrap: F,
    kind: BuildKind,
    failures: &mut Vec<String>,
) where
    D: BlockDevice + Clone + Send + 'static,
    F: Fn(MemoryDisk) -> D,
{
    let fx = fixtures();
    let b = budgets_for(kind, opaque);

    // 1. clean read-only mount
    let d0 = wrap(fx.clean_1500.clone());
    let d0_128 = d0.clone();
    let (v_ro_clean, pk_ro_clean) = measure_stack_peak(move || op_mount_ro_clean(d0));
    drop(v_ro_clean);
    verify_fits_128k(&alloc::format!("{dev_name}/mount_ro_clean"), move || {
        op_mount_ro_clean(d0_128)
    });

    // 2. mount clean
    let d1 = wrap(fx.clean_1500.clone());
    let d1_128 = d1.clone();
    let (v_clean, pk_clean) = measure_stack_peak(move || op_mount_clean(d1));
    drop(v_clean);
    verify_fits_128k(&alloc::format!("{dev_name}/mount_clean"), move || {
        op_mount_clean(d1_128)
    });

    // 3. mount unclean (active ring + pending drop)
    let d2 = wrap(fx.unclean_pending.clone());
    let d2_128 = d2.clone();
    let (v_unclean, pk_unclean) = measure_stack_peak(move || op_mount_unclean(d2));
    drop(v_unclean);
    verify_fits_128k(&alloc::format!("{dev_name}/mount_unclean"), move || {
        op_mount_unclean(d2_128)
    });

    // 4. check()
    let mut vc = op_mount_clean(wrap(fx.clean_1500.clone()));
    let ((ok, _), pk_check) = measure_stack_peak(move || {
        let ok = op_check(&mut vc);
        (ok, vc)
    });
    assert!(ok, "{dev_name}: fsck check failed");
    let mut vc_128 = op_mount_clean(wrap(fx.clean_1500.clone()));
    verify_fits_128k(&alloc::format!("{dev_name}/check"), move || {
        let ok = op_check(&mut vc_128);
        assert!(ok);
    });

    // 5. reclaim(1)
    let mut vr = Volume::mount_with(
        wrap(fx.reclaim_pending.clone()),
        false,
        (4000, 0),
        &on_request_opts(),
    )
    .unwrap();
    let ((_done, _), pk_reclaim) = measure_stack_peak(move || {
        let done = op_reclaim_one(&mut vr);
        (done, vr)
    });
    let mut vr_128 = Volume::mount_with(
        wrap(fx.reclaim_pending.clone()),
        false,
        (4000, 0),
        &on_request_opts(),
    )
    .unwrap();
    verify_fits_128k(&alloc::format!("{dev_name}/reclaim_1"), move || {
        op_reclaim_one(&mut vr_128)
    });

    // 6. deepest write path (`create` forcing B-tree leaf + parent split)
    let mut vs = Volume::mount(wrap(fx.pre_split.clone()), false, (4000, 0)).unwrap();
    let split_name = fx.split_name.clone();
    let (_, pk_split) = measure_stack_peak(move || {
        op_create_split(&mut vs, &split_name);
        vs
    });
    let mut vs_128 = Volume::mount(wrap(fx.pre_split.clone()), false, (4000, 0)).unwrap();
    let split_name_128 = fx.split_name.clone();
    verify_fits_128k(&alloc::format!("{dev_name}/create_split"), move || {
        op_create_split(&mut vs_128, &split_name_128);
    });

    let rows = [
        ("mount_ro_clean", pk_ro_clean, b.mount_ro_clean),
        ("mount_clean", pk_clean, b.mount_clean),
        ("mount_unclean", pk_unclean, b.mount_unclean),
        ("check", pk_check, b.check),
        ("reclaim_1", pk_reclaim, b.reclaim_one),
        ("create_split", pk_split, b.create_split),
    ];
    for (op, peak, limit) in rows {
        let limit = limit + OTHER_PROCESSOR;
        let status = if peak <= limit { "OK" } else { "OVER" };
        std::println!(
            "STACK_BUDGET {dev_name:<10} {op:<14} peak={peak:>6} B ({:.1} KiB) budget={limit:>6} B ({:.1} KiB) [{status}]",
            peak as f64 / 1024.0,
            limit as f64 / 1024.0,
        );
        if peak > limit {
            failures.push(alloc::format!(
                "{dev_name}/{op}: measured {peak} B > budget {limit} B"
            ));
        }
    }
}

fn measure_kernel_ops<D, F>(
    dev_name: &str,
    opaque: bool,
    wrap: F,
    kind: BuildKind,
    failures: &mut Vec<String>,
) where
    D: BlockDevice + Send + 'static,
    F: Fn(MemoryDisk) -> D + Copy,
{
    let base = &fixtures().clean_1500;
    let mount = |d: MemoryDisk| op_mount_clean(wrap(d));
    let mut report = |op: &str, peak: usize| {
        let budget = kernel_budget(kind, opaque, op) + OTHER_PROCESSOR;
        let status = if peak <= budget { "OK" } else { "OVER" };
        std::println!(
            "STACK_KERNEL {dev_name:<10} {op:<18} peak={peak:>6} B ({:.1} KiB) budget={budget:>6} B [{status}]",
            peak as f64 / 1024.0,
        );
        if peak > budget {
            failures.push(alloc::format!(
                "{dev_name}/{op}: measured {peak} B > budget {budget} B"
            ));
        }
    };

    let mut v = mount(base.clone());
    let (_, peak) = measure_stack_peak(move || {
        op_lookup(&mut v);
        v
    });
    report("lookup", peak);

    let mut v = mount(base.clone());
    let (_, peak) = measure_stack_peak(move || {
        op_getattr(&mut v);
        v
    });
    report("getattr", peak);

    let mut v = mount(base.clone());
    let mut read_buf = alloc::vec![0; 3000];
    let (_, peak) = measure_stack_peak(move || {
        op_read(&mut v, &mut read_buf);
        (v, read_buf)
    });
    report("read", peak);

    let mut v = mount(base.clone());
    let write_buf = alloc::vec![0x5a; (super::fs::WRITE_TXN_BLOCKS as usize + 1) * BLOCK_SIZE + 1];
    let (_, peak) = measure_stack_peak(move || {
        op_write_split(&mut v, &write_buf);
        v
    });
    report("write_alloc_split", peak);

    let mut v = mount(base.clone());
    let (_, peak) = measure_stack_peak(move || {
        op_unlink(&mut v);
        v
    });
    report("unlink", peak);

    let mut v = mount(base.clone());
    let (_, peak) = measure_stack_peak(move || {
        op_rename(&mut v);
        v
    });
    report("rename", peak);

    let mut v = mount(base.clone());
    let (_, peak) = measure_stack_peak(move || {
        op_readdir(&mut v);
        v
    });
    report("readdir", peak);

    let mut v = mount(base.clone());
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 4096,
    })
    .unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    v.write_at(f, 3000, &[0xa5; 4096]).unwrap();
    let (_, peak) = measure_stack_peak(move || {
        op_fsync(&mut v);
        v
    });
    report("fsync_commit", peak);

    let mut v = mount(base.clone());
    let root = v.root().unwrap();
    let f = v.create(root, b"stack-truncate", 0o600).unwrap();
    v.write_at(f, 0, &alloc::vec![0x6b; 2 * BLOCK_SIZE])
        .unwrap();
    let (_, peak) = measure_stack_peak(move || {
        op_truncate(&mut v);
        v
    });
    report("truncate_block", peak);

    let mut v = mount(base.clone());
    let (_, peak) = measure_stack_peak(move || {
        op_setattr(&mut v);
        v
    });
    report("setattr", peak);

    let mut v = mount(base.clone());
    let xattr = alloc::vec![0x3c; 4 * BLOCK_SIZE];
    let (_, peak) = measure_stack_peak(move || {
        op_xattr_set(&mut v, &xattr);
        v
    });
    report("xattr_set_extent", peak);

    let mut v = mount(base.clone());
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f00750").unwrap();
    v.set_xattr(f, b"user.stack", &[0x3c; 4 * BLOCK_SIZE], 0)
        .unwrap();
    let (_, peak) = measure_stack_peak(move || {
        op_xattr_get(&mut v);
        v
    });
    report("xattr_get_extent", peak);
}

#[test]
fn fixed_stack_budgets_hold_for_memory_and_opaque_devices() {
    let kind = active_build_kind();
    let kind_name = match kind {
        BuildKind::Debug => "debug",
        BuildKind::Release => "release",
        BuildKind::NexosSim => "nexos-sim",
    };
    std::println!("STACK_BUDGET profile={kind_name}");
    let mut failures = Vec::new();
    measure_device_suite("OpaqueDev", true, OpaqueDev::new, kind, &mut failures);
    measure_device_suite("MemoryDisk", false, |d| d, kind, &mut failures);
    assert!(
        failures.is_empty(),
        "stack budget exceeded ({kind_name}):\n  {}",
        failures.join("\n  ")
    );
}

#[test]
fn kernel_operation_stack_usage_is_measured() {
    let kind = active_build_kind();
    let mut failures = Vec::new();
    measure_kernel_ops("OpaqueDev", true, OpaqueDev::new, kind, &mut failures);
    measure_kernel_ops("MemoryDisk", false, |d| d, kind, &mut failures);
    assert!(
        failures.is_empty(),
        "stack budget exceeded:\n  {}",
        failures.join("\n  ")
    );
}
