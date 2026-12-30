// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Block devices for NXFS: the `BlockDevice` trait (with the copy
//! methods pools use), an in-memory device, a file-backed device (hosted
//! Unix), and CRC32C.

extern crate alloc;

#[cfg(not(test))]
use alloc::vec;
use alloc::vec::Vec;

#[cfg(unix)]
use libc::{EBUSY, EINVAL, EIO};
#[cfg(not(unix))]
const EINVAL: i32 = 22;
#[cfg(not(unix))]
const EIO: i32 = 5;
/// No space (a full disk under an image file).
pub(crate) const ENOSPC: i32 = 28;
pub(crate) const ENOMEM: i32 = 12;

#[cfg(unix)]
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::io::{Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, FileTypeExt};
#[cfg(unix)]
use std::path::Path;

/// Block size of every NXFS device (bytes).
pub const BLOCK_SIZE: usize = 4096;

const fn crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

/// Slicing-by-8 tables: `[0]` is the byte table, `[k]` the CRC of a byte
/// followed by `k` zero bytes, so eight bytes fold in one step.
const fn crc32c_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = crc32c_table();
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}
static CRC32C_TABLES: [[u32; 256]; 8] = crc32c_tables();

/// Portable CRC32C update (no final inversion), eight bytes a step.
fn crc32c_sw(mut crc: u32, data: &[u8]) -> u32 {
    let t = &CRC32C_TABLES;
    let (words, rest) = data.as_chunks::<8>();
    for c in words {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize]
            ^ t[2][((hi >> 8) & 0xff) as usize]
            ^ t[1][((hi >> 16) & 0xff) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in rest {
        crc = t[0][((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

/// CRC32C with the SSE4.2 `crc32` instruction (the same polynomial, so the
/// same values as `crc32c_sw`).
#[cfg(all(
    target_arch = "x86_64",
    any(
        target_feature = "sse4.2",
        test,
        not(any(target_os = "none", target_os = "uefi"))
    )
))]
#[target_feature(enable = "sse4.2")]
fn crc32c_sse42(crc: u32, data: &[u8]) -> u32 {
    use core::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let (words, rest) = data.as_chunks::<8>();
    let mut c = u64::from(crc);
    for w in words {
        c = _mm_crc32_u64(c, u64::from_le_bytes(*w));
    }
    let mut crc = c as u32;
    for &b in rest {
        crc = _mm_crc32_u8(crc, b);
    }
    crc
}

/// CRC32C with the Armv8 CRC instructions.
#[cfg(all(
    target_arch = "aarch64",
    any(
        target_feature = "crc",
        test,
        not(any(target_os = "none", target_os = "uefi"))
    )
))]
#[target_feature(enable = "crc")]
fn crc32c_armv8(mut crc: u32, data: &[u8]) -> u32 {
    use core::arch::aarch64::{__crc32cb, __crc32cd};
    let (words, rest) = data.as_chunks::<8>();
    for w in words {
        crc = __crc32cd(crc, u64::from_le_bytes(*w));
    }
    for &b in rest {
        crc = __crc32cb(crc, b);
    }
    crc
}

/// Update a CRC32C register with `data` (no initial or final inversion).
/// Uses the CPU's CRC32C instruction when it has one: checked at run time
/// on hosted targets, at build time on bare metal; the portable tables
/// otherwise. Every path computes the same value.
pub fn crc32c_update(crc: u32, data: &[u8]) -> u32 {
    #[cfg(all(feature = "extern-crc32c", target_os = "none"))]
    return {
        unsafe extern "C" {
            // The Linux kernel's crc32c(): raw register in and out.
            safe fn nxfs_c_crc32c(crc: u32, data: *const u8, len: usize) -> u32;
        }
        nxfs_c_crc32c(crc, data.as_ptr(), data.len())
    };
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.2"))]
    // SAFETY: the build enables SSE4.2 for every CPU this runs on.
    return unsafe { crc32c_sse42(crc, data) };
    #[cfg(all(
        target_arch = "x86_64",
        not(target_feature = "sse4.2"),
        any(test, not(any(target_os = "none", target_os = "uefi")))
    ))]
    if std::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU reported SSE4.2.
        return unsafe { crc32c_sse42(crc, data) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
    // SAFETY: the build enables the CRC extension for every CPU this runs on.
    return unsafe { crc32c_armv8(crc, data) };
    #[cfg(all(
        target_arch = "aarch64",
        not(target_feature = "crc"),
        any(test, not(any(target_os = "none", target_os = "uefi")))
    ))]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU reported the CRC extension.
        return unsafe { crc32c_armv8(crc, data) };
    }
    #[allow(unreachable_code)]
    crc32c_sw(crc, data)
}

pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_update(!0u32, data)
}

/// Where a volume lives: blocks of 4096 bytes.
///
/// `Ok` of a write says only that the device has accepted the block: it may be in a
/// cache or a queue, and an error may come later. `Ok` of `flush` says that everything
/// accepted before is on the medium. An error of `flush` speaks of all that was
/// written since the last one that was `Ok`, also if it is reported only once: a later
/// `Ok` does not take it back.
pub trait BlockDevice {
    fn read_block(
        &self,
        block_id: u64,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32>;
    /// Read a contiguous, whole-block range. Pool and recovery devices may
    /// keep the default so their per-block routing and copy logic is used.
    fn read_blocks(&self, start: u64, buf: &mut [u8]) -> core::result::Result<(), i32> {
        if !buf.len().is_multiple_of(BLOCK_SIZE) {
            return Err(EINVAL);
        }
        for (i, block) in buf.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
            let b = start.checked_add(i as u64).ok_or(EIO)?;
            self.read_block(b, block)?;
        }
        Ok(())
    }
    fn write_block(
        &mut self,
        block_id: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32>;
    /// Write a contiguous, whole-block range. Pools keep the default so
    /// redundancy placement and RAID-Z parity remain per-block.
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), i32> {
        if !buf.len().is_multiple_of(BLOCK_SIZE) {
            return Err(EINVAL);
        }
        for (i, block) in buf.as_chunks::<BLOCK_SIZE>().0.iter().enumerate() {
            let b = start.checked_add(i as u64).ok_or(EIO)?;
            self.write_block(b, block)?;
        }
        Ok(())
    }
    /// `write_block` for a block that has its place for good and cannot go
    /// elsewhere (a bitmap): a pool writes it also where a member is missing, to
    /// the ones that are here. The rebuild copies it.
    fn write_in_place(
        &mut self,
        block_id: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        self.write_block(block_id, buf)
    }
    fn total_blocks(&self) -> u64;

    /// Does `read_early` do anything?
    fn reads_early(&self) -> bool {
        false
    }
    /// A hint: `block` is likely to be read soon with `read_block`. The
    /// device may fetch it in the background; it reports no error here.
    fn read_early(&self, _block: u64) {}

    fn flush(&mut self) -> core::result::Result<(), i32> {
        Ok(())
    }

    /// Copies of `block` a redundant device can return (pools);
    /// 1 for a plain device.
    fn copies(&self, _block: u64) -> usize {
        1
    }

    /// Whether another copy of `block`, or what it could be rebuilt from, is
    /// out of reach for now: on a member of a pool that is missing, or that is
    /// back but outdated. Such a copy may be good although all others are
    /// damaged.
    /// Plain devices: never.
    fn copies_missing(&self, _block: u64) -> bool {
        false
    }

    /// Read copy `copy` of `block` (0 = the one `read_block` returns first).
    fn read_copy(
        &self,
        block_id: u64,
        copy: usize,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        if copy == 0 {
            self.read_block(block_id, buf)
        } else {
            Err(-5)
        }
    }

    /// A hint: nothing needs these blocks any more, and the device may forget them.
    fn discard(&mut self, _start_block: u64, _count: u64) -> core::result::Result<(), i32> {
        Ok(())
    }

    /// Transaction hooks for devices that buffer per-transaction state
    /// (a RAID-Z pool's pending parity rows): a mark at a savepoint, a
    /// rollback to it, and the end of an aborted transaction. Plain devices
    /// keep nothing.
    fn txn_mark(&self) -> u64 {
        0
    }

    fn txn_rollback_to(&mut self, _mark: u64) {}
    fn txn_discard(&mut self) {}

    /// What else a volume with several devices has to be asked.
    fn pool(&self) -> Option<&dyn crate::engine::pool::PoolHooks> {
        None
    }
    fn pool_mut(&mut self) -> Option<&mut dyn crate::engine::pool::PoolHooks> {
        None
    }

