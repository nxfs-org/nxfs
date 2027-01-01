// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Range operations through the C ABI: `fallocate` (default, `KEEP_SIZE`,
//! `PUNCH_HOLE`, `ZERO_RANGE`), `seek` (`SEEK_DATA` / `SEEK_HOLE`), and
//! `clone_range` (physical block sharing, COW isolation, fallback copy).

use super::*;

const PAGE: usize = nxfs::BLOCK_SIZE;
const ENOENT: i32 = 2;
const ENXIO: i32 = 6;
const EISDIR: i32 = 21;
const EFBIG: i32 = 27;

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
            clock: 20_000,
        };
        m.mount(flags);
        m
    }

    fn mount(&mut self, flags: u32) {
        let ro = flags & NXFS_K_MNT_RDONLY != 0;
        let opts = rw_opts(
            if ro {
                flags
            } else {
                NXFS_K_MNT_DEFER_RECLAIM | flags
            },
            self.clock,
            0,
        );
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
        assert_eq!(self.umount(), 0);
    }

    /// The handle is gone after it, whatever it returns.
    fn umount(&mut self) -> i32 {
        let t = self.tick();
        unsafe { nxfs_k_umount_clean(core::mem::replace(&mut self.fs, ptr::null_mut()), t, 0) }
    }

    fn disk(&self) -> MemoryDisk {
        self.img.disk.lock().unwrap().clone()
    }

    fn create(&mut self, name: &[u8]) -> u64 {
        let t = self.tick();
        let mut a = NxfsKAttr::default();
        let rc = unsafe {
            nxfs_k_create(
                self.fs,
                self.root,
                name.as_ptr(),
                name.len(),
                0o644,
                0,
                0,
                t,
                0,
                &mut a,
            )
        };
        assert_eq!(rc, 0);
        a.ino
    }

    fn getattr(&self, ino: u64) -> NxfsKAttr {
        let mut a = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_getattr(self.fs, ino, &mut a) }, 0);
        a
    }

    fn write(&mut self, ino: u64, off: u64, data: &[u8]) -> i32 {
        let t = self.tick();
        let times = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MTIME | NXFS_K_ATTR_CTIME,
            mtime_sec: t,
            ctime_sec: t,
            ..NxfsKSetAttr::default()
        };
        unsafe {
            nxfs_k_write(
                self.fs,
                ino,
                off,
                data.as_ptr(),
                data.len(),
                &times,
                0,
                t,
                0,
                ptr::null_mut(),
            )
        }
    }

    /// The result and how many of the pieces were written.
    fn write_pieces(&mut self, ino: u64, pieces: &[Piece], data: &[u8]) -> (i32, u32, NxfsKAttr) {
        let t = self.tick();
        let times = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MTIME | NXFS_K_ATTR_CTIME,
            mtime_sec: t,
            ctime_sec: t,
            ..NxfsKSetAttr::default()
        };
        let (mut a, mut done) = (NxfsKAttr::default(), 0);
        let rc = unsafe {
            nxfs_k_write_pieces(
                self.fs,
                ino,
                pieces.as_ptr(),
                pieces.len() as u32,
                data.as_ptr(),
                data.len(),
                &times,
                0,
                t,
                0,
                &mut a,
                &mut done,
            )
        };
        (rc, done, a)
    }

    fn read_all(&self, ino: u64) -> Vec<u8> {
        let a = self.getattr(ino);
        let mut buf = alloc::vec![0u8; a.size as usize];
        if !buf.is_empty() {
            let n = unsafe { nxfs_k_read(self.fs, ino, 0, buf.as_mut_ptr(), buf.len()) };
            assert_eq!(n, a.size as isize);
        }
        buf
    }

    fn fallocate(&mut self, ino: u64, mode: u32, off: u64, len: u64) -> (i32, NxfsKAttr) {
        let t = self.tick();
        let mut a = NxfsKAttr::default();
        let rc = unsafe { nxfs_k_fallocate(self.fs, ino, mode, off, len, t, 0, &mut a) };
        (rc, a)
    }

    fn seek(&self, ino: u64, off: u64, hole: bool) -> Result<u64, i32> {
        let mut out = u64::MAX;
        let rc = unsafe { nxfs_k_seek(self.fs, ino, off, u32::from(hole), &mut out) };
        if rc == 0 { Ok(out) } else { Err(rc) }
    }

    fn unmapped(&self, ino: u64, off: u64, len: u64) -> u64 {
        let mut out = u64::MAX;
        assert_eq!(
            unsafe { nxfs_k_unmapped(self.fs, ino, off, len, &mut out) },
            0
        );
        out
    }

    fn next_run(&self, ino: u64, off: u64) -> Result<Option<NxfsKRun>, i32> {
        let mut out = NxfsKRun::default();
        match unsafe { nxfs_k_next_run(self.fs, ino, off, &mut out) } {
            0 => Ok(None),
            1 => Ok(Some(out)),
            rc => Err(rc),
        }
    }

    fn clone_range(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> (i32, u64, NxfsKAttr) {
        let t = self.tick();
        let mut cloned = u64::MAX;
        let mut a = NxfsKAttr::default();
        let rc = unsafe {
            nxfs_k_clone_range(
                self.fs,
                src,
                src_off,
                dst,
                dst_off,
                len,
                t,
                0,
                &mut cloned,
                &mut a,
            )
        };
        (rc, cloned, a)
    }

    fn dedupe_range(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> (i32, u64, NxfsKAttr) {
        let t = self.tick();
        let (mut done, mut a) = (u64::MAX, NxfsKAttr::default());
        let rc = unsafe {
            nxfs_k_dedupe_range(
                self.fs, src, src_off, dst, dst_off, len, t, 0, &mut done, &mut a,
            )
        };
        (rc, done, a)
    }

    fn map_first(&self, ino: u64, block: u64) -> Option<u64> {
        let mut phys = 0u64;
        let mut crc = 0u32;
        let n = unsafe { nxfs_k_map(self.fs, ino, block, 1, &mut phys, &mut crc) };
        assert!(n >= 0);
        (n > 0).then_some(phys)
    }

    fn commit(&mut self) -> i32 {
        let t = self.tick();
        unsafe { nxfs_k_commit_batch(self.fs, t, 0) }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if !self.fs.is_null() {
            unsafe { nxfs_k_umount(self.fs) };
        }
    }
}

fn assert_fsck(disk: MemoryDisk) {
    let mut v = Volume::mount(disk, false, (90_000, 0)).unwrap();
    let rep = v.check();
    assert!(rep.ok(), "{:?}", rep.problems);
}

#[test]
fn fallocate_modes_and_errors() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(8192), 0);
    let f = m.create(b"f");
    // Inline content moves to a block on preallocate.
    assert_eq!(m.write(f, 0, b"inline payload"), 0);
    let (rc, a) = m.fallocate(f, NXFS_K_FALLOC_KEEP_SIZE, 0, (4 * PAGE) as u64);
    assert_eq!(rc, 0);
    assert_eq!(a.size, 14);
    assert!(a.blocks >= 32);

    // Default preallocation extends size and reads zeros in new area.
    let (rc, a) = m.fallocate(f, 0, (4 * PAGE) as u64, (4 * PAGE) as u64);
    assert_eq!(rc, 0);
    assert_eq!(a.size, (8 * PAGE) as u64);
    let data = m.read_all(f);
    assert_eq!(&data[..14], b"inline payload");
    assert!(data[14..].iter().all(|&b| b == 0));

    // Write pattern across blocks 0..6, then punch middle with partial edges.
    let pat = alloc::vec![0xab; 6 * PAGE];
    assert_eq!(m.write(f, 0, &pat), 0);
    let punch_off = (PAGE + 100) as u64;
    let punch_len = (3 * PAGE + 200) as u64;
    let (rc, a) = m.fallocate(
        f,
        NXFS_K_FALLOC_PUNCH_HOLE | NXFS_K_FALLOC_KEEP_SIZE,
        punch_off,
        punch_len,
    );
    assert_eq!(rc, 0);
    assert_eq!(a.size, (8 * PAGE) as u64);
    let data = m.read_all(f);
    assert!(data[..punch_off as usize].iter().all(|&b| b == 0xab));
    assert!(
        data[punch_off as usize..(punch_off + punch_len) as usize]
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        data[(punch_off + punch_len) as usize..6 * PAGE]
            .iter()
            .all(|&b| b == 0xab)
    );

    // ZERO_RANGE with and without KEEP_SIZE keeps range allocated and zeroed.
    let (rc, a) = m.fallocate(
        f,
        NXFS_K_FALLOC_ZERO_RANGE | NXFS_K_FALLOC_KEEP_SIZE,
        0,
        (10 * PAGE) as u64,
    );
    assert_eq!(rc, 0);
    assert_eq!(a.size, (8 * PAGE) as u64);
    assert!(a.blocks >= 80);
    let data = m.read_all(f);
    assert!(data.iter().all(|&b| b == 0));

    let (rc, a) = m.fallocate(
        f,
        NXFS_K_FALLOC_ZERO_RANGE,
        (8 * PAGE) as u64,
        (2 * PAGE) as u64,
    );
    assert_eq!(rc, 0);
    assert_eq!(a.size, (10 * PAGE) as u64);

    // Argument and mode validation.
    assert_eq!(m.fallocate(f, 0, 0, 0).0, -EINVAL);
    assert_eq!(m.fallocate(f, 0, 0, NXFS_K_RANGE_MAX + 1).0, -EINVAL);
    assert_eq!(
        m.fallocate(f, NXFS_K_FALLOC_PUNCH_HOLE, 0, PAGE as u64).0,
        -EOPNOTSUPP
    );
    assert_eq!(
        m.fallocate(
            f,
            NXFS_K_FALLOC_PUNCH_HOLE | NXFS_K_FALLOC_ZERO_RANGE | NXFS_K_FALLOC_KEEP_SIZE,
            0,
            PAGE as u64
        )
        .0,
        -EOPNOTSUPP
    );
    assert_eq!(m.fallocate(f, 0x80, 0, PAGE as u64).0, -EOPNOTSUPP);
    assert_eq!(m.fallocate(m.root, 0, 0, PAGE as u64).0, -EISDIR);
    assert_eq!(m.fallocate(999_999, 0, 0, PAGE as u64).0, -ENOENT);

    // Read-only mount refuses mutations.
    m.umount_clean();
    let disk = m.disk();
    assert_fsck(disk.clone());
    let mut ro = Mount::new(disk, NXFS_K_MNT_RDONLY);
    assert_eq!(ro.fallocate(f, 0, 0, PAGE as u64).0, -EROFS);
}

