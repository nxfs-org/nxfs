// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! File data through the C ABI: random writes and truncates against a byte
//! model, crash images at every device write, injected device errors, and the
//! promise that an admitted page never fails for lack of space.

use super::*;

const PAGE: usize = nxfs::BLOCK_SIZE;

/// Small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// Random, or repetitive so that LZ4 stores it compressed.
    fn data(&mut self, len: usize) -> Vec<u8> {
        if self.below(3) == 0 {
            let b = self.next() as u8;
            return (0..len).map(|i| b.wrapping_add((i / 512) as u8)).collect();
        }
        (0..len).map(|_| self.next() as u8).collect()
    }
}

/// What the shim's inode would hold.
#[derive(Clone, Debug, Default, PartialEq)]
struct Model {
    data: Vec<u8>,
    mtime: (i64, u32),
    ctime: (i64, u32),
}

impl Model {
    fn write(&mut self, off: usize, data: &[u8]) {
        let end = off + data.len();
        if self.data.len() < end {
            self.data.resize(end, 0);
        }
        self.data[off..end].copy_from_slice(data);
    }
}

/// A read-write mount of `img`.
struct Mount {
    img: Box<TestImage>,
    nblocks: u64,
    fs: *mut NxfsK,
    root: u64,
    clock: i64,
}

impl Mount {
    fn new(disk: MemoryDisk, flags: u32) -> Self {
        let nblocks = disk.total_blocks();
        let mut m = Self {
            img: Box::new(TestImage {
                disk: Mutex::new(disk),
            }),
            nblocks,
            fs: ptr::null_mut(),
            root: 0,
            clock: 10_000,
        };
        m.mount(flags);
        m
    }

    fn mount(&mut self, flags: u32) {
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM | flags, self.clock, 0);
        let dev = (&mut *self.img as *mut TestImage).cast();
        let rc = unsafe { nxfs_k_mount_ex(dev, self.nblocks, &opts, &mut self.fs) };
        assert_eq!(rc, 0);
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(self.fs, &mut root) }, 0);
        self.root = root.ino;
    }

    fn tick(&mut self) -> i64 {
        self.clock += 1;
        self.clock
    }

    fn umount_clean(&mut self) {
        let t = self.tick();
        assert_eq!(unsafe { nxfs_k_umount_clean(self.fs, t, 0) }, 0);
        self.fs = ptr::null_mut();
    }

    fn disk(&self) -> MemoryDisk {
        self.img.disk.lock().unwrap().clone()
    }

    fn create(&mut self, name: &[u8]) -> Result<u64, i32> {
        let t = self.tick();
        let mut a = NxfsKAttr::default();
        let rc = unsafe {
            let (n, len) = (name.as_ptr(), name.len());
            nxfs_k_create(self.fs, self.root, n, len, 0o644, 0, 0, t, 0, &mut a)
        };
        if rc == 0 { Ok(a.ino) } else { Err(rc) }
    }

    fn unlink(&mut self, name: &[u8]) -> i32 {
        let t = self.tick();
        unsafe { nxfs_k_unlink(self.fs, self.root, name.as_ptr(), name.len(), t, 0) }
    }

    /// Write with both times set to `at`.
    fn write(&mut self, ino: u64, off: usize, data: &[u8], at: i64, flags: u32) -> i32 {
        let now = self.tick();
        let times = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MTIME | NXFS_K_ATTR_CTIME,
            mtime_sec: at,
            mtime_nsec: 7,
            ctime_sec: at,
            ctime_nsec: 7,
            ..NxfsKSetAttr::default()
        };
        let mut a = NxfsKAttr::default();
        let rc = unsafe {
            let (p, len) = (data.as_ptr(), data.len());
            let off = off as u64;
            nxfs_k_write(self.fs, ino, off, p, len, &times, flags, now, 0, &mut a)
        };
        if rc == 0 {
            assert_eq!(a.ino, ino);
            assert!(a.size >= (off + data.len()) as u64);
            assert_eq!((a.mtime_sec, a.mtime_nsec), (at, 7));
        }
        rc
    }

    fn truncate(&mut self, ino: u64, size: usize, at: i64) -> i32 {
        let now = self.tick();
        let req = NxfsKSetAttr {
            valid: NXFS_K_ATTR_SIZE | NXFS_K_ATTR_MTIME | NXFS_K_ATTR_CTIME,
            size: size as u64,
            mtime_sec: at,
            ctime_sec: at,
            mtime_nsec: 7,
            ctime_nsec: 7,
            ..NxfsKSetAttr::default()
        };
        let mut a = NxfsKAttr::default();
        let rc = unsafe { nxfs_k_setattr(self.fs, ino, &req, now, 0, &mut a) };
        if rc == 0 {
            assert_eq!(a.size, size as u64);
        }
        rc
    }

    fn fsync(&mut self, ino: u64) -> i32 {
        let t = self.tick();
        unsafe { nxfs_k_fsync(self.fs, ino, t, 0) }
    }

    fn commit(&mut self) -> i32 {
        let t = self.tick();
        unsafe { nxfs_k_commit_batch(self.fs, t, 0) }
    }

    /// Commit, then reclaim until nothing is left to do.
    fn reclaim(&mut self) {
        loop {
            assert_eq!(self.commit(), 0);
            let (t, mut more) = (self.tick(), 0);
            let rc = unsafe { nxfs_k_reclaim_step(self.fs, 16, 1, t, 0, &mut more) };
            assert_eq!(rc, 0);
            if more == 0 {
                break;
            }
        }
    }

    fn state(&self, ino: u64) -> Model {
        let mut a = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_getattr(self.fs, ino, &mut a) }, 0);
        let mut data = alloc::vec![0xeeu8; a.size as usize + 10];
        let n = unsafe { nxfs_k_read(self.fs, ino, 0, data.as_mut_ptr(), data.len()) };
        assert_eq!(n, a.size as isize);
        data.truncate(n as usize);
        Model {
            data,
            mtime: (a.mtime_sec, a.mtime_nsec),
            ctime: (a.ctime_sec, a.ctime_nsec),
        }
    }

    fn check(&self, ino: u64, want: &Model, what: &str) {
        let got = self.state(ino);
        assert_eq!(got.data.len(), want.data.len(), "{what}: size");
        if let Some(at) = (0..got.data.len()).find(|&i| got.data[i] != want.data[i]) {
            panic!("{what}: first wrong byte at {at} of {}", got.data.len());
        }
        assert_eq!((got.mtime, got.ctime), (want.mtime, want.ctime), "{what}");
    }

    fn aborted(&self) -> bool {
        unsafe { nxfs_k_is_aborted(self.fs) == 1 }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if !self.fs.is_null() {
            unsafe { nxfs_k_umount(self.fs) };
        }
    }
}