    /// Make the device `new_total_blocks` blocks large, more than now.
    /// `Volume::grow` calls it if the device is too small. The default
    /// refuses: then a volume grows only as far as its device goes.
    fn resize(&mut self, _new_total_blocks: u64) -> core::result::Result<(), i32> {
        Err(EIO)
    }
}

/// Blocks of a `MemoryDisk` in the library's own tests, where copies must be
/// cheap. No other build has it.
#[cfg(test)]
#[path = "storage_test_blocks.rs"]
mod test_blocks;

/// An in-memory block device (tests, tools, RAM-backed volumes).
#[derive(Clone, Debug)]
pub struct MemoryDisk {
    #[cfg(not(test))]
    blocks: Vec<[u8; BLOCK_SIZE]>,
    #[cfg(test)]
    blocks: test_blocks::TestBlocks,
    /// Discarded ranges, recorded only after `record_discards(true)`. Off
    /// by default: the log grows with every discard (each commit that
    /// frees blocks), and a clone's first append reallocates it
    /// whole, which a heap measurement would count as the volume's.
    pub discard_log: Vec<(u64, u64)>,
    pub flush_count: u64,
    record_discards: bool,
    /// Zero discarded blocks, as a real device may (a punched hole or
    /// TRIM reads back as zeros). On by default in test builds, so tests
    /// see what hardware does to a discarded block;
    /// off otherwise, where discard stays a no-op.
    zero_discards: bool,
}

impl MemoryDisk {
    pub fn new(num_blocks: usize) -> Self {
        Self {
            #[cfg(not(test))]
            blocks: vec![[0; BLOCK_SIZE]; num_blocks],
            #[cfg(test)]
            blocks: test_blocks::TestBlocks::new(num_blocks),
            discard_log: Vec::new(),
            flush_count: 0,
            record_discards: false,
            zero_discards: cfg!(any(test, feature = "test-internals")),
        }
    }

    /// Record discarded ranges in `discard_log` (off by default).
    pub fn record_discards(&mut self, on: bool) {
        self.record_discards = on;
    }

    /// Zero discarded blocks (default: on in test builds, off otherwise).
    pub fn zero_discards(&mut self, on: bool) {
        self.zero_discards = on;
    }
}

impl BlockDevice for MemoryDisk {
    fn read_block(
        &self,
        block_id: u64,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        let index = usize::try_from(block_id).map_err(|_| EIO)?;
        let block = self.blocks.get(index).ok_or(EIO)?;
        buf.copy_from_slice(block);
        Ok(())
    }

    fn write_block(
        &mut self,
        block_id: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        let index = usize::try_from(block_id).map_err(|_| EIO)?;
        let block = self.blocks.get_mut(index).ok_or(EIO)?;
        block.copy_from_slice(buf);
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        self.blocks.len() as u64
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.flush_count = self.flush_count.saturating_add(1);
        Ok(())
    }

    fn discard(&mut self, start_block: u64, count: u64) -> core::result::Result<(), i32> {
        let end = start_block.checked_add(count).ok_or(EIO)?;
        if end > self.total_blocks() {
            return Err(EIO);
        }
        if count > 0 && self.record_discards {
            self.discard_log.push((start_block, count));
        }
        if self.zero_discards {
            let a = usize::try_from(start_block).map_err(|_| EIO)?;
            let e = usize::try_from(end).map_err(|_| EIO)?;
            #[cfg(test)]
            self.blocks.zero(a..e);
            #[cfg(not(test))]
            for b in &mut self.blocks[a..e] {
                *b = [0; BLOCK_SIZE];
            }
        }
        Ok(())
    }

    fn resize(&mut self, new_total_blocks: u64) -> core::result::Result<(), i32> {
        let new_len = usize::try_from(new_total_blocks).map_err(|_| EIO)?;
        if new_len < self.blocks.len() {
            return Err(EINVAL);
        }
        self.blocks.resize(new_len, [0; BLOCK_SIZE]);
        Ok(())
    }
}

#[cfg(unix)]
pub struct FileDisk {
    file: File,
    blocks: u64,
    is_block_device: bool,
}