#[test]
fn next_run_has_the_flags_of_fiemap() {
    reset_write_hook();
    let mut v = Volume::mount(formatted_disk(8192), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let comp = v.create(root, b"comp", 0o644).unwrap();
    v.set_compression(comp, true).unwrap();
    v.write_at(comp, 0, &alloc::vec![0x5a; 4 * PAGE]).unwrap();
    let mut m = Mount::new(v.unmount().unwrap(), 0);
    let p = PAGE as u64;

    let run = m.next_run(comp.ino, p).unwrap().unwrap();
    assert_eq!((run.start, run.len, run.flags), (0, 4 * p, 0x8));
    assert_ne!(run.device, 0);

    let f = m.create(b"f");
    assert_eq!(m.next_run(f, 0), Ok(None));
    assert_eq!(m.write(f, p, &alloc::vec![1; PAGE]), 0);
    assert_eq!(m.fallocate(f, 0, 8 * p, 2 * p).0, 0);
    let run = m.next_run(f, 0).unwrap().unwrap();
    assert_eq!((run.start, run.len, run.flags), (p, p, 0));
    let run = m.next_run(f, 2 * p).unwrap().unwrap();
    assert_eq!((run.start, run.len, run.flags), (8 * p, 2 * p, 0x800));
    assert_eq!(m.next_run(f, 10 * p), Ok(None));

    let g = m.create(b"g");
    assert_eq!(m.clone_range(f, p, g, 0, p).0, 0);
    assert_eq!(unsafe { nxfs_k_commit_batch(m.fs, 30_000, 0) }, 0);
    for ino in [f, g] {
        assert_eq!(m.next_run(ino, 0).unwrap().unwrap().flags, 0x2000);
    }

    assert_eq!(m.next_run(m.root, 0), Err(-EINVAL));
    assert_eq!(m.next_run(1 << 40, 0), Err(-ENOENT));
}

#[test]
fn seek_data_and_hole_all_extent_kinds() {
    reset_write_hook();
    let mut v = Volume::mount(formatted_disk(8192), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let comp = v.create(root, b"comp", 0o644).unwrap();
    v.set_compression(comp, true).unwrap();
    v.write_at(comp, 0, &alloc::vec![0x5a; 4 * PAGE]).unwrap();
    let mut m = Mount::new(v.unmount().unwrap(), 0);

    // Empty file: both return ENXIO.
    let empty = m.create(b"empty");
    assert_eq!(m.seek(empty, 0, false), Err(-ENXIO));
    assert_eq!(m.seek(empty, 0, true), Err(-ENXIO));

    // Inline file: data at offset, hole at EOF.
    let inl = m.create(b"inl");
    assert_eq!(m.write(inl, 0, b"hello"), 0);
    assert_eq!(m.seek(inl, 0, false), Ok(0));
    assert_eq!(m.seek(inl, 3, false), Ok(3));
    assert_eq!(m.seek(inl, 0, true), Ok(5));
    assert_eq!(m.seek(inl, 5, false), Err(-ENXIO));
    assert_eq!(m.seek(inl, 5, true), Err(-ENXIO));

    // Sparse file with hole, written data, preallocated range, and data.
    let sp = m.create(b"sp");
    assert_eq!(m.fallocate(sp, 0, 0, (10 * PAGE) as u64).0, 0);
    assert_eq!(m.write(sp, (2 * PAGE) as u64, &alloc::vec![1u8; PAGE]), 0);
    assert_eq!(m.write(sp, (6 * PAGE) as u64, &alloc::vec![2u8; PAGE]), 0);
    assert_eq!(m.seek(sp, 0, true), Ok(0));
    assert_eq!(m.seek(sp, 0, false), Ok((2 * PAGE) as u64));
    assert_eq!(
        m.seek(sp, (2 * PAGE + 123) as u64, false),
        Ok((2 * PAGE + 123) as u64)
    );
    assert_eq!(m.seek(sp, (2 * PAGE) as u64, true), Ok((3 * PAGE) as u64));
    assert_eq!(m.seek(sp, (3 * PAGE) as u64, false), Ok((6 * PAGE) as u64));
    assert_eq!(m.seek(sp, (6 * PAGE) as u64, true), Ok((7 * PAGE) as u64));
    assert_eq!(m.seek(sp, (7 * PAGE) as u64, false), Err(-ENXIO));
    assert_eq!(m.seek(sp, (10 * PAGE) as u64, true), Err(-ENXIO));

    // Compressed file reports data until EOF.
    assert_eq!(m.seek(comp.ino, 0, false), Ok(0));
    assert_eq!(m.seek(comp.ino, 0, true), Ok((4 * PAGE) as u64));

    // Invalid hole selector.
    let mut pos = 0u64;
    assert_eq!(unsafe { nxfs_k_seek(m.fs, sp, 0, 2, &mut pos) }, -EINVAL);
}

#[test]
fn clone_range_shares_blocks_and_handles_edge_cases() {
    reset_write_hook();
    let mut v = Volume::mount(formatted_disk(8192), false, (1000, 0)).unwrap();
    let root = v.root().unwrap();
    let comp = v.create(root, b"comp", 0o644).unwrap();
    v.set_compression(comp, true).unwrap();
    let comp_data = alloc::vec![0x33u8; 4 * PAGE];
    v.write_at(comp, 0, &comp_data).unwrap();
    let mut m = Mount::new(v.unmount().unwrap(), 0);

    let src = m.create(b"src");
    let dst = m.create(b"dst");
    let pat: Vec<u8> = (0..4 * PAGE).map(|i| (i * 13 + 7) as u8).collect();
    assert_eq!(m.write(src, 0, &pat), 0);

    // Aligned clone shares physical blocks.
    let (rc, cloned, a) = m.clone_range(src, 0, dst, 0, (4 * PAGE) as u64);
    assert_eq!(rc, 0);
    assert_eq!(cloned, (4 * PAGE) as u64);
    assert_eq!(a.size, (4 * PAGE) as u64);
    assert_eq!(m.map_first(src, 0), m.map_first(dst, 0));
    assert!(m.map_first(src, 0).is_some());

    // Overwriting destination isolates source (CoW).
    assert_eq!(m.write(dst, 0, &alloc::vec![0xff; PAGE]), 0);
    assert_ne!(m.map_first(src, 0), m.map_first(dst, 0));
    assert_eq!(&m.read_all(src)[..PAGE], &pat[..PAGE]);
    assert!(m.read_all(dst)[..PAGE].iter().all(|&b| b == 0xff));

    // Compressed source falls back to copy and updates dst mtime/ctime.
    let dst_c = m.create(b"dst_c");
    let (rc, cloned, a) = m.clone_range(comp.ino, 0, dst_c, 0, comp_data.len() as u64);
    assert_eq!(rc, 0);
    assert_eq!(cloned, comp_data.len() as u64);
    assert_eq!(m.read_all(dst_c), comp_data);
    assert!(a.mtime_sec > a.btime_sec || a.mtime_nsec > a.btime_nsec);

    // Inline source into inline destination copies and updates timestamps.
    let inl_s = m.create(b"inl_s");
    let inl_d = m.create(b"inl_d");
    assert_eq!(m.write(inl_s, 0, b"short"), 0);
    let (rc, cloned, a) = m.clone_range(inl_s, 0, inl_d, 0, 5);
    assert_eq!(rc, 0);
    assert_eq!(cloned, 5);
    assert_eq!(m.read_all(inl_d), b"short");
    assert!(a.mtime_sec > a.btime_sec || a.mtime_nsec > a.btime_nsec);

    // Same-inode non-overlapping clone succeeds; overlapping fails with -EINVAL.
    let (rc, cloned, _) = m.clone_range(src, 0, src, (4 * PAGE) as u64, (4 * PAGE) as u64);
    assert_eq!(rc, 0);
    assert_eq!(cloned, (4 * PAGE) as u64);
    assert_eq!(m.map_first(src, 0), m.map_first(src, 4));
    assert_eq!(
        m.clone_range(src, 0, src, PAGE as u64, (2 * PAGE) as u64).0,
        -EINVAL
    );

    // Argument validation.
    assert_eq!(m.clone_range(src, 0, dst, 0, 0).0, -EINVAL);
    assert_eq!(
        m.clone_range(src, 0, dst, i64::MAX as u64, PAGE as u64).0,
        -EFBIG
    );
    assert_eq!(m.clone_range(m.root, 0, dst, 0, PAGE as u64).0, -EINVAL);
    assert_eq!(m.clone_range(999_999, 0, dst, 0, PAGE as u64).0, -ENOENT);

    // Aborted mount refuses mutations.
    assert_eq!(m.write(src, 0, b"x"), 0);
    WRITE_HOOK.with(|s| {
        let mut st = s.borrow_mut();
        st.fail_flush_after = Some(0);
        st.fail_flush_err = -EIO;
    });
    assert_eq!(m.commit(), -EIO);
    WRITE_HOOK.with(|s| s.borrow_mut().fail_flush_after = None);
    assert_eq!(unsafe { nxfs_k_is_aborted(m.fs) }, 1);
    assert_eq!(m.fallocate(src, 0, 0, PAGE as u64).0, -EIO);
    assert_eq!(m.clone_range(src, 0, dst, 0, PAGE as u64).0, -EIO);
    assert_eq!(m.umount(), -EIO);
    assert_fsck(m.disk());
}

#[test]
fn range_ops_survive_memory_pressure() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(8192), 0);
    let src = m.create(b"src");
    let dst = m.create(b"dst");
    let session = fault_alloc::FaultSession::begin();
    session.arm_all();
    assert_eq!(m.fallocate(src, 0, 0, (16 * PAGE) as u64).0, 0);
    assert_eq!(
        m.fallocate(
            src,
            NXFS_K_FALLOC_PUNCH_HOLE | NXFS_K_FALLOC_KEEP_SIZE,
            (2 * PAGE) as u64,
            (4 * PAGE) as u64
        )
        .0,
        0
    );
    assert_eq!(
        m.fallocate(
            src,
            NXFS_K_FALLOC_ZERO_RANGE | NXFS_K_FALLOC_KEEP_SIZE,
            (6 * PAGE) as u64,
            (4 * PAGE) as u64
        )
        .0,
        0
    );
    assert_eq!(m.clone_range(src, 0, dst, 0, (16 * PAGE) as u64).0, 0);
    // (It may refuse for want of memory, but then nothing has changed.)
    assert_eq!(m.write(dst, 0, &[0; PAGE]), 0);
    let rc = m.dedupe_range(src, 0, dst, 0, PAGE as u64).0;
    assert!(rc == 0 || rc == -ENOMEM, "{rc}");
    assert_eq!(m.commit(), 0);
    assert_eq!(session.disarm(), 0);
    // Read-only seek returns -ENOMEM cleanly when allocation fails.
    session.arm_all();
    let rc = m.seek(src, 0, true);
    assert!(rc.is_ok() || rc == Err(-ENOMEM));
    let _ = session.finish();
    m.umount_clean();
    assert_fsck(m.disk());
}