fn assert_fsck(disk: MemoryDisk, what: &str) {
    let mut v = Volume::mount(disk, false, (90_000, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{what}: {:?}", rep.problems);
}

/// A formatted disk with `n` empty files; the last one compresses.
fn disk_with_files(nblocks: usize, n: usize) -> (MemoryDisk, Vec<u64>) {
    let mut v = Volume::mount(formatted_disk(nblocks), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let mut inos = Vec::new();
    for i in 0..n {
        let r = v
            .create(root, alloc::format!("d{i}").as_bytes(), 0o644)
            .unwrap();
        v.set_compression(r, i + 1 == n).unwrap();
        inos.push(r.ino);
    }
    (v.unmount().unwrap(), inos)
}

/// One random change of a file, as the shim makes them: whole pages from the
/// page cache up to the size, sometimes unaligned bytes; or a truncate.
enum Op {
    Write(usize, Vec<u8>),
    Truncate(usize),
}

fn random_op(rng: &mut Rng, cur: &Model, max: usize, max_pages: u64) -> Op {
    match rng.below(10) {
        0..=5 => {
            let page = rng.below((max / PAGE) as u64) as usize;
            let len = (1 + rng.below(max_pages)) as usize * PAGE;
            let off = page * PAGE;
            let mut len = len.min(max - off);
            if rng.below(3) == 0 {
                // The last page is written only up to the size.
                len -= rng.below(PAGE as u64) as usize;
            }
            Op::Write(off, rng.data(len))
        }
        6 => {
            let off = rng.below((max - PAGE) as u64) as usize;
            let len = 1 + rng.below(PAGE as u64) as usize;
            Op::Write(off, rng.data(len))
        }
        7 => Op::Write(0, {
            let len = 1 + rng.below(2500) as usize;
            rng.data(len)
        }),
        8 => Op::Truncate(rng.below(cur.data.len() as u64 + 1) as usize),
        _ => Op::Truncate(if rng.below(3) == 0 {
            rng.below(2100) as usize
        } else {
            rng.below(max as u64) as usize
        }),
    }
}

fn apply(m: &mut Mount, ino: u64, op: &Op, model: &mut Model) -> i32 {
    let at = 50_000 + m.clock;
    let rc = match op {
        Op::Write(off, data) => m.write(ino, *off, data, at, 0),
        Op::Truncate(size) => m.truncate(ino, *size, at),
    };
    if rc == 0 {
        match op {
            Op::Write(off, data) => model.write(*off, data),
            Op::Truncate(size) => model.data.resize(*size, 0),
        }
        (model.mtime, model.ctime) = ((at, 7), (at, 7));
    }
    rc
}

#[test]
fn data_random_ops_match_a_byte_model() {
    const MAX: usize = 90 * PAGE;
    let (steps, seeds) = if cfg!(debug_assertions) {
        (150, 4)
    } else {
        (600, 12)
    };
    for seed in 1..=seeds {
        reset_write_hook();
        let mut rng = Rng::new(seed);
        let (disk, inos) = disk_with_files(8192, 4);
        // Every third seed commits after each call, as `-o sync` does.
        let flags = if seed % 3 == 0 { NXFS_K_MNT_SYNC } else { 0 };
        let mut m = Mount::new(disk, flags);
        let mut models: Vec<Model> = inos.iter().map(|&i| m.state(i)).collect();
        for step in 0..steps {
            let f = rng.below(inos.len() as u64) as usize;
            let what = alloc::format!("seed {seed} step {step} file {f}");
            match rng.below(20) {
                0 => assert_eq!(m.fsync(inos[f]), 0, "{what}"),
                1 => assert_eq!(m.commit(), 0, "{what}"),
                2 => m.reclaim(),
                3 if step % 5 == 0 => {
                    m.umount_clean();
                    m.mount(flags);
                }
                4 => {
                    // Times pushed on their own (`write_inode`).
                    let t = m.tick();
                    let req = NxfsKSetAttr {
                        valid: NXFS_K_ATTR_TIMES | NXFS_K_ATTR_PROMISED,
                        atime_sec: t - 5,
                        mtime_sec: t + 5,
                        ctime_sec: t + 6,
                        ..NxfsKSetAttr::default()
                    };
                    let mut a = NxfsKAttr::default();
                    let rc = unsafe { nxfs_k_setattr(m.fs, inos[f], &req, t, 0, &mut a) };
                    assert_eq!(rc, 0, "{what}");
                    assert_eq!(a.atime_sec, t - 5);
                    models[f].mtime = (t + 5, 0);
                    models[f].ctime = (t + 6, 0);
                }
                _ => {
                    let op = random_op(&mut rng, &models[f], MAX, 40);
                    assert_eq!(apply(&mut m, inos[f], &op, &mut models[f]), 0, "{what}");
                }
            }
            m.check(inos[f], &models[f], &what);
        }
        m.umount_clean();
        assert_fsck(m.disk(), "after random operations");
        m.mount(0);
        for (f, &ino) in inos.iter().enumerate() {
            m.check(ino, &models[f], "after a remount");
        }
    }
}

#[test]
fn data_call_arguments() {
    reset_write_hook();
    let (disk, inos) = disk_with_files(4096, 2);
    let m = Mount::new(disk, 0);
    let one = [1u8; 10];
    let before = m.state(inos[0]);
    // Without times the file keeps its own, whatever the clock says.
    let rc = unsafe {
        let none = ptr::null_mut();
        nxfs_k_write(
            m.fs,
            inos[0],
            0,
            one.as_ptr(),
            10,
            ptr::null(),
            0,
            77,
            0,
            none,
        )
    };
    assert_eq!(rc, 0);
    let after = m.state(inos[0]);
    assert_eq!(after.data, one);
    assert_eq!((after.mtime, after.ctime), (before.mtime, before.ctime));

    let call = |ino: u64, off: u64, len: usize, valid: u32, flags: u32| {
        let times = NxfsKSetAttr {
            valid,
            mode: 0o777,
            ..NxfsKSetAttr::default()
        };
        let none = ptr::null_mut();
        unsafe {
            nxfs_k_write(
                m.fs,
                ino,
                off,
                one.as_ptr(),
                len,
                &times,
                flags,
                77,
                0,
                none,
            )
        }
    };
    assert_eq!(call(inos[0], 0, 0, 0, 0), -EINVAL, "empty");
    assert_eq!(call(inos[0], 0, 10, NXFS_K_ATTR_MODE, 0), -EINVAL, "mode");
    assert_eq!(call(inos[0], 0, 10, 0, 2), -EINVAL, "unknown flag");
    assert_eq!(call(inos[0], i64::MAX as u64, 10, 0, 0), -27, "too large");
    assert_eq!(call(987_654, 0, 10, 0, 0), -2, "no such inode");
    assert_eq!(call(m.root, 0, 10, 0, 0), -21, "a directory");
    let req = NxfsKSetAttr {
        valid: NXFS_K_ATTR_SIZE | NXFS_K_ATTR_PROMISED,
        ..NxfsKSetAttr::default()
    };
    let rc = unsafe { nxfs_k_setattr(m.fs, inos[0], &req, 78, 0, ptr::null_mut()) };
    assert_eq!(rc, -EINVAL);
    let name = b"security.capability";
    let rc = unsafe { nxfs_k_removexattr(m.fs, inos[0], name.as_ptr(), name.len(), 78, 0) };
    assert_eq!(rc, -61, "no such attribute");
    assert_eq!(m.state(inos[0]), after);
}

#[test]
fn data_removexattr() {
    reset_write_hook();
    let mut v = Volume::mount(formatted_disk(4096), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let r = v.create(root, b"f", 0o755).unwrap();
    v.set_xattr(r, b"security.capability", &[1, 2, 3], 0)
        .unwrap();
    v.set_xattr(r, b"user.keep", b"x", 0).unwrap();
    let mut m = Mount::new(v.unmount().unwrap(), 0);
    let name = b"security.capability";
    let remove =
        |m: &Mount| unsafe { nxfs_k_removexattr(m.fs, r.ino, name.as_ptr(), name.len(), 2000, 0) };
    assert_eq!(remove(&m), 0);
    assert_eq!(remove(&m), -61);
    m.umount_clean();
    let mut v = Volume::mount(m.disk(), false, (3000, 0)).unwrap();
    assert_eq!(v.get_xattr(r, b"user.keep").unwrap(), b"x");
    assert_eq!(v.get_xattr(r, name), Err(NxfsError::NoData));
    assert!(v.check().ok());
}

/// The device after each write of a workload mounts as the state after some
/// call no older than the last `fsync` and no newer than the call running.
#[test]
fn data_crash_images_at_every_device_write() {
    const MAX: usize = 24 * PAGE;
    let seeds = if cfg!(debug_assertions) { 2 } else { 8 };
    let mut images = 0;
    for seed in 1..=seeds {
        reset_write_hook();
        let mut rng = Rng::new(seed * 77);
        let (base, inos) = disk_with_files(4096, 3);
        let mut m = Mount::new(base.clone(), 0);
        let mut models: Vec<Model> = inos.iter().map(|&i| m.state(i)).collect();
        WRITE_HOOK.with(|s| s.borrow_mut().record_writes = true);
        let logged = || WRITE_HOOK.with(|s| s.borrow().write_log.len());
        // (log length when the call began, oldest state it may recover to)
        let mut calls = Vec::new();
        let mut states = alloc::vec![models.clone()];
        let mut synced = 0;
        for _ in 0..70 {
            calls.push((logged(), synced));
            let f = rng.below(inos.len() as u64) as usize;
            match rng.below(8) {
                0 => {
                    assert_eq!(m.fsync(inos[f]), 0);
                    synced = states.len() - 1;
                }
                1 => m.reclaim(),
                _ => {
                    let op = random_op(&mut rng, &models[f], MAX, 12);
                    assert_eq!(apply(&mut m, inos[f], &op, &mut models[f]), 0);
                    states.push(models.clone());
                    continue;
                }
            }
            states.push(models.clone());
        }
        assert_eq!(m.fsync(inos[0]), 0);
        calls.push((logged(), states.len() - 1));
        let log = WRITE_HOOK.with(|s| core::mem::take(&mut *s.borrow_mut()).write_log);
        drop(m);

        let mut replay = base;
        for (step, rec) in log.iter().enumerate() {
            match rec {
                WriteRecord::Block(b, data) => replay.write_block(*b, data).unwrap(),
                WriteRecord::Blocks(b, data) => replay.write_blocks(*b, data).unwrap(),
                WriteRecord::Flush => continue,
            }
            images += 1;
            // The call that made this write: it ends in state `call + 1`.
            let call = calls.iter().rposition(|&(at, _)| at <= step).unwrap();
            let (oldest, newest) = (calls[call].1, (call + 1).min(states.len() - 1));
            let c = Mount::new(replay.clone(), 0);
            let got: Vec<Model> = inos.iter().map(|&i| c.state(i)).collect();
            assert!(
                (oldest..=newest).any(|k| states[k] == got),
                "seed {seed}: image after write {step} of {} is no state of {oldest}..={newest}",
                log.len()
            );
            drop(c);
            if step % 4 == 0 {
                assert_fsck(replay.clone(), "crash image");
            }
        }
    }
    std::println!("{images} crash images");
    assert!(images > 100 * seeds as usize);
}

/// Fail the n-th device write (or flush) of a workload, for every n. A call
/// that fails changes nothing; a lost batch ends all changes, every `fsync`
/// fails, and the disk holds a state no older than the last good `fsync`.
#[test]
fn data_injected_write_and_flush_errors() {
    const MAX: usize = 40 * PAGE;
    let (mut survived, mut aborts) = (0, 0);
    for fail_flush in [false, true] {
        for n in 0.. {
            reset_write_hook();
            let mut rng = Rng::new(4242);
            let (base, inos) = disk_with_files(4096, 3);
            let mut m = Mount::new(base, 0);
            let mut models: Vec<Model> = inos.iter().map(|&i| m.state(i)).collect();
            let mut states = alloc::vec![models.clone()];
            let mut synced = 0;
            WRITE_HOOK.with(|s| {
                let mut st = s.borrow_mut();
                (st.fail_write_err, st.fail_flush_err) = (-EIO, -EIO);
                if fail_flush {
                    st.fail_flush_after = Some(n);
                } else {
                    st.fail_write_after = Some(n);
                }
            });
            let mut hit = false;
            for _ in 0..40 {
                let f = rng.below(inos.len() as u64) as usize;
                let rc = if rng.below(5) == 0 {
                    let rc = m.fsync(inos[f]);
                    if rc == 0 {
                        synced = states.len() - 1;
                    }
                    rc
                } else {
                    let op = random_op(&mut rng, &models[f], MAX, 20);
                    let rc = apply(&mut m, inos[f], &op, &mut models[f]);
                    states.push(models.clone());
                    rc
                };
                if rc != 0 {
                    assert_eq!(rc, -EIO);
                    assert!(!hit, "a second error after the device recovered");
                    hit = true;
                    // The device works again from here on.
                    WRITE_HOOK.with(|s| {
                        let mut st = s.borrow_mut();
                        (st.fail_write_after, st.fail_flush_after) = (None, None);
                    });
                    if m.aborted() {
                        break;
                    }
                }
            }
            if !hit {
                let least = if fail_flush { 10 } else { 40 };
                assert!(n > least, "the workload is too small: {n}");
                break;
            }
            let got: Vec<Model> = inos.iter().map(|&i| m.state(i)).collect();
            if m.aborted() {
                aborts += 1;
                for &ino in &inos {
                    assert_eq!(m.fsync(ino), -EIO);
                    assert_eq!(m.write(ino, 0, b"no", 1, 0), -EIO);
                    assert_eq!(m.truncate(ino, 0, 1), -EIO);
                    assert_eq!(m.fsync(ino), -EIO);
                }
                assert_eq!(m.commit(), -EIO);
                assert!(states[synced..].contains(&got), "reads after an abort");
            } else {
                survived += 1;
                assert_eq!(got, models);
                assert_eq!(m.fsync(inos[0]), 0);
            }
            let disk = m.disk();
            let c = Mount::new(disk.clone(), 0);
            let got: Vec<Model> = inos.iter().map(|&i| c.state(i)).collect();
            if m.aborted() {
                assert!(states[synced..].contains(&got), "disk after an abort");
            } else {
                assert_eq!(got, models);
            }
            drop(c);
            assert_fsck(disk, "after an injected error");
        }
    }
    std::println!("{survived} failed calls survived, {aborts} aborts");
    assert!(survived > 10 && aborts > 10);
}

/// Writing needs no allocation that may fail in the kernel.
#[test]
fn data_calls_survive_memory_pressure() {
    reset_write_hook();
    let (disk, inos) = disk_with_files(8192, 2);
    let mut m = Mount::new(disk, 0);
    let mut rng = Rng::new(5);
    let run = rng.data(256 * PAGE);
    let session = fault_alloc::FaultSession::begin();
    session.arm_all();
    for &ino in &inos {
        assert_eq!(m.write(ino, 0, &run, 20_000, 0), 0);
        assert_eq!(m.write(ino, 300 * PAGE, &run[..100], 20_001, 0), 0);
        assert_eq!(m.truncate(ino, 100 * PAGE + 5, 20_002), 0);
        assert_eq!(m.fsync(ino), 0);
    }
    assert_eq!(session.disarm(), 0);
    let _ = session.finish();
    for &ino in &inos {
        assert_eq!(m.state(ino).data, run[..100 * PAGE + 5]);
    }
}

/// Blocks charged for one dirty page, as in the shim (`NXFS_PAGE_CHARGE`).
const PAGE_CHARGE: u64 = 8;

/// The shim's admission rule on small volumes until they are full: dirty
/// pages are admitted while eight blocks each fit in `nxfs_k_room`, and
/// written later in random order, between creates, deletions and truncates,
/// also over blocks a snapshot holds. No admitted page may fail.
/// Thousands of single pages far apart in one batch: its lists stay below the
/// size up to which an allocation cannot fail.
#[test]
fn data_scattered_pages_need_no_allocation_that_can_fail() {
    reset_write_hook();
    let (disk, inos) = disk_with_files(65_536, 1);
    let mut m = Mount::new(disk, 0);
    let page = [7u8; PAGE];
    let mut most = 0;
    let session = fault_alloc::FaultSession::begin();
    session.arm_all();
    for pass in 0..2 {
        for i in 0..20_000 {
            assert_eq!(m.write(inos[0], (2 * i + pass) * PAGE, &page, 9, 0), 0);
            most = most.max(unsafe { (*m.fs).volume.batch_events() });
        }
    }
    assert_eq!(m.fsync(inos[0]), 0);
    assert_eq!(session.disarm(), 0);
    drop(session);
    assert!(
        most > MAX_BATCH_EVENTS / 2,
        "most {most}: the test is too weak"
    );
    assert!(most < MAX_BATCH_EVENTS + 256, "most {most}");
    m.umount_clean();
    assert!(
        Volume::mount(m.disk(), false, (900_000, 0))
            .unwrap()
            .check()
            .ok()
    );
}

#[test]
fn data_admitted_pages_never_run_out_of_space() {
    let seeds = if cfg!(debug_assertions) { 3 } else { 24 };
    let (mut promised_used, mut admitted) = (0u64, 0u64);
    for seed in 1..=seeds {
        reset_write_hook();
        let mut rng = Rng::new(seed * 31);
        let nblocks = [4096usize, 6000, 9000][seed as usize % 3];
        // Old content: one large file and many small ones, held by a snapshot.
        let mut v = Volume::mount(formatted_disk(nblocks), false, (1000, 0)).unwrap();
        let root = v.root().unwrap();
        let mut files: Vec<(Vec<u8>, u64, Model)> = Vec::new();
        for i in 0..40 {
            let name = alloc::format!("old{i}").into_bytes();
            let r = v.create(root, &name, 0o644).unwrap();
            let len = if i == 0 { nblocks / 4 * PAGE } else { 3000 };
            let data = rng.data(len);
            v.write_at(r, 0, &data).unwrap();
            let model = Model {
                data,
                ..Model::default()
            };
            files.push((name, r.ino, model));
        }
        if seed % 4 != 0 {
            v.snapshot(b"snap", true).unwrap();
        }
        let mut m = Mount::new(v.unmount().unwrap(), 0);
        let mut full = 0;
        let mut made = 0;
        while full < 6 {
            // 1. Admit dirty pages (and new files for some of them).
            let mut dirty: Vec<(usize, usize, Vec<u8>)> = Vec::new();
            let want = 1 + rng.below(200);
            let mut stop = false;
            for _ in 0..want {
                let room = unsafe { nxfs_k_room(m.fs) };
                if (dirty.len() as u64 + 1) * PAGE_CHARGE > room {
                    stop = true;
                    break;
                }
                let f = if rng.below(4) == 0 {
                    // A create passes only when the dirty pages still fit.
                    let name = alloc::format!("new{made}").into_bytes();
                    match m.create(&name) {
                        Ok(ino) => {
                            made += 1;
                            files.push((name, ino, Model::default()));
                        }
                        Err(rc) => assert_eq!(rc, -28),
                    }
                    files.len() - 1
                } else if rng.below(2) == 0 {
                    0
                } else {
                    rng.below(files.len() as u64) as usize
                };
                let room = unsafe { nxfs_k_room(m.fs) };
                if (dirty.len() as u64 + 1) * PAGE_CHARGE > room {
                    stop = true;
                    break;
                }
                // The large old file is overwritten in place, page by page;
                // the others get up to 12 pages.
                let pages = if f == 0 { nblocks / 4 } else { 12 };
                let page = rng.below(pages as u64) as usize;
                if dirty.iter().any(|d| d.0 == f && d.1 == page) {
                    continue;
                }
                let len = match rng.below(4) {
                    0 => 1 + rng.below(PAGE as u64) as usize,
                    _ => PAGE,
                };
                dirty.push((f, page, rng.data(len)));
            }
            admitted += dirty.len() as u64;
            // 2. Deletions run without asking: they may take the reserve.
            if rng.below(3) == 0 && files.len() > 45 {
                let f = files.len() - 1 - rng.below(4) as usize;
                if !dirty.iter().any(|d| d.0 == f) {
                    let (name, _, _) = files[f].clone();
                    assert_eq!(m.unlink(&name), 0);
                    files.remove(f);
                    for d in &mut dirty {
                        d.0 -= usize::from(d.0 > f);
                    }
                }
            }
            // 3. Write them back in random order, as the shim's worker does.
            while !dirty.is_empty() {
                let (f, page, data) = dirty.swap_remove(rng.below(dirty.len() as u64) as usize);
                let ino = files[f].1;
                let mut rc = m.write(ino, page * PAGE, &data, 9, 0);
                if rc == -28 {
                    assert_eq!(m.commit(), 0);
                    rc = m.write(ino, page * PAGE, &data, 9, 0);
                }
                if rc == -28 {
                    promised_used += 1;
                    rc = m.write(ino, page * PAGE, &data, 9, NXFS_K_WRITE_PROMISED);
                }
                assert_eq!(rc, 0, "seed {seed}: an admitted page failed");
                files[f].2.write(page * PAGE, &data);
            }
            if stop {
                m.reclaim();
                if unsafe { nxfs_k_room(m.fs) } < 40 {
                    full += 1;
                }
            }
        }
        assert_eq!(m.commit(), 0);
        m.umount_clean();
        assert_fsck(m.disk(), "a full volume");
        m.mount(0);
        for (name, ino, model) in &files {
            let got = m.state(*ino).data;
            assert!(got == model.data, "seed {seed}: {}", name.escape_ascii());
        }
        // Space comes back when files go.
        for (name, _, _) in files.drain(..).rev() {
            assert_eq!(m.unlink(&name), 0);
        }
        m.reclaim();
        if seed % 4 == 0 {
            assert!(unsafe { nxfs_k_room(m.fs) } > nblocks as u64 / 2);
        }
        let ino = m.create(b"again").unwrap();
        let page = rng.data(PAGE);
        assert_eq!(m.write(ino, 0, &page, 9, 0), 0);
        m.umount_clean();
        assert_fsck(m.disk(), "an emptied volume");
    }
    std::println!("{admitted} pages admitted, {promised_used} written from the reserve");
}

/// The rules of the shim for space (`nxfs_space.h`), for one task.
struct Admission {
    room: u64,
    /// File, page, version.
    dirty: std::collections::BTreeMap<(usize, usize), u8>,
    promised: u64,
}

impl Admission {
    /// Blocks for a create, rename, unlink... (`NXFS_CALL_CHARGE`).
    const CALL: u64 = 80;

    fn fits(&self, pages: u64, calls: u64) -> bool {
        (self.dirty.len() as u64 + pages) * PAGE_CHARGE + calls * Self::CALL <= self.room
    }

    fn settle(&mut self, m: &Mount) {
        self.room = unsafe { nxfs_k_room(m.fs) };
    }

    /// `nxfs_make_room`: write all pages back, commit, reclaim.
    fn make_room(&mut self, m: &mut Mount, files: &mut [(u64, Vec<u8>)]) {
        while let Some(((f, page), version)) = self.dirty.pop_first() {
            let data = [version; PAGE];
            let mut rc = m.write(files[f].0, page * PAGE, &data, 9, 0);
            if rc == -28 {
                assert_eq!(m.commit(), 0);
                rc = m.write(files[f].0, page * PAGE, &data, 9, 0);
            }
            if rc == -28 {
                self.promised += 1;
                rc = m.write(files[f].0, page * PAGE, &data, 9, NXFS_K_WRITE_PROMISED);
            }
            assert_eq!(rc, 0, "{} pages more, room {}", self.dirty.len(), self.room);
            files[f].1[page] = version;
            self.settle(m);
        }
        m.reclaim();
        self.settle(m);
    }
}

/// Single pages all over sparse files until nothing fits, between creates, renames
/// and deletions (case `05-full` of the VM suite for shared mappings).
#[test]
fn data_scattered_pages_on_a_full_volume_are_all_written() {
    const PAGES: usize = 8192;
    for seed in 1..=2 {
        reset_write_hook();
        let mut rng = Rng::new(seed * 7);
        let mut m = Mount::new(formatted_disk(16_384), 0);
        let mut files: Vec<(u64, Vec<u8>)> = Vec::new();
        for i in 0..4 {
            let ino = m.create(alloc::format!("full{i}").as_bytes()).unwrap();
            assert_eq!(m.truncate(ino, PAGES * PAGE, 9), 0);
            files.push((ino, alloc::vec![0; PAGES]));
        }
        let mut a = Admission {
            room: 0,
            dirty: Default::default(),
            promised: 0,
        };
        a.settle(&m);
        let (mut refused, mut names, mut kept) = (0, 0u32, Vec::new());
        while refused < 200 {
            if rng.below(40) == 0 {
                // (A call waits for the pages, if both do not fit.)
                if !a.dirty.is_empty() && !a.fits(0, 1) {
                    a.make_room(&mut m, &mut files);
                }
                let name = alloc::format!("ns{names}").into_bytes();
                match m.create(&name) {
                    Ok(_) => {
                        names += 1;
                        kept.push(name);
                    }
                    Err(rc) => assert_eq!(rc, -28),
                }
                a.settle(&m);
                if kept.len() > 25 {
                    if !a.dirty.is_empty() && !a.fits(0, 1) {
                        a.make_room(&mut m, &mut files);
                    }
                    assert_eq!(m.unlink(&kept.remove(0)), 0);
                    a.settle(&m);
                }
            }
            let (f, page) = (rng.below(4) as usize, rng.below(PAGES as u64) as usize);
            let old = a.dirty.get(&(f, page)).copied();
            if old.is_none() && !a.fits(1, 0) {
                a.make_room(&mut m, &mut files);
                if !a.fits(1, 0) {
                    refused += 1;
                    continue;
                }
            }
            let version = old.unwrap_or(files[f].1[page]) % 200 + 1;
            a.dirty.insert((f, page), version);
        }
        a.make_room(&mut m, &mut files);
        let used: usize = files
            .iter()
            .map(|f| f.1.iter().filter(|&&v| v != 0).count())
            .sum();
        std::println!("seed {seed}: {used} pages, {} promised", a.promised);
        m.umount_clean();
        assert_fsck(m.disk(), "full of single pages");
        m.mount(0);
        for (ino, pages) in &files {
            let got = m.state(*ino).data;
            for (i, &v) in pages.iter().enumerate() {
                assert!(got[i * PAGE..][..PAGE].iter().all(|&b| b == v), "page {i}");
            }
        }
        m.umount_clean();
    }
}

/// One page in each of many reflinked files that a snapshot holds: a page takes its
/// data, a copy of the leaf that maps it, one of the leaf with its inode, and what the
/// volume trees need for these.
#[test]
fn data_pages_in_files_of_a_snapshot_are_all_written() {
    const RUNS: usize = 40;
    reset_write_hook();
    let mut v = Volume::mount(formatted_disk(16_384), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let base = v.create(root, b"base", 0o644).unwrap();
    // (Not in order, so each block is a mapping of its own.)
    for i in (0..RUNS).step_by(2).chain((1..RUNS).step_by(2)) {
        v.write_at(base, (i * PAGE) as u64, &[7; PAGE]).unwrap();
    }
    let mut files = Vec::new();
    for i in 0..1600 {
        let name = alloc::format!("copy{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        let len = (RUNS * PAGE) as u64;
        assert_eq!(v.clone_range(base, 0, f, 0, len), Ok(len));
        files.push((f.ino, alloc::vec![7; RUNS]));
    }
    v.snapshot(b"snap", true).unwrap();
    let mut files: Vec<(u64, Vec<u8>)> = files.into_iter().step_by(2).collect();
    let mut m = Mount::new(v.unmount().unwrap(), 0);
    let mut a = Admission {
        room: 0,
        dirty: Default::default(),
        promised: 0,
    };
    // Other data, until these pages just fit.
    let fill = m.create(b"fill").unwrap();
    for page in 0.. {
        assert_eq!(m.commit(), 0);
        a.settle(&m);
        if !a.fits(files.len() as u64 + 8, 0) {
            break;
        }
        let rc = m.write(fill, 8 * page * PAGE, &[1; 8 * PAGE], 9, 0);
        assert_eq!(rc, 0);
    }
    let mut admitted = 0;
    for f in 0..files.len() {
        if !a.fits(1, 0) {
            a.make_room(&mut m, &mut files);
        }
        if a.fits(1, 0) {
            a.dirty.insert((f, RUNS - 1), 9);
            admitted += 1;
        }
    }
    a.make_room(&mut m, &mut files);
    std::println!("{admitted} pages, {} promised", a.promised);
    m.umount_clean();
    assert_fsck(m.disk(), "full of pages in a snapshot");
}

/// Deletions under a snapshot take blocks and give none back. When they took
/// what dirty pages were promised, the promised calls write into the reserve;
/// the volume still commits, passes the check and can delete more.
#[test]
fn data_promised_calls_use_the_reserve() {
    reset_write_hook();
    let mut rng = Rng::new(11);
    let mut v = Volume::mount(formatted_disk(4096), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let mut kept = Vec::new();
    for i in 0..2100 {
        let name = alloc::format!("{}{i}", if i < 900 { "old" } else { "kept" });
        let r = v.create(root, name.as_bytes(), 0o644).unwrap();
        if i < 900 {
            v.write_at(r, 0, &rng.data(1500)).unwrap();
        } else {
            // (Few of them fit into a leaf: the snapshot shares many leaves.)
            v.set_xattr(r, b"user.x", &rng.data(1000), 0).unwrap();
            kept.push(r.ino);
        }
    }
    v.snapshot(b"snap", true).unwrap();
    let mut m = Mount::new(v.unmount().unwrap(), 0);
    let ino = m.create(b"new").unwrap();
    assert_eq!(m.commit(), 0);
    let before = unsafe { nxfs_k_room(m.fs) };
    for i in 0..900 {
        assert_eq!(m.unlink(alloc::format!("old{i}").as_bytes()), 0);
    }
    assert_eq!(m.commit(), 0);
    let room = unsafe { nxfs_k_room(m.fs) };
    assert!(room < before - 100, "{room} of {before}");
    let mut req = NxfsKSetAttr {
        valid: NXFS_K_ATTR_MTIME,
        mtime_sec: 1234,
        ..NxfsKSetAttr::default()
    };
    let fs = m.fs;
    let set = |ino, req: &NxfsKSetAttr| unsafe {
        nxfs_k_setattr(fs, ino, req, 99_000, 0, ptr::null_mut())
    };
    // Until the volume is full for ordinary calls, and then some more pages.
    let mut want = Model::default();
    let (mut page, mut promised) = (0, 0);
    while promised < 50 {
        let data = rng.data(PAGE);
        let mut rc = m.write(ino, page * PAGE, &data, 9, 0);
        if rc == -28 {
            assert_eq!(m.commit(), 0);
            rc = m.write(ino, page * PAGE, &data, 9, 0);
        }
        if rc == -28 {
            promised += 1;
            rc = m.write(ino, page * PAGE, &data, 9, NXFS_K_WRITE_PROMISED);
        }
        assert_eq!(rc, 0, "page {page}, room for {room}");
        want.write(page * PAGE, &data);
        page += 1;
        assert!(page as u64 <= room + 50, "never full");
    }
    // All pages that the shim admits fit without the reserve.
    assert!((page as u64 - promised) * PAGE_CHARGE >= room);
    // Times may use what is kept for work that gives space back, but each of these
    // copies a leaf that the snapshot holds: in the end it is full for them too, not
    // for promised ones.
    let full = kept.into_iter().find(|&ino| match set(ino, &req) {
        0 => false,
        -28 => m.commit() == 0 && set(ino, &req) == -28,
        rc => panic!("{rc}"),
    });
    let full = full.expect("never full for times");
    req.valid |= NXFS_K_ATTR_PROMISED;
    assert_eq!(set(full, &req), 0);
    assert_eq!(set(ino, &req), 0);
    assert_eq!(m.state(full).mtime, (1234, 0));
    assert_eq!(m.fsync(ino), 0);
    assert_eq!(m.state(ino).data, want.data);
    assert_eq!(m.state(ino).mtime, (1234, 0));
    assert_fsck(m.disk(), "written into the reserve");
    assert_eq!(m.unlink(b"new"), 0);
    m.reclaim();
    assert!(unsafe { nxfs_k_room(m.fs) } > 500);
    m.umount_clean();
    assert_fsck(m.disk(), "space back");
}

#[test]
fn data_calls_fit_kernel_stack_budgets() {
    let stack_size = if cfg!(debug_assertions) {
        2 * 1024 * 1024
    } else {
        512 * 1024
    };
    let rows = std::thread::Builder::new()
        .name("nxfs-k-stack".into())
        .stack_size(stack_size)
        .spawn(|| {
            reset_write_hook();
            let (disk, inos) = disk_with_files(32_768, 2);
            let mut m = Mount::new(disk, 0);
            let (base, _) = unsafe { stack_region() };
            let mut peaks = std::collections::BTreeMap::new();
            let mut rng = Rng::new(3);
            let run = rng.data(64 * PAGE);
            let mut measure = |name: &'static str, f: &mut dyn FnMut() -> i32| {
                let (rc, peak) = measure_here(base, f);
                assert_eq!(rc, 0, "{name}");
                let at: &mut usize = peaks.entry(name).or_default();
                *at = (*at).max(peak);
            };
            // Single pages far apart split extent and checksum leaves.
            for i in 0..600usize {
                let ino = inos[i % 2];
                let page = (i * 7919) % 30_000;
                let n = 1 + i % 3;
                // The second file compresses.
                let name = if i % 2 == 0 { "write" } else { "write lz4" };
                measure(name, &mut || {
                    m.write(ino, page * PAGE, &run[..n * PAGE], 9, i as u32 % 2)
                });
                if i % 25 == 0 {
                    measure("fsync", &mut || m.fsync(ino));
                }
            }
            for size in [20_000 * PAGE + 17, 10_000 * PAGE + 1, 5000, 100, 0, 1 << 30] {
                measure("truncate", &mut || m.truncate(inos[0], size, 9));
                measure("commit", &mut || m.commit());
                measure("reclaim", &mut || {
                    let mut more = 0;
                    unsafe { nxfs_k_reclaim_step(m.fs, 16, 1, 99_000, 0, &mut more) }
                });
            }
            let req = NxfsKSetAttr {
                valid: NXFS_K_ATTR_TIMES | NXFS_K_ATTR_PROMISED,
                ..NxfsKSetAttr::default()
            };
            measure("times", &mut || unsafe {
                nxfs_k_setattr(m.fs, inos[0], &req, 99_000, 0, ptr::null_mut())
            });
            peaks
        })
        .unwrap()
        .join()
        .unwrap();
    // These calls run on the worker, which starts with an empty 16 KiB stack
    // and needs about 3 KiB of it for the block layer.
    for (name, peak) in rows {
        std::println!("NXFS_K_STACK {name:<10} peak={peak:>5} B");
        let limit = if cfg!(debug_assertions) {
            128 * 1024
        } else {
            9 * 1024
        };
        assert!(peak <= limit, "{name}: {peak} B > {limit} B");
    }
}

/// The stack that a commit takes does not depend on the number of changed nodes.
#[test]
fn a_large_commit_fits_the_kernel_stack() {
    let stack_size = if cfg!(debug_assertions) { 8 } else { 1 } * 1024 * 1024;
    let peak = std::thread::Builder::new()
        .stack_size(stack_size)
        .spawn(|| {
            reset_write_hook();
            let mut m = Mount::new(formatted_disk(65_536), 0);
            let (base, _) = unsafe { stack_region() };
            let inos: Vec<u64> = (0..20_000)
                .map(|i| m.create(std::format!("file {i}").as_bytes()).unwrap())
                .collect();
            assert_eq!(m.commit(), 0);
            // One change in nearly every leaf, in no order.
            for i in 0..inos.len() {
                let ino = inos[i * 7919 % inos.len()];
                assert_eq!(m.write(ino, 0, &[i as u8; 100], i as i64, 0), 0);
            }
            let (rc, peak) = measure_here(base, || m.commit());
            assert_eq!(rc, 0);
            m.umount_clean();
            peak
        })
        .unwrap()
        .join()
        .unwrap();
    std::println!("NXFS_K_STACK large commit peak={peak:>5} B");
    let limit = if cfg!(debug_assertions) { 128 } else { 9 } * 1024;
    assert!(peak <= limit, "{peak} B > {limit} B");
}