/// Take the volume lock on an image or device: exclusive for writing, shared
/// for reading only. `EBUSY` if another open file holds it in a way that
/// conflicts. Two writers on one volume destroy it, and a FUSE mount keeps
/// writing after `umount` returned, so this is checked on every open. The
/// kernel drops the lock when the file is closed, also after a crash.
///
/// The lock is advisory (`flock`): it covers NXFS programs on this machine
/// that open the same file or device node. On a host filesystem without lock
/// support the open goes on without it.
#[cfg(unix)]
fn lock_volume(file: &File, write: bool) -> core::result::Result<(), i32> {
    use std::fs::TryLockError;
    let r = if write {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match r {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(EBUSY),
        Err(TryLockError::Error(e)) => match e.raw_os_error() {
            Some(libc::ENOLCK | libc::ENOSYS | libc::EOPNOTSUPP) => Ok(()),
            _ => Err(EIO),
        },
    }
}

/// Linux gives a block device to only one user at a time that asks for it in this way:
/// `EBUSY` if it, or a partition of it, is mounted by the kernel or belongs to a RAID, an
/// LVM volume and so on. The volume lock (`lock_volume`) knows only of NXFS programs.
#[cfg(unix)]
fn whole_device(how: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(target_os = "linux")]
    std::os::unix::fs::OpenOptionsExt::custom_flags(how, libc::O_EXCL);
    how
}

/// Every open takes the volume lock (`EBUSY` if the volume is in use): see
/// `lock_volume`. It is held until the `FileDisk` is dropped.
#[cfg(unix)]
impl FileDisk {
    pub fn open<P: AsRef<Path>>(path: P, num_blocks: u64) -> core::result::Result<Self, i32> {
        Self::open_after(path, num_blocks, |_| Ok(()))
    }

    /// `open`, if `look` agrees: it sees the file or device when nobody else can use it
    /// any more, and before anything on it changes, its size among that.
    pub fn open_after<P: AsRef<Path>>(
        path: P,
        num_blocks: u64,
        look: impl FnOnce(&File) -> core::result::Result<(), i32>,
    ) -> core::result::Result<Self, i32> {
        if num_blocks == 0 {
            return Err(EINVAL);
        }
        let byte_len = num_blocks.checked_mul(BLOCK_SIZE as u64).ok_or(EINVAL)?;
        let path = path.as_ref();
        // A block device (a partition, a disk, a loop device) has a fixed
        // size and cannot be resized with `ftruncate`: open it
        // as it is and use its first `num_blocks` blocks, which must fit
        // (EINVAL otherwise). A single volume may be smaller than its device
        // (`format::volume_blocks`); then the device's last tail blocks are
        // zeroed, so that an older volume's backup label and ring there can
        // never be taken for this one's. Everything else keeps the
        // image-file behaviour: create the file if needed and set its
        // length to exactly `num_blocks` blocks.
        let is_block_device = std::fs::metadata(path)
            .map(|m| m.file_type().is_block_device())
            .unwrap_or(false);
        if is_block_device {
            let mut file = whole_device(OpenOptions::new().read(true).write(true))
                .open(path)
                .map_err(|e| e.raw_os_error().unwrap_or(EIO))?;
            lock_volume(&file, true)?;
            let device_len = file.seek(SeekFrom::End(0)).map_err(|_| EIO)?;
            file.seek(SeekFrom::Start(0)).map_err(|_| EIO)?;
            if device_len < byte_len {
                return Err(EINVAL);
            }
            look(&file)?;
            let device_blocks = device_len / BLOCK_SIZE as u64;
            if device_blocks > num_blocks {
                let tail = crate::engine::format::TAIL_BLOCKS.min(device_blocks - num_blocks);
                let zero = [0u8; BLOCK_SIZE];
                for b in device_blocks - tail..device_blocks {
                    file.write_all_at(&zero, b * BLOCK_SIZE as u64)
                        .map_err(|_| EIO)?;
                }
                file.sync_data().map_err(|_| EIO)?;
            }
            return Ok(Self {
                file,
                blocks: num_blocks,
                is_block_device: true,
            });
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| e.raw_os_error().unwrap_or(EIO))?;
        // Before the length changes: the image may be in use.
        lock_volume(&file, true)?;
        look(&file)?;
        file.set_len(byte_len)
            .map_err(|e| e.raw_os_error().unwrap_or(EIO))?;
        Ok(Self {
            file,
            blocks: num_blocks,
            is_block_device: false,
        })
    }