#[test]
fn range_ops_fit_kernel_stack_budgets() {
    let stack_size = if cfg!(debug_assertions) {
        2 * 1024 * 1024
    } else {
        512 * 1024
    };
    let rows = std::thread::Builder::new()
        .name("nxfs-k-range-stack".into())
        .stack_size(stack_size)
        .spawn(|| {
            reset_write_hook();
            let mut m = Mount::new(formatted_disk(16_384), 0);
            let src = m.create(b"src");
            let dst = m.create(b"dst");
            let pat = alloc::vec![0x77u8; 32 * PAGE];
            assert_eq!(m.write(src, 0, &pat), 0);
            let (base, _) = unsafe { stack_region() };
            let mut peaks = std::collections::BTreeMap::new();
            let mut measure = |name: &'static str, f: &mut dyn FnMut() -> i32| {
                let (rc, peak) = measure_here(base, f);
                assert_eq!(rc, 0, "{name}");
                let at: &mut usize = peaks.entry(name).or_default();
                *at = (*at).max(peak);
            };
            measure("falloc", &mut || {
                m.fallocate(dst, 0, 0, (32 * PAGE) as u64).0
            });
            measure("punch", &mut || {
                m.fallocate(
                    dst,
                    NXFS_K_FALLOC_PUNCH_HOLE | NXFS_K_FALLOC_KEEP_SIZE,
                    (4 * PAGE) as u64,
                    (8 * PAGE) as u64,
                )
                .0
            });
            measure("zero", &mut || {
                m.fallocate(
                    dst,
                    NXFS_K_FALLOC_ZERO_RANGE | NXFS_K_FALLOC_KEEP_SIZE,
                    (8 * PAGE) as u64,
                    (8 * PAGE) as u64,
                )
                .0
            });
            measure("seek", &mut || match m.seek(dst, 0, true) {
                Ok(_) => 0,
                Err(e) => e,
            });
            measure("run", &mut || match m.next_run(dst, 0) {
                Ok(Some(_)) => 0,
                Ok(None) => 1,
                Err(e) => e,
            });
            measure("pieces", &mut || {
                let at = |k: usize| Piece {
                    off: (2 * k * PAGE) as u64,
                    len: PAGE as u64,
                };
                let pieces: Vec<Piece> = (0..16).map(at).collect();
                match m.write_pieces(src, &pieces, &pat[..16 * PAGE]) {
                    (0, done, _) => (done != 16) as i32,
                    (rc, ..) => rc,
                }
            });
            measure("clone", &mut || {
                m.clone_range(src, 0, dst, 0, (32 * PAGE) as u64).0
            });
            assert_eq!(m.write(dst, 0, &pat), 0);
            measure("dedupe", &mut || {
                m.dedupe_range(src, 0, dst, 0, (32 * PAGE) as u64).0
            });
            peaks
        })
        .unwrap()
        .join()
        .unwrap();
    for (name, peak) in rows {
        std::println!("NXFS_K_RANGE_STACK {name:<8} peak={peak:>5} B");
        let limit = if cfg!(debug_assertions) {
            128 * 1024
        } else {
            9 * 1024
        };
        assert!(peak <= limit, "{name}: {peak} B > {limit} B");
    }
}

/// Files of the largest size with a few extents: one call passes a hole of any length,
/// and `NXFS_K_RANGE_MAX` limits what is behind it.
#[test]
fn range_calls_pass_a_hole_in_one_step() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(16384), 0);
    let (src, dst) = (m.create(b"src"), m.create(b"dst"));
    let page = PAGE as u64;
    let far = 1u64 << 62;
    let max = i64::MAX as u64;
    let block = alloc::vec![7; PAGE];
    assert_eq!(m.write(src, far, &block), 0);
    assert_eq!(m.write(src, max - 100, &block[..100]), 0);

    assert_eq!(m.unmapped(src, 0, max), far);
    assert_eq!(m.unmapped(src, 0, 5 * page + 1), 5 * page + 1);
    assert_eq!(m.unmapped(src, 1, max), 0);
    assert_eq!(m.unmapped(src, far, max), 0);
    assert_eq!(m.unmapped(dst, 0, max), max);

    let mut done = 0;
    let mut calls = 0;
    while done < max {
        let (rc, cloned, a) = m.clone_range(src, done, dst, done, max - done);
        assert_eq!(rc, 0);
        assert!(cloned > 0);
        done += cloned;
        assert_eq!(a.size, done);
        calls += 1;
    }
    assert!(calls <= 3, "{calls}");
    assert_eq!(m.map_first(src, far / page), m.map_first(dst, far / page));
    assert_eq!(m.seek(dst, 0, false), Ok(far));
    assert_eq!(
        m.seek(dst, far + page, false),
        Ok((max - 100) / page * page)
    );

    // What the destination has at the start counts, too.
    let other = m.create(b"other");
    assert_eq!(m.write(other, 0, &alloc::vec![7; 8 * PAGE]), 0);
    let (rc, cloned, _) = m.clone_range(src, 0, other, 0, max);
    assert_eq!((rc, cloned), (0, NXFS_K_RANGE_MAX));

    let punch = NXFS_K_FALLOC_PUNCH_HOLE | NXFS_K_FALLOC_KEEP_SIZE;
    assert_eq!(m.fallocate(dst, punch, 0, max).0, -EINVAL);
    let (rc, a) = m.fallocate(dst, punch, 0, far + NXFS_K_RANGE_MAX);
    assert_eq!((rc, a.size), (0, max));
    let rest = max - far - NXFS_K_RANGE_MAX;
    let (rc, a) = m.fallocate(dst, punch, far + NXFS_K_RANGE_MAX, rest);
    // The last block is only partly in the range: it has zeros now.
    assert_eq!((rc, a.blocks), (0, 8));
    assert_eq!(m.unmapped(dst, 0, max), max / page * page);
    assert_eq!(m.commit(), 0);
}