    pub fn open_existing<P: AsRef<Path>>(path: P) -> core::result::Result<Self, i32> {
        Self::open_existing_with(path, true, |_| Ok(()))
    }

    /// `open_existing`, if `look` agrees (see `open_after`).
    pub fn open_existing_after<P: AsRef<Path>>(
        path: P,
        look: impl FnOnce(&File) -> core::result::Result<(), i32>,
    ) -> core::result::Result<Self, i32> {
        Self::open_existing_with(path, true, look)
    }

    /// Open an existing image or device without write access (a `0o444`
    /// image, a read-only block device), for read-only mounts.
    /// Writes fail with `EIO`; a read-only mount never issues any.
    pub fn open_read_only<P: AsRef<Path>>(path: P) -> core::result::Result<Self, i32> {
        Self::open_existing_with(path, false, |_| Ok(()))
    }

    fn open_existing_with<P: AsRef<Path>>(
        path: P,
        write: bool,
        look: impl FnOnce(&File) -> core::result::Result<(), i32>,
    ) -> core::result::Result<Self, i32> {
        let mut how = OpenOptions::new();
        how.read(true).write(write);
        let path = path.as_ref();
        if write && std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device()) {
            whole_device(&mut how);
        }
        let mut file = how
            .open(path)
            .map_err(|e| e.raw_os_error().unwrap_or(EIO))?;
        lock_volume(&file, write)?;
        look(&file)?;
        let meta = file.metadata().map_err(|_| EIO)?;
        let is_block_device = meta.file_type().is_block_device();
        let mut byte_len = meta.len();
        if byte_len == 0 {
            byte_len = file.seek(SeekFrom::End(0)).map_err(|_| EIO)?;
        }
        // A partition need not be a whole number of blocks; what is left over at
        // its end is not used (as in `open`).
        if byte_len < BLOCK_SIZE as u64 {
            return Err(EINVAL);
        }
        Ok(Self {
            file,
            blocks: byte_len / BLOCK_SIZE as u64,
            is_block_device,
        })
    }
}

/// Smallest `write_blocks` run that starts writeback early (one
/// `IO_RUN_BLOCKS` run).
#[cfg(target_os = "linux")]
const EARLY_WRITEBACK_BYTES: usize = 128 * 1024;

/// What a failed write to a device file returns: a full disk under an image
/// file is told apart, it is no fault of the pool member (`Pool::fail_member`).
#[cfg(unix)]
fn write_error(e: std::io::Error) -> i32 {
    match e.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => ENOSPC,
        _ => EIO,
    }
}

/// What a failed read returns: a lack of memory is told apart, it is no fault of the
/// device. (Not for a write or a flush: a part can be on the device, or was given up,
/// so the same call may not be tried again as if nothing had happened.)
#[cfg(unix)]
fn read_error(e: std::io::Error) -> i32 {
    match e.kind() {
        std::io::ErrorKind::OutOfMemory => ENOMEM,
        _ => EIO,
    }
}

#[cfg(unix)]
impl BlockDevice for FileDisk {
    fn read_block(
        &self,
        block_id: u64,
        buf: &mut [u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        if block_id >= self.blocks {
            return Err(EIO);
        }
        let offset = block_id.checked_mul(BLOCK_SIZE as u64).ok_or(EIO)?;
        self.file.read_exact_at(buf, offset).map_err(read_error)
    }

    fn read_blocks(&self, start: u64, buf: &mut [u8]) -> core::result::Result<(), i32> {
        if !buf.len().is_multiple_of(BLOCK_SIZE) {
            return Err(EINVAL);
        }
        let blocks = (buf.len() / BLOCK_SIZE) as u64;
        let end = start.checked_add(blocks).ok_or(EIO)?;
        if end > self.blocks {
            return Err(EIO);
        }
        let offset = start.checked_mul(BLOCK_SIZE as u64).ok_or(EIO)?;
        self.file.read_exact_at(buf, offset).map_err(read_error)
    }

    fn write_block(
        &mut self,
        block_id: u64,
        buf: &[u8; BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        if block_id >= self.blocks {
            return Err(EIO);
        }
        let offset = block_id.checked_mul(BLOCK_SIZE as u64).ok_or(EIO)?;
        self.file.write_all_at(buf, offset).map_err(write_error)
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), i32> {
        if !buf.len().is_multiple_of(BLOCK_SIZE) {
            return Err(EINVAL);
        }
        let blocks = (buf.len() / BLOCK_SIZE) as u64;
        let end = start.checked_add(blocks).ok_or(EIO)?;
        if end > self.blocks {
            return Err(EIO);
        }
        let offset = start.checked_mul(BLOCK_SIZE as u64).ok_or(EIO)?;
        self.file.write_all_at(buf, offset).map_err(write_error)?;
        // Start writeback of a large run now, so the commit's flush finds
        // less to write while it holds the volume (gdb samples: FUSE
        // requests waited for that flush). Only a hint: it promises no
        // durability, and its errors are ignored because the commit's
        // `flush` reports any write failure. Small runs skip it: random
        // 4 KiB writes with fsync were a quarter slower with it.
        #[cfg(target_os = "linux")]
        if buf.len() >= EARLY_WRITEBACK_BYTES {
            use std::os::unix::io::AsRawFd;
            // SAFETY: a valid open descriptor; the range is only advisory.
            unsafe {
                libc::sync_file_range(
                    self.file.as_raw_fd(),
                    offset as libc::off64_t,
                    buf.len() as libc::off64_t,
                    libc::SYNC_FILE_RANGE_WRITE,
                );
            }
        }
        Ok(())
    }

    fn total_blocks(&self) -> u64 {
        self.blocks
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.file.sync_data().map_err(|_| EIO)
    }

    fn discard(&mut self, start_block: u64, count: u64) -> core::result::Result<(), i32> {
        #[cfg(target_os = "linux")]
        if count > 0 {
            use std::os::unix::io::AsRawFd;
            let offset = start_block.saturating_mul(BLOCK_SIZE as u64);
            let length = count.saturating_mul(BLOCK_SIZE as u64);
            // off64_t is signed: an out-of-range request is not issued (the
            // discard is advisory).
            if offset > i64::MAX as u64 || length > i64::MAX as u64 - offset {
                return Ok(());
            }
            let fd = self.file.as_raw_fd();
            unsafe {
                if self.is_block_device {
                    let range = [offset, length];
                    libc::ioctl(fd, 0x1277, range.as_ptr());
                } else {
                    // (`off_t` has 32 bits on some systems: another place.)
                    libc::fallocate64(
                        fd,
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        offset as libc::off64_t,
                        length as libc::off64_t,
                    );
                }
            }
        }
        let _ = (start_block, count);
        Ok(())
    }

    fn resize(&mut self, new_total_blocks: u64) -> core::result::Result<(), i32> {
        if new_total_blocks <= self.blocks {
            return Err(EINVAL);
        }
        let byte_len = new_total_blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(EINVAL)?;
        if self.is_block_device {
            // A block device cannot be resized here: EINVAL, not the EIO
            // that `ftruncate` would give.
            return Err(EINVAL);
        }
        self.file.set_len(byte_len).map_err(|_| EIO)?;
        self.blocks = new_total_blocks;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod file_disk_tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("nxfs-filedisk-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    #[test]
    fn open_regular_file_creates_and_sets_length() {
        let p = tmp("create");
        let d = FileDisk::open(&p, 16).unwrap();
        assert_eq!(d.blocks, 16);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 16 * BLOCK_SIZE as u64);
        drop(d);
        // An existing larger image is set to exactly the requested size.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(64 * BLOCK_SIZE as u64)
            .unwrap();
        let d = FileDisk::open(&p, 8).unwrap();
        assert_eq!(d.blocks, 8);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 8 * BLOCK_SIZE as u64);
        drop(d);
        assert_eq!(FileDisk::open(&p, 0).err(), Some(EINVAL));
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn a_volume_in_use_is_not_opened_again() {
        let p = tmp("lock");
        let d = FileDisk::open(&p, 16).unwrap();
        // A writer excludes everyone, and a refused `open` changes nothing.
        assert_eq!(FileDisk::open(&p, 8).err(), Some(EBUSY));
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 16 * BLOCK_SIZE as u64);
        assert_eq!(FileDisk::open_existing(&p).err(), Some(EBUSY));
        assert_eq!(FileDisk::open_read_only(&p).err(), Some(EBUSY));
        drop(d);
        // Readers share; they exclude a writer.
        let a = FileDisk::open_read_only(&p).unwrap();
        let b = FileDisk::open_read_only(&p).unwrap();
        assert_eq!(FileDisk::open_existing(&p).err(), Some(EBUSY));
        drop((a, b));
        drop(FileDisk::open_existing(&p).unwrap());
        std::fs::remove_file(&p).unwrap();
    }

    /// `FileDisk::open` on a block device must not resize it.
    /// It accepts the whole device or a prefix (a single volume may be
    /// smaller than its device), zeroes the device's last tail blocks for a
    /// prefix, and refuses more blocks than the device has. Needs a
    /// writable block device the test may overwrite, for example a loop
    /// device; set `NXFS_TEST_BLOCKDEV=/dev/loopN` (root). Skipped (passes)
    /// when unset.
    #[test]
    fn open_block_device_keeps_size_and_clears_the_tail() {
        let Ok(dev) = std::env::var("NXFS_TEST_BLOCKDEV") else {
            return;
        };
        let size = std::fs::File::open(&dev)
            .unwrap()
            .seek(SeekFrom::End(0))
            .unwrap();
        assert_eq!(size % BLOCK_SIZE as u64, 0);
        let blocks = size / BLOCK_SIZE as u64;
        let tail = crate::engine::format::TAIL_BLOCKS;
        assert!(blocks > 2 * tail + 2, "test device too small");
        assert_eq!(FileDisk::open(&dev, blocks + 1).err(), Some(EINVAL));
        // Whole device: writes reach the last block.
        let mut d = FileDisk::open(&dev, blocks).unwrap();
        assert_eq!(d.blocks, blocks);
        let ones = [0xa5u8; BLOCK_SIZE];
        for b in blocks - tail..blocks {
            d.write_block(b, &ones).unwrap();
        }
        let mut buf = [0u8; BLOCK_SIZE];
        d.read_block(blocks - 1, &mut buf).unwrap();
        assert_eq!(buf, ones);
        assert_eq!(d.resize(blocks + 1).err(), Some(EINVAL));
        drop(d);
        // A prefix: the device's last tail blocks are zeroed.
        let half = blocks / 2;
        let d = FileDisk::open(&dev, half).unwrap();
        assert_eq!(d.blocks, half);
        drop(d);
        let f = std::fs::File::open(&dev).unwrap();
        for b in blocks - tail..blocks {
            f.read_exact_at(&mut buf, b * BLOCK_SIZE as u64).unwrap();
            assert!(buf.iter().all(|&x| x == 0), "device block {b} not cleared");
        }
        let after = std::fs::File::open(&dev)
            .unwrap()
            .seek(SeekFrom::End(0))
            .unwrap();
        assert_eq!(after, size);
    }
}

#[cfg(test)]
mod crc_tests {
    use super::*;

    /// The original byte-at-a-time update, as the reference.
    fn bytewise(mut crc: u32, data: &[u8]) -> u32 {
        let t = crc32c_table();
        for &b in data {
            crc = t[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
        }
        crc
    }

    fn data(n: usize) -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn crc32c_known_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
    }

    #[test]
    fn every_crc32c_path_matches_the_bytewise_reference() {
        let buf = data(9000);
        for start in 0..9 {
            for len in (0..80).chain([4095, 4096, 4097, 8191]) {
                let d = &buf[start..start + len];
                for seed in [0u32, !0, 0x1234_5678] {
                    let want = bytewise(seed, d);
                    assert_eq!(crc32c_sw(seed, d), want, "sw start {start} len {len}");
                    assert_eq!(
                        crc32c_update(seed, d),
                        want,
                        "dispatch start {start} len {len}"
                    );
                    #[cfg(target_arch = "x86_64")]
                    if std::is_x86_feature_detected!("sse4.2") {
                        // SAFETY: the CPU reported SSE4.2.
                        assert_eq!(unsafe { crc32c_sse42(seed, d) }, want);
                    }
                }
            }
        }
        // Updating in pieces gives the same value as one update.
        let (a, b) = buf.split_at(1234);
        assert_eq!(
            crc32c_update(crc32c_update(!0, a), b),
            crc32c_update(!0, &buf)
        );
    }
}