#[test]
fn compression_is_a_flag_of_regular_files() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(8192), 0);
    let f = m.create(b"f");
    let data = alloc::vec![0x5c; 64 * PAGE];
    let set = |m: &mut Mount, ino, on| {
        let mut a = NxfsKAttr::default();
        let t = m.tick();
        let set = if on { INODE_COMPRESS } else { 0 };
        let rc = unsafe { nxfs_k_set_flags(m.fs, ino, set, INODE_COMPRESS ^ set, t, 0, &mut a) };
        (rc, a.flags & INODE_COMPRESS != 0)
    };
    assert_eq!(set(&mut m, f, true), (0, true));
    assert_eq!(m.write(f, 0, &data), 0);
    assert_eq!(m.commit(), 0);
    let run = m.next_run(f, 0).unwrap().unwrap();
    assert_eq!(run.flags & 0x8, 0x8, "compressed: {run:?}");
    assert_eq!(set(&mut m, f, false), (0, false));
    assert_eq!(m.write(f, 0, &data[..PAGE]), 0);
    assert_eq!(m.commit(), 0);
    assert_eq!(m.next_run(f, 0).unwrap().unwrap().flags & 0x8, 0);
    assert_eq!(m.read_all(f), data);
    let root = m.root;
    assert_eq!(set(&mut m, root, true).0, -EINVAL);
    assert_eq!(set(&mut m, 999_999, true).0, -ENOENT);
}

/// The shim obeys them; the core keeps them, and changes nothing if the call fails.
#[test]
fn immutable_and_append_only_stay_after_a_new_mount() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(8192), 0);
    let (f, root) = (m.create(b"f"), m.root);
    let both = INODE_IMMUTABLE | INODE_APPEND;
    let call = |m: &mut Mount, ino, set, clear| {
        let mut a = NxfsKAttr::default();
        let t = m.tick();
        let rc = unsafe { nxfs_k_set_flags(m.fs, ino, set, clear, t, 0, &mut a) };
        (rc, a.flags)
    };
    let all = both | INODE_COMPRESS;
    assert_eq!(call(&mut m, f, all, 0), (0, all));
    assert_eq!(call(&mut m, f, 0, INODE_APPEND), (0, all ^ INODE_APPEND));
    assert_eq!(call(&mut m, root, INODE_APPEND, 0), (0, INODE_APPEND));
    assert_eq!(call(&mut m, root, INODE_IMMUTABLE, both).0, -EINVAL);
    assert_eq!(call(&mut m, root, all, 0).0, -EINVAL);
    assert_eq!(call(&mut m, f, 1 << 2, 0).0, -EINVAL);
    let null = core::ptr::null_mut();
    assert_eq!(
        unsafe { nxfs_k_set_flags(m.fs, f, INODE_APPEND, INODE_IMMUTABLE, 5000, 0, null) },
        0
    );
    assert_eq!(m.commit(), 0);
    m.umount_clean();
    let again = Mount::new(m.disk(), 0);
    let a = lookup(again.fs, again.root, b"f");
    assert_eq!(a.flags, INODE_APPEND | INODE_COMPRESS);
    // No call of the core refuses to work on them.
    let mut again = again;
    assert_eq!(call(&mut again, root, 0, INODE_APPEND), (0, 0));
}

/// Pages of a file that do not follow each other, in as few calls as they allow.
#[test]
fn scattered_pages_are_written_together() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(16384), 0);
    let f = m.create(b"f");
    let mut file = alloc::vec![1; 300 * PAGE + 50];
    assert_eq!(m.write(f, 0, &file[..200 * PAGE]), 0);
    assert_eq!(m.write(f, 200 * PAGE as u64, &file[200 * PAGE..]), 0);
    // 100 pages, and the end of the file.
    let mut pieces: Vec<Piece> = (0..100)
        .map(|k| Piece {
            off: (3 * k * PAGE) as u64,
            len: PAGE as u64,
        })
        .collect();
    pieces.push(Piece {
        off: 300 * PAGE as u64,
        len: 50,
    });
    let data: Vec<u8> = (0..100 * PAGE + 50).map(|k| (k / 100) as u8).collect();
    let (mut first, mut from, mut calls) = (0, 0, 0);
    while first < pieces.len() {
        let (rc, done, a) = m.write_pieces(f, &pieces[first..], &data[from..]);
        assert_eq!((rc, a.size), (0, file.len() as u64));
        assert!(done > 0);
        for p in &pieces[first..first + done as usize] {
            let (off, len) = (p.off as usize, p.len as usize);
            file[off..off + len].copy_from_slice(&data[from..from + len]);
            from += len;
        }
        assert!(m.read_all(f) == file);
        first += done as usize;
        calls += 1;
    }
    assert!(calls <= 3, "{calls}");

    assert_eq!(m.write_pieces(f, &[], &data).0, -EINVAL);
    assert_eq!(m.write_pieces(f, &pieces, &data[..PAGE - 1]).0, -EINVAL);
    assert_eq!(m.write_pieces(1 << 40, &pieces, &data).0, -ENOENT);
    assert!(m.read_all(f) == file);
    m.umount_clean();
    let again = Mount::new(m.disk(), 0);
    let a = lookup(again.fs, again.root, b"f");
    assert!(again.read_all(a.ino) == file);
}

/// A mount that is refused has changed nothing on the device.
#[test]
fn a_refused_mount_writes_nothing() {
    use nxfs::engine::format::{Key, ROOT_TREE, T_DEFAULT_SUBVOL};
    let base = || {
        let mut v = Volume::format(MemoryDisk::new(8192), UUID, HKEY, (4000, 0)).unwrap();
        let root = v.root().unwrap();
        v.create(root, b"f", 0o644).unwrap();
        v
    };
    // The default subvolume is a read-only snapshot, or there is none.
    for case in 0..2 {
        let mut v = base();
        let id = match case {
            0 => v.snapshot(b"s", true).unwrap(),
            _ => 0xdead,
        };
        v.sync().unwrap();
        v.store.begin().unwrap();
        v.store
            .insert(
                ROOT_TREE,
                Key::new(0, T_DEFAULT_SUBVOL, 0),
                &id.to_le_bytes(),
            )
            .unwrap();
        v.store.commit((4001, 0)).unwrap();
        let disk = v.unmount().unwrap();
        let nblocks = disk.total_blocks();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(disk),
        });
        let dev = (&mut *img as *mut TestImage).cast();
        let mut fs = ptr::null_mut();
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 5000, 0);
        reset_write_hook();
        let rc = unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) };
        assert!(rc < 0 && fs.is_null(), "case {case}: {rc}");
        if case == 0 {
            assert_eq!(rc, -EROFS);
        }
        // (Also none that write what is there already.)
        let calls = WRITE_HOOK.with(|s| {
            let s = s.borrow();
            s.write_block_calls + s.write_blocks_calls + s.flush_calls + s.discard_calls
        });
        assert_eq!(calls, 0, "case {case}");
    }
}

#[test]
fn dedupe_range_shares_equal_blocks_only() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(8192), 0);
    let (a, b) = (m.create(b"a"), m.create(b"b"));
    let mut data: Vec<u8> = (0..4 * PAGE).map(|i| (i / 7) as u8).collect();
    assert_eq!(m.write(a, 0, &data), 0);
    data[3 * PAGE] ^= 1;
    assert_eq!(m.write(b, 0, &data), 0);
    let mut call = |from: usize, to: usize, len: usize| {
        m.dedupe_range(a, from as u64, b, to as u64, len as u64)
    };
    let (rc, done, before) = call(0, 0, PAGE);
    assert_eq!((rc, done), (0, PAGE as u64));
    let (rc, done, after) = call(0, 0, 4 * PAGE);
    assert_eq!((rc, done), (0, 3 * PAGE as u64));
    assert_eq!(
        (before.mtime_sec, before.ctime_sec, before.blocks),
        (after.mtime_sec, after.ctime_sec, after.blocks)
    );
    assert_eq!(call(3 * PAGE, 3 * PAGE, PAGE).1, 0);
    assert_eq!(call(0, 1, PAGE).0, -EINVAL);
    assert_eq!(call(0, 0, 0).0, -EINVAL);
    assert_eq!(call(0, 0, NXFS_K_RANGE_MAX as usize + PAGE).0, -EINVAL);
    for page in 0..4 {
        let same = m.map_first(a, page) == m.map_first(b, page);
        assert_eq!(same, page < 3, "page {page}");
    }
    assert_eq!(m.read_all(b), data);
    assert_eq!(m.umount(), 0);
    assert_fsck(m.disk());
}

/// The option is for new data, can change with a remount, and is refused without LZ4.
#[test]
fn compress_is_an_option_of_volumes_with_lz4() {
    reset_write_hook();
    let compressed = |m: &mut Mount, name: &[u8], more: u32| {
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM | more, m.tick(), 0);
        let rc = unsafe { nxfs_k_remount(m.fs, &opts) };
        let ino = m.create(name);
        assert_eq!(m.write(ino, 0, &[7; 16 * PAGE]), 0);
        assert_eq!(m.read_all(ino), [7; 16 * PAGE]);
        (rc, m.next_run(ino, 0).unwrap().unwrap().flags & 0x8 != 0)
    };
    let mut m = Mount::new(formatted_disk(4096), NXFS_K_MNT_COMPRESS);
    assert_eq!(compressed(&mut m, b"a", NXFS_K_MNT_COMPRESS), (0, true));
    assert_eq!(compressed(&mut m, b"b", 0), (0, false));
    assert_eq!(compressed(&mut m, b"c", NXFS_K_MNT_COMPRESS), (0, true));
    assert_eq!(m.umount(), 0);
    assert_fsck(m.disk());

    let plain = Volume::format(MemoryDisk::new(4096), UUID, HKEY, (1000, 0)).unwrap();
    let mut m = Mount::new(plain.unmount().unwrap(), 0);
    let refused = compressed(&mut m, b"a", NXFS_K_MNT_COMPRESS);
    assert_eq!(refused, (-EOPNOTSUPP, false));
    assert_eq!(m.umount(), 0);
    assert_fsck(m.disk());
}

fn begin_check(m: &Mount) -> Result<*mut NxfsKCheck, i32> {
    let mut check = ptr::null_mut();
    match unsafe { nxfs_k_check_begin(m.fs, &mut check) } {
        0 => Ok(check),
        rc => {
            assert!(check.is_null());
            Err(rc)
        }
    }
}

/// `meanwhile` runs between the steps. The report, and what comes after it.
fn run_check(m: &mut Mount, room: usize, mut meanwhile: impl FnMut(&mut Mount)) -> (String, i32) {
    let check = begin_check(m).unwrap();
    let (mut buf, mut out) = (alloc::vec![0; room], Vec::new());
    let end = loop {
        let mut len = room;
        match unsafe { nxfs_k_check_read(m.fs, check, buf.as_mut_ptr(), &mut len) } {
            0 if len == 0 => break 0,
            0 => out.extend_from_slice(&buf[..len]),
            rc if rc == -EAGAIN => meanwhile(m),
            rc => break rc,
        }
    };
    // The end stays the end.
    let mut len = room;
    let again = unsafe { nxfs_k_check_read(m.fs, check, buf.as_mut_ptr(), &mut len) };
    assert_eq!((again, len), (end, 0));
    unsafe { nxfs_k_check_end(m.fs, check) };
    (String::from_utf8(out).unwrap(), end)
}

/// It sees the commit with which it began, whatever is written meanwhile, and there is
/// one at a time.
#[test]
fn a_volume_is_checked_while_it_is_in_use() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(16_384), 0);
    for i in 0..600 {
        let ino = m.create(alloc::format!("file{i}").as_bytes());
        assert_eq!(m.write(ino, 0, &[i as u8; 5000]), 0);
    }
    assert_eq!(m.commit(), 0);
    let mut n = 0;
    for room in [7, 65_536] {
        let mut steps = 0;
        let (text, end) = run_check(&mut m, room, |m| {
            steps += 1;
            n += 1;
            assert_eq!(begin_check(m), Err(-EBUSY));
            let ino = m.create(alloc::format!("while{n}").as_bytes());
            assert_eq!(m.write(ino, 0, &[1; 9000]), 0);
            assert_eq!(m.commit(), 0);
        });
        assert!(steps > 3, "{steps} steps");
        assert_eq!(end, 0, "{text}");
        assert!(text.contains("nxfs fsck: 0 corruption"), "{text}");
    }
    // One that ends early makes room for the next one, and so does an unmount.
    let check = begin_check(&m).unwrap();
    unsafe { nxfs_k_check_end(m.fs, check) };
    let check = begin_check(&m).unwrap();
    let ro = rw_opts(NXFS_K_MNT_RDONLY, m.tick(), 0);
    assert_eq!(unsafe { nxfs_k_remount(m.fs, &ro) }, 0);
    let (mut buf, mut len) = ([0; 100], 100);
    let rc = loop {
        match unsafe { nxfs_k_check_read(m.fs, check, buf.as_mut_ptr(), &mut len) } {
            rc if rc == -EAGAIN => len = 100,
            rc => break rc,
        }
    };
    // (Read-only from here on: nothing is missing for a check, or it says so.)
    assert!(rc == -ECANCELED || rc == 0 && len > 0, "{rc}");
    unsafe { nxfs_k_check_end(m.fs, check) };
    let (text, end) = run_check(&mut m, 4096, |_| {});
    assert_eq!(end, 0, "{text}");
    assert_eq!(m.umount(), 0);
    assert_fsck(m.disk());
}

/// The report names the damage, and the error after it says that there is some.
#[test]
fn a_check_of_a_mounted_volume_finds_damage() {
    reset_write_hook();
    let mut m = Mount::new(formatted_disk(4096), 0);
    // The copies of the label and of the commits at the end.
    let end = m.nblocks;
    for b in end - 32..end {
        let mut disk = m.img.disk.lock().unwrap();
        disk.write_block(b, &[0x5a; PAGE]).unwrap();
    }
    let (text, end) = run_check(&mut m, 50, |_| {});
    assert_eq!(end, linux_errno(NxfsError::Corrupted), "{text}");
    assert!(
        text.contains("CORRUPT: ") && text.contains("label"),
        "{text}"
    );
    m.umount();
}
