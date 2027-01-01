// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicBool, Ordering};

use nxfs::engine::format::MAX_NAME;
use nxfs::engine::fs::{
    AtimeMode, Class, Cost, Discards, Durability, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE,
    FALLOC_ZERO_RANGE, INODE_APPEND, INODE_COMPRESS, INODE_IMMUTABLE, InodeItem, MAX_INLINE,
    MountOptions, Piece, RENAME_EXCHANGE, RENAME_NOREPLACE, RENAME_WHITEOUT, S_IFDIR, S_IFMT,
    S_IFREG, SetAttr, XATTR_VALUE_MAX,
};
use nxfs::engine::fsck::{CheckOptions, format_report};
use nxfs::engine::fsck_online::OnlineCheckCursor;
use nxfs::engine::send::{SendCursor, SendOptions};
use nxfs::{BlockDevice, InodeRef, NxfsError, Volume};

const _: () = assert!(INODE_COMPRESS == 1 << 4 && INODE_IMMUTABLE == 1 && INODE_APPEND == 2);

const EIO: i32 = 5;
const E2BIG: i32 = 7;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;
const EROFS: i32 = 30;
const ERANGE: i32 = 34;
const EOPNOTSUPP: i32 = 95;
const ECANCELED: i32 = 125;
const ENOKEY: i32 = 126;

const ACL_ACCESS: &[u8] = b"system.posix_acl_access";
const ACL_DEFAULT: &[u8] = b"system.posix_acl_default";
const SECURITY_PREFIX: &[u8] = b"security.";
const MAX_NEXT_XATTRS: usize = 16;

/// Default dirty-node threshold for batched RW kernel mounts (matches FUSE).
const DEFAULT_MAX_DIRTY_NODES: usize = 2048;

pub const NXFS_K_MNT_RDONLY: u32 = 1 << 0;
pub const NXFS_K_MNT_SYNC: u32 = 1 << 1;
pub const NXFS_K_MNT_DEFER_RECLAIM: u32 = 1 << 2;
pub const NXFS_K_MNT_NOATIME: u32 = 1 << 3;
pub const NXFS_K_MNT_STRICTATIME: u32 = 1 << 4;
pub const NXFS_K_MNT_NODIRATIME: u32 = 1 << 5;
pub const NXFS_K_MNT_DISCARD: u32 = 1 << 6;
pub const NXFS_K_MNT_COMPRESS: u32 = 1 << 7;
const NXFS_K_MNT_ALL: u32 = NXFS_K_MNT_RDONLY
    | NXFS_K_MNT_SYNC
    | NXFS_K_MNT_DEFER_RECLAIM
    | NXFS_K_MNT_NOATIME
    | NXFS_K_MNT_STRICTATIME
    | NXFS_K_MNT_NODIRATIME
    | NXFS_K_MNT_DISCARD
    | NXFS_K_MNT_COMPRESS;

pub const NXFS_K_ATTR_MODE: u32 = 1 << 0;
pub const NXFS_K_ATTR_UID: u32 = 1 << 1;
pub const NXFS_K_ATTR_GID: u32 = 1 << 2;
pub const NXFS_K_ATTR_SIZE: u32 = 1 << 3;
pub const NXFS_K_ATTR_ATIME: u32 = 1 << 4;
pub const NXFS_K_ATTR_MTIME: u32 = 1 << 5;
pub const NXFS_K_ATTR_CTIME: u32 = 1 << 6;
/// The shim accepted this change earlier (file times): it may use the space
/// that ordinary changes have to leave (`Class::Giving`). Not with `NXFS_K_ATTR_SIZE`.
pub const NXFS_K_ATTR_PROMISED: u32 = 1 << 7;
/// What `nxfs_k_write` may set along with the data.
const NXFS_K_ATTR_TIMES: u32 = NXFS_K_ATTR_ATIME | NXFS_K_ATTR_MTIME | NXFS_K_ATTR_CTIME;
const NXFS_K_ATTR_ALL: u32 = NXFS_K_ATTR_MODE
    | NXFS_K_ATTR_UID
    | NXFS_K_ATTR_GID
    | NXFS_K_ATTR_SIZE
    | NXFS_K_ATTR_ATIME
    | NXFS_K_ATTR_MTIME
    | NXFS_K_ATTR_CTIME
    | NXFS_K_ATTR_PROMISED;

/// `nxfs_k_write`: the space was promised when the page became dirty.
pub const NXFS_K_WRITE_PROMISED: u32 = 1 << 0;

/// Mode flags for `nxfs_k_fallocate` (match Linux `FALLOC_FL_*` and engine).
pub const NXFS_K_FALLOC_KEEP_SIZE: u32 = 0x01;
pub const NXFS_K_FALLOC_PUNCH_HOLE: u32 = 0x02;
pub const NXFS_K_FALLOC_ZERO_RANGE: u32 = 0x10;

/// Maximum bytes handled by one `nxfs_k_fallocate` or `nxfs_k_clone_range` call,
/// without the hole at the start that `nxfs_k_unmapped` counts.
pub const NXFS_K_RANGE_MAX: u64 = 16 * 1024 * 1024;

const _: () = assert!(NXFS_K_FALLOC_KEEP_SIZE == FALLOC_KEEP_SIZE);
const _: () = assert!(NXFS_K_FALLOC_PUNCH_HOLE == FALLOC_PUNCH_HOLE);
const _: () = assert!(NXFS_K_FALLOC_ZERO_RANGE == FALLOC_ZERO_RANGE);

pub const NXFS_K_RENAME_NOREPLACE: u32 = 1 << 0;
pub const NXFS_K_RENAME_EXCHANGE: u32 = 1 << 1;
pub const NXFS_K_RENAME_WHITEOUT: u32 = 1 << 2;

const _: () = assert!(NXFS_K_RENAME_NOREPLACE == RENAME_NOREPLACE);
const _: () = assert!(NXFS_K_RENAME_EXCHANGE == RENAME_EXCHANGE);
const _: () = assert!(NXFS_K_RENAME_WHITEOUT == RENAME_WHITEOUT);

/// Bound per-mount B-tree node cache in kernel space so a mounted volume
/// cannot pin tens of MiB of non-reclaimable slab memory under low RAM. The
/// shim asks for more on a machine that has it (`NxfsKMountOpts::cache_mib`).
const KERNEL_CACHE_LIMIT: usize = 512;
const KERNEL_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Where the shim has set `NXFS_RECLAIM_CALLS_ROOMY` calls (81,920 blocks)
/// aside, one reclaim transaction takes this many items, and ends early when
/// it may need so many blocks. The rest is for the item that goes over it.
const RECLAIM_ITEMS_ROOMY: usize = 2048;
const RECLAIM_BLOCKS_ROOMY: usize = 48 * 1024;

unsafe extern "C" {
    unsafe fn nxfs_c_read_block(dev: *mut c_void, block: u64, buf: *mut u8) -> i32;
    unsafe fn nxfs_c_read_blocks(dev: *mut c_void, start: u64, count: usize, buf: *mut u8) -> i32;
    unsafe fn nxfs_c_read_early(dev: *mut c_void, block: u64);
    unsafe fn nxfs_c_write_block(dev: *mut c_void, block: u64, buf: *const u8, flags: u32) -> i32;
    unsafe fn nxfs_c_write_blocks(
        dev: *mut c_void,
        start: u64,
        count: usize,
        buf: *const u8,
        flags: u32,
    ) -> i32;
    unsafe fn nxfs_c_flush(dev: *mut c_void) -> i32;
    unsafe fn nxfs_c_discard(dev: *mut c_void, start: u64, count: u64) -> i32;
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_enter_ctx(changing: u32) -> *mut c_void;
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_leave_ctx(prev: *mut c_void);
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_alloc(size: usize, align: usize) -> *mut u8;
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_free(ptr: *mut u8, size: usize, align: usize);
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_try(
        dev: *mut c_void,
        f: unsafe extern "C" fn(*mut c_void),
        data: *mut c_void,
    ) -> bool;
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_try_direct(f: unsafe extern "C" fn(*mut c_void), data: *mut c_void) -> bool;
    #[cfg(all(not(test), target_os = "none"))]
    unsafe fn nxfs_c_panic(file: *const u8, len: usize, line: u32);
}

/// Upper bound on a single `__GFP_NOFAIL` allocation inside a changing core
/// call (mirrors `NXFS_NOFAIL_MAX_ALLOC` in `nxfs_kmod.h`).
#[cfg(test)]
const NXFS_NOFAIL_MAX_ALLOC: usize = 4 * 1024 * 1024;

#[cfg(not(all(not(test), target_os = "none")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum AllocCtx {
    None = 0,
    ReadOnly = 1,
    Changing = 2,
}

#[cfg(not(all(not(test), target_os = "none")))]
impl AllocCtx {
    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ReadOnly,
            2 => Self::Changing,
            _ => Self::None,
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static CURRENT_CTX: core::cell::Cell<u8> = const { core::cell::Cell::new(0) };
}

#[cfg(test)]
#[inline(always)]
fn current_alloc_ctx() -> AllocCtx {
    AllocCtx::from_u8(CURRENT_CTX.get())
}

#[cfg(test)]
#[inline(always)]
fn swap_alloc_ctx(next: AllocCtx) -> AllocCtx {
    AllocCtx::from_u8(CURRENT_CTX.replace(next as u8))
}

#[cfg(all(not(test), not(target_os = "none")))]
static CURRENT_CTX: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

#[cfg(all(not(test), not(target_os = "none")))]
#[inline(always)]
fn current_alloc_ctx() -> AllocCtx {
    AllocCtx::from_u8(CURRENT_CTX.load(core::sync::atomic::Ordering::Relaxed))
}

#[cfg(all(not(test), not(target_os = "none")))]
#[inline(always)]
fn swap_alloc_ctx(next: AllocCtx) -> AllocCtx {
    AllocCtx::from_u8(CURRENT_CTX.swap(next as u8, core::sync::atomic::Ordering::Relaxed))
}

#[cfg(not(all(not(test), target_os = "none")))]
struct AllocCtxGuard {
    prev: AllocCtx,
}

#[cfg(not(all(not(test), target_os = "none")))]
impl AllocCtxGuard {
    #[inline]
    fn read_only() -> Self {
        Self {
            prev: swap_alloc_ctx(AllocCtx::ReadOnly),
        }
    }

    #[inline]
    fn try_changing() -> Result<Self, i32> {
        if cfg!(debug_assertions) && current_alloc_ctx() == AllocCtx::ReadOnly {
            return Err(-EINVAL);
        }
        Ok(Self {
            prev: swap_alloc_ctx(AllocCtx::Changing),
        })
    }
}

#[cfg(not(all(not(test), target_os = "none")))]
impl Drop for AllocCtxGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = swap_alloc_ctx(self.prev);
    }
}

#[cfg(all(not(test), target_os = "none"))]
struct AllocCtxGuard {
    prev_c: *mut c_void,
}

#[cfg(all(not(test), target_os = "none"))]
impl AllocCtxGuard {
    #[inline]
    fn read_only() -> Self {
        // SAFETY: `nxfs_c_enter_ctx` sets `current->journal_info` for this
        // core call and returns the prior pointer to restore on exit.
        let prev_c = unsafe { nxfs_c_enter_ctx(0) };
        Self { prev_c }
    }

    #[inline]
    fn try_changing() -> Result<Self, i32> {
        // SAFETY: `nxfs_c_enter_ctx` sets `current->journal_info` for this
        // core call and returns the prior pointer to restore on exit.
        let prev_c = unsafe { nxfs_c_enter_ctx(1) };
        Ok(Self { prev_c })
    }
}

#[cfg(all(not(test), target_os = "none"))]
impl Drop for AllocCtxGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: restores the exact `current->journal_info` saved at entry.
        unsafe { nxfs_c_leave_ctx(self.prev_c) };
    }
}

#[inline]
fn check_changing_ctx() -> Result<(), i32> {
    #[cfg(not(all(not(test), target_os = "none")))]
    if cfg!(debug_assertions) && current_alloc_ctx() != AllocCtx::Changing {
        return Err(EINVAL);
    }
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKAttr {
    pub ino: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blocks: u64,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    pub btime_sec: i64,
    pub btime_nsec: u32,
    pub rdev: u64,
    pub flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKStatfs {
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub available_blocks: u64,
    pub generation: u64,
    /// Behind the last block that files can use.
    pub end_block: u64,
    pub block_size: u32,
}

/// A subvolume: by its name (not empty) or by its number, with neither the default one.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKSubvol {
    pub name: *const u8,
    pub name_len: usize,
    pub id: u64,
}

/// `struct nxfs_k_subvol_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NxfsKSubvolInfo {
    pub id: u64,
    pub parent: u64,
    pub created_sec: i64,
    pub created_nsec: u32,
    pub flags: u32,
    pub name_len: u32,
    pub reserved: u32,
    pub name: [u8; 256],
}

const SUBVOL_INFO_READ_ONLY: u32 = 1 << 0;
const SUBVOL_INFO_ENCRYPTED: u32 = 1 << 1;
const SUBVOL_INFO_BASIC: u32 = 1 << 2;
const SUBVOL_INFO_DELETING: u32 = 1 << 3;
const SUBVOL_INFO_DAMAGED: u32 = 1 << 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKMountOpts {
    pub flags: u32,
    pub max_dirty_nodes: u32,
    pub now_sec: i64,
    pub now_nsec: u32,
    /// Memory for clean tree nodes in MiB; 0: `KERNEL_CACHE_BYTES`. Read at
    /// mount, not at remount.
    pub cache_mib: u32,
    /// What to mount; null: the default subvolume. Not read at remount.
    pub subvol: *const NxfsKSubvol,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKSetAttr {
    pub valid: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NxfsKXattr {
    pub name: *const u8,
    pub name_len: usize,
    pub value: *const u8,
    pub value_len: usize,
}

const _: () = assert!(core::mem::size_of::<NxfsKAttr>() == 120);
const _: () = assert!(core::mem::size_of::<NxfsKMountOpts>() == 32);
const _: () = assert!(core::mem::size_of::<NxfsKSubvol>() == 24);
const _: () = assert!(core::mem::size_of::<NxfsKSubvolInfo>() == 296);
const _: () = assert!(core::mem::size_of::<NxfsKSetAttr>() == 72);
const _: () = assert!(core::mem::size_of::<NxfsKRun>() == 32);
const _: () = assert!(core::mem::size_of::<Piece>() == 16);
const _: () = assert!(core::mem::size_of::<NxfsKXattr>() == 4 * core::mem::size_of::<usize>());

pub type NxfsKDirCb = Option<
    unsafe extern "C" fn(
        ctx: *mut c_void,
        ino: u64,
        name: *const u8,
        name_len: usize,
        file_type: u8,
        next: u64,
    ) -> i32,
>;

#[derive(Clone, Copy)]
struct KernelDevice {
    dev: *mut c_void,
    nblocks: u64,
    /// Keeps every mount read-only until RW mount support is enabled; no
    /// exported entry point sets this to `true` yet.
    writable: bool,
}

fn c_status(rc: i32) -> Result<(), i32> {
    if rc == 0 {
        Ok(())
    } else {
        Err(if rc < 0 { rc.saturating_neg() } else { rc })
    }
}

impl BlockDevice for KernelDevice {
    fn read_block(&self, block: u64, buf: &mut [u8; nxfs::BLOCK_SIZE]) -> Result<(), i32> {
        // SAFETY: the C shim owns `dev` for the lifetime of the mounted
        // `NxfsK`, and supplies one 4 KiB destination block.
        let rc = unsafe { nxfs_c_read_block(self.dev, block, buf.as_mut_ptr()) };
        c_status(rc)
    }

    fn read_blocks(&self, start: u64, buf: &mut [u8]) -> Result<(), i32> {
        if !buf.len().is_multiple_of(nxfs::BLOCK_SIZE) {
            return Err(EINVAL);
        }
        let count = buf.len() / nxfs::BLOCK_SIZE;
        if count == 0 {
            return Ok(());
        }
        // SAFETY: the C shim owns `dev` and `buf` is one writable byte slice
        // for `count` complete 4 KiB blocks.
        let rc = unsafe { nxfs_c_read_blocks(self.dev, start, count, buf.as_mut_ptr()) };
        c_status(rc)
    }

    fn reads_early(&self) -> bool {
        true
    }

    fn read_early(&self, block: u64) {
        // SAFETY: the C shim owns `dev` for the lifetime of the mounted
        // `NxfsK`.
        unsafe { nxfs_c_read_early(self.dev, block) }
    }

    fn write_block(&mut self, block: u64, buf: &[u8; nxfs::BLOCK_SIZE]) -> Result<(), i32> {
        if !self.writable {
            return Err(EROFS);
        }
        check_changing_ctx()?;
        // SAFETY: the C shim owns `dev` for the lifetime of the mounted
        // `NxfsK`, and `buf` supplies one readable 4 KiB source block.
        let rc = unsafe { nxfs_c_write_block(self.dev, block, buf.as_ptr(), 0) };
        c_status(rc)
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), i32> {
        if !self.writable {
            return Err(EROFS);
        }
        check_changing_ctx()?;
        if !buf.len().is_multiple_of(nxfs::BLOCK_SIZE) {
            return Err(EINVAL);
        }
        let count = buf.len() / nxfs::BLOCK_SIZE;
        if count == 0 {
            return Ok(());
        }
        // SAFETY: the C shim owns `dev` and `buf` is one readable byte slice
        // for `count` complete 4 KiB blocks.
        let rc = unsafe { nxfs_c_write_blocks(self.dev, start, count, buf.as_ptr(), 0) };
        c_status(rc)
    }

    fn total_blocks(&self) -> u64 {
        self.nblocks
    }

    fn flush(&mut self) -> Result<(), i32> {
        if !self.writable {
            return Err(EROFS);
        }
        check_changing_ctx()?;
        // SAFETY: the C shim owns `dev` for the lifetime of the mounted `NxfsK`.
        let rc = unsafe { nxfs_c_flush(self.dev) };
        c_status(rc)
    }

    fn discard(&mut self, start: u64, count: u64) -> Result<(), i32> {
        if !self.writable {
            return Err(EROFS);
        }
        check_changing_ctx()?;
        if count == 0 {
            return Ok(());
        }
        // SAFETY: the C shim owns `dev` for the lifetime of the mounted `NxfsK`.
        let rc = unsafe { nxfs_c_discard(self.dev, start, count) };
        c_status(rc)
    }
}

type NextXattrs = Vec<(Vec<u8>, Vec<u8>)>;

#[repr(C)]
pub struct NxfsK {
    volume: Volume<KernelDevice>,
    root: InodeRef,
    /// See `nxfs_k_next_acls`.
    next_acls: NextAcls,
    /// See `nxfs_k_next_xattrs`.
    next_xattrs: NextXattrs,
    /// A call has panicked: what it was changing may be half done, so no later call
    /// looks at it, and its memory is never given back.
    dead: AtomicBool,
    /// The mount of the shim.
    dev: *mut c_void,
}

/// ACLs that the next change stores, in the same transaction: a file is never there
/// without them. Empty: the attribute is removed.
#[derive(Default)]
struct NextAcls {
    access: Option<Vec<u8>>,
    default: Option<Vec<u8>>,
}

impl NextAcls {
    /// Do `f`, which costs `cost`, and store the ACLs and the first security
    /// attributes for the inode that it returns, all in one transaction.
    /// `in_place`: `f` only changes an inode, so on a full volume ACLs that are not
    /// longer than the old ones can still be stored.
    fn with<T>(
        self,
        xattrs: NextXattrs,
        volume: &mut Volume<KernelDevice>,
        cost: Cost,
        in_place: bool,
        mut f: impl FnMut(&mut Volume<KernelDevice>) -> Result<(InodeRef, T), NxfsError>,
    ) -> Result<(InodeRef, T), NxfsError> {
        let all = [
            (ACL_ACCESS, self.access.as_deref()),
            (ACL_DEFAULT, self.default.as_deref()),
        ];
        let acl_lens = all.iter().filter_map(|a| a.1).map(<[u8]>::len);
        let xattr_lens = xattrs.iter().map(|(_, v)| v.len());
        let Some(more) = acl_lens
            .chain(xattr_lens)
            .map(Cost::attribute)
            .reduce(|a, b| a + b)
        else {
            return f(volume);
        };
        // (Not as the result of the transaction, which would copy it several times: all of
        // that is on the stack.)
        let mut result = None;
        let mut change = |v: &mut Volume<KernelDevice>| {
            let done = result.insert(f(v)?);
            for (name, value) in all {
                match value {
                    None => {}
                    Some([]) => match v.remove_xattr(done.0, name) {
                        Ok(()) | Err(NxfsError::NoData) => {}
                        Err(e) => return Err(e),
                    },
                    Some(value) => v.set_xattr(done.0, name, value, 0)?,
                }
            }
            for (name, value) in &xattrs {
                v.set_xattr(done.0, name, value, 0)?;
            }
            Ok(())
        };
        match volume.grouped(Class::Adding, cost + more, &mut change) {
            Err(NxfsError::NoSpace) if in_place => {
                volume.grouped(Class::Freeing, Cost::items(3, 0), &mut change)?;
            }
            r => r?,
        }
        result.ok_or(NxfsError::Invalid)
    }
}

impl NxfsK {
    fn new(dev: *mut c_void, volume: Volume<KernelDevice>, root: InodeRef) -> Self {
        Self {
            volume,
            root,
            next_acls: NextAcls::default(),
            next_xattrs: Vec::new(),
            dead: AtomicBool::new(false),
            dev,
        }
    }
}

/// Whether a call on `fs` has panicked.
fn is_dead(fs: *mut NxfsK) -> bool {
    // SAFETY: the handle is null or valid (every entry requires that), and is not freed
    // after a panic. Only the flag is looked at, through no reference to the rest.
    !fs.is_null() && unsafe { (*ptr::addr_of!((*fs).dead)).load(Ordering::Relaxed) }
}

/// Runs the body of an entry point. If it panics, the call returns `dead`, and so does
/// every later one on this handle: the mount has failed, the machine goes on.
///
/// Every entry point takes this way, because nothing else stands between a panic and
/// the task that holds the lock of the mount.
fn guarded<R>(fs: *mut NxfsK, dead: R, f: impl FnOnce() -> R) -> R {
    if is_dead(fs) {
        return dead;
    }
    match catch(dev_of(fs), f) {
        Some(r) => r,
        None => {
            if !fs.is_null() {
                // SAFETY: as in `is_dead`.
                unsafe { (*ptr::addr_of!((*fs).dead)).store(true, Ordering::Relaxed) };
            }
            dead
        }
    }
}

/// The same for the calls that make the handle.
fn guarded_first(dev: *mut c_void, f: impl FnOnce() -> i32) -> i32 {
    catch(dev, f).unwrap_or(-EIO)
}

/// The mount of the shim that `fs` belongs to.
fn dev_of(fs: *mut NxfsK) -> *mut c_void {
    if fs.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: as in `is_dead`; the field never changes.
    unsafe { *ptr::addr_of!((*fs).dev) }
}

/// Like [`guarded`], but always runs on the caller's stack without offloading
/// to a workqueue (for shrinker and cache-count calls).
fn guarded_direct<R>(fs: *mut NxfsK, dead: R, f: impl FnOnce() -> R) -> R {
    if is_dead(fs) {
        return dead;
    }
    match catch_direct(f) {
        Some(r) => r,
        None => {
            if !fs.is_null() {
                // SAFETY: as in `is_dead`.
                unsafe { (*ptr::addr_of!((*fs).dead)).store(true, Ordering::Relaxed) };
            }
            dead
        }
    }
}

/// The same for the calls that free the handle. A dead one is not freed: its parts may
/// not fit together any more. If they panic, there is no handle left to mark.
fn guarded_last<R>(fs: *mut NxfsK, dead: R, f: impl FnOnce() -> R) -> R {
    if is_dead(fs) {
        return dead;
    }
    catch(dev_of(fs), f).unwrap_or(dead)
}

/// `f`, or `None` if it has panicked.
#[cfg(any(test, not(target_os = "none")))]
fn catch<R>(_dev: *mut c_void, f: impl FnOnce() -> R) -> Option<R> {
    #[cfg(test)]
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok()
    }
    #[cfg(not(test))]
    {
        Some(f())
    }
}

#[cfg(any(test, not(target_os = "none")))]
fn catch_direct<R>(f: impl FnOnce() -> R) -> Option<R> {
    catch(ptr::null_mut(), f)
}

/// `f`, or `None` if it has panicked.
///
/// There is no unwinding in the kernel. `nxfs_c_try` keeps the place of its stack, and
/// `nxfs_c_panic` goes back there. The frames between them are given up without running
/// any destructor: what they held is lost memory, and nothing uses it again (`dead`).
/// Nothing else is held there: a panic comes from Rust code or from `nxfs_c_alloc`, and
/// every other function of the shim has ended its work when it returns.
#[cfg(all(not(test), target_os = "none"))]
fn catch<R>(dev: *mut c_void, f: impl FnOnce() -> R) -> Option<R> {
    struct Call<F, R> {
        f: Option<F>,
        out: Option<R>,
    }
    unsafe extern "C" fn run<F: FnOnce() -> R, R>(call: *mut c_void) {
        // SAFETY: `catch` passes its own `Call`, which nothing else uses meanwhile.
        let call = unsafe { &mut *call.cast::<Call<F, R>>() };
        if let Some(f) = call.f.take() {
            call.out = Some(f());
        }
    }
    let mut call = Call {
        f: Some(f),
        out: None,
    };
    // SAFETY: `run` gets the pointer that it expects, and `call` lives until it is back.
    let panicked = unsafe { nxfs_c_try(dev, run_of(&call), ptr::from_mut(&mut call).cast()) };
    fn run_of<F: FnOnce() -> R, R>(_: &Call<F, R>) -> unsafe extern "C" fn(*mut c_void) {
        run::<F, R>
    }
    if panicked { None } else { call.out }
}

/// Like [`catch`], but uses `nxfs_c_try_direct` so it never queues to a
/// workqueue (safe from reclaim/shrinker context).
#[cfg(all(not(test), target_os = "none"))]
fn catch_direct<R>(f: impl FnOnce() -> R) -> Option<R> {
    struct Call<F, R> {
        f: Option<F>,
        out: Option<R>,
    }
    unsafe extern "C" fn run<F: FnOnce() -> R, R>(call: *mut c_void) {
        // SAFETY: `catch_direct` passes its own `Call`, which nothing else uses meanwhile.
        let call = unsafe { &mut *call.cast::<Call<F, R>>() };
        if let Some(f) = call.f.take() {
            call.out = Some(f());
        }
    }
    let mut call = Call {
        f: Some(f),
        out: None,
    };
    // SAFETY: `run` gets the pointer that it expects, and `call` lives until it is back.
    let panicked = unsafe { nxfs_c_try_direct(run_of(&call), ptr::from_mut(&mut call).cast()) };
    fn run_of<F: FnOnce() -> R, R>(_: &Call<F, R>) -> unsafe extern "C" fn(*mut c_void) {
        run::<F, R>
    }
    if panicked { None } else { call.out }
}

fn linux_errno(err: NxfsError) -> i32 {
    -match err {
        NxfsError::NotFound => 2,
        NxfsError::Exist => 17,
        NxfsError::NotDir => 20,
        NxfsError::IsDir => 21,
        NxfsError::NotEmp => 39,
        NxfsError::NoSpace => 28,
        NxfsError::Invalid => EINVAL,
        NxfsError::NotSupported => 95,
        NxfsError::Io => 5,
        // EUCLEAN, the kernel's EFSCORRUPTED (ext4, XFS).
        NxfsError::Corrupted => 117,
        NxfsError::TooManyLinks => 31,
        NxfsError::PermissionDenied => 1,
        NxfsError::FileTooLarge => 27,
        NxfsError::Stale => 116,
        NxfsError::ReadOnly => EROFS,
        NxfsError::NoData => 61,
        NxfsError::ArgTooBig => 7,
        NxfsError::NoSuchOffset => 6,
        NxfsError::NameTooLong => 36,
        NxfsError::NoMem => ENOMEM,
        NxfsError::BadKey => 129,
        NxfsError::Locked => ENOKEY,
        NxfsError::GenerationLimit => 75,
        // A variant added later (the enum is non-exhaustive): its own
        // errno, which follows Linux numbering.
        _ => err.errno(),
    }
}

fn try_box_nxfs_k(val: NxfsK) -> Result<*mut NxfsK, i32> {
    let layout = core::alloc::Layout::new::<NxfsK>();
    // SAFETY: `NxfsK` has non-zero size (`Volume` + `InodeRef`).
    let ptr = unsafe { alloc::alloc::alloc(layout) }.cast::<NxfsK>();
    if ptr.is_null() {
        return Err(-ENOMEM);
    }
    // SAFETY: `ptr` is non-null, aligned for `NxfsK`, and came from the global
    // allocator with `Layout::new::<NxfsK>()`, matching `Box::from_raw` in
    // `nxfs_k_umount`.
    unsafe {
        ptr.write(val);
    }
    Ok(ptr)
}

fn checked_mut<'a, T>(ptr: *mut T) -> Result<&'a mut T, i32> {
    if ptr.is_null() {
        Err(-EINVAL)
    } else {
        // SAFETY: callers provide mutable pointers valid for the duration of
        // the C call, and the C shim serializes access with its mutex.
        Ok(unsafe { &mut *ptr })
    }
}

fn checked_ref<'a, T>(ptr: *const T) -> Result<&'a T, i32> {
    if ptr.is_null() {
        Err(-EINVAL)
    } else {
        // SAFETY: callers provide readable pointers valid for the duration of
        // the C call.
        Ok(unsafe { &*ptr })
    }
}

fn checked_bytes<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], i32> {
    if ptr.is_null() || len > isize::MAX as usize {
        Err(-EINVAL)
    } else {
        // SAFETY: callers provide a valid `len`-byte C slice for the call.
        Ok(unsafe { slice::from_raw_parts(ptr, len) })
    }
}

struct ParsedMountOpts {
    read_only: bool,
    defer_reclaim: bool,
    atime: AtimeMode,
    no_dir_atime: bool,
    discards: Discards,
    compress: bool,
    durability: Durability,
    now: (u64, u32),
}

fn parse_mount_opts(opts: &NxfsKMountOpts) -> Result<ParsedMountOpts, i32> {
    if opts.flags & !NXFS_K_MNT_ALL != 0 {
        return Err(-EINVAL);
    }
    if opts.flags & NXFS_K_MNT_NOATIME != 0 && opts.flags & NXFS_K_MNT_STRICTATIME != 0 {
        return Err(-EINVAL);
    }
    if opts.now_nsec >= 1_000_000_000 {
        return Err(-EINVAL);
    }
    let read_only = opts.flags & NXFS_K_MNT_RDONLY != 0;
    let defer_reclaim = !read_only || opts.flags & NXFS_K_MNT_DEFER_RECLAIM != 0;
    let atime = if opts.flags & NXFS_K_MNT_STRICTATIME != 0 {
        AtimeMode::StrictAtime
    } else {
        AtimeMode::NoAtime
    };
    let no_dir_atime = opts.flags & NXFS_K_MNT_NODIRATIME != 0;
    let discards = match opts.flags & (NXFS_K_MNT_DISCARD | NXFS_K_MNT_SYNC) {
        // By `nxfs_k_discard_some`, after a commit.
        NXFS_K_MNT_DISCARD => Discards::OnRequest,
        // (There, every call commits, and nothing runs after it.)
        f if f & NXFS_K_MNT_DISCARD != 0 => Discards::InCommit,
        _ => Discards::Never,
    };
    let durability = if opts.flags & NXFS_K_MNT_SYNC != 0 {
        Durability::PerCall
    } else {
        let max_dirty_nodes = if opts.max_dirty_nodes == 0 {
            DEFAULT_MAX_DIRTY_NODES
        } else {
            opts.max_dirty_nodes as usize
        };
        Durability::Batched { max_dirty_nodes }
    };
    Ok(ParsedMountOpts {
        read_only,
        defer_reclaim,
        atime,
        no_dir_atime,
        discards,
        compress: opts.flags & NXFS_K_MNT_COMPRESS != 0,
        durability,
        now: (opts.now_sec as u64, opts.now_nsec),
    })
}

/// Allocations and frees in one batch (`Volume::batch_events`). An allocation
/// takes 56 bytes in a list that doubles as it grows and may not fail to: 32768
/// of them are 1.8 MiB, and the largest call and the commit itself add less
/// than as many again. That stays within `NXFS_NOFAIL_MAX_ALLOC`.
const MAX_BATCH_EVENTS: usize = 16_384;

fn prepare_mutation(fs: &mut NxfsK, sec: i64, nsec: u32) -> Result<(), i32> {
    fs.volume.set_now((sec as u64, nsec)).map_err(linux_errno)?;
    if fs.volume.is_aborted() {
        return Err(-EIO);
    }
    if fs.volume.is_read_only() {
        return Err(-EROFS);
    }
    if fs.volume.batch_events() >= MAX_BATCH_EVENTS {
        fs.volume.commit_batch().map_err(linux_errno)?;
    }
    Ok(())
}

fn set_attr(req: &NxfsKSetAttr) -> SetAttr {
    let has = |bit: u32| req.valid & bit != 0;
    SetAttr {
        mode: has(NXFS_K_ATTR_MODE).then_some(req.mode),
        uid: has(NXFS_K_ATTR_UID).then_some(req.uid),
        gid: has(NXFS_K_ATTR_GID).then_some(req.gid),
        atime: has(NXFS_K_ATTR_ATIME).then_some((req.atime_sec as u64, req.atime_nsec)),
        mtime: has(NXFS_K_ATTR_MTIME).then_some((req.mtime_sec as u64, req.mtime_nsec)),
        ctime: has(NXFS_K_ATTR_CTIME).then_some((req.ctime_sec as u64, req.ctime_nsec)),
    }
}

fn attr(ino: u64, item: &InodeItem) -> NxfsKAttr {
    let mut blocks = item.blocks.saturating_mul(8);
    // Match FUSE (`Nxfs::attr` in `src/main.rs`): a non-empty regular file
    // with 0 block extents (e.g. inline data) reports 1 512-byte sector so
    // tools such as `tar -S` do not treat it as an all-hole sparse file.
    if blocks == 0 && (item.mode & S_IFMT) == S_IFREG && item.size > 0 {
        blocks = 1;
    }
    NxfsKAttr {
        ino,
        mode: item.mode,
        nlink: item.nlink,
        uid: item.uid,
        gid: item.gid,
        size: item.size,
        blocks,
        atime_sec: item.atime.0 as i64,
        atime_nsec: item.atime.1,
        mtime_sec: item.mtime.0 as i64,
        mtime_nsec: item.mtime.1,
        ctime_sec: item.ctime.0 as i64,
        ctime_nsec: item.ctime.1,
        btime_sec: item.crtime.0 as i64,
        btime_nsec: item.crtime.1,
        rdev: item.rdev,
        flags: item.flags,
    }
}

/// The root directory. The engine also mounts a volume whose default subvolume cannot be
/// opened; here nothing else can be chosen, so this fails with the reason.
fn root_of(volume: &mut Volume<KernelDevice>) -> nxfs::Result<InodeRef> {
    if !volume.is_any_selected() {
        let id = volume.default_subvol()?;
        volume.select_subvol(id)?;
    }
    volume.root()
}

/// The number of the subvolume that `which` stands for.
fn number_of(volume: &mut Volume<KernelDevice>, which: *const NxfsKSubvol) -> Result<u64, i32> {
    let which = if which.is_null() {
        &NxfsKSubvol::default()
    } else {
        checked_ref(which)?
    };
    match (which.name.is_null(), which.id) {
        (true, 0) => volume.default_subvol().map_err(linux_errno),
        (true, id) => Ok(id),
        (false, 0) if which.name_len > 0 => volume
            .subvol_by_name(checked_bytes(which.name, which.name_len)?)
            .map_err(linux_errno),
        _ => Err(-EINVAL),
    }
}

#[unsafe(no_mangle)]
/// Mount an NXFS image read-only.
///
/// # Safety
/// `dev` and `out` must be valid for the call. The C shim keeps `dev` alive
/// until the returned handle is unmounted, and serializes all handle calls.
pub unsafe extern "C" fn nxfs_k_mount(dev: *mut c_void, nblocks: u64, out: *mut *mut NxfsK) -> i32 {
    guarded_first(dev, move || {
        let _ctx = AllocCtxGuard::read_only();
        if dev.is_null() || nblocks == 0 || out.is_null() {
            return -EINVAL;
        }
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        *out = ptr::null_mut();
        let mut opts = MountOptions::default();
        opts.inline_data = true;
        opts.cache_limit = KERNEL_CACHE_LIMIT;
        opts.cache_bytes = Some(KERNEL_CACHE_BYTES);
        let mut volume = match Volume::mount_with(
            KernelDevice {
                dev,
                nblocks,
                writable: false,
            },
            true,
            (0, 0),
            &opts,
        ) {
            Ok(volume) => volume,
            Err(err) => return linux_errno(err),
        };
        if volume.store.is_pool() {
            return -EOPNOTSUPP;
        }
        let root = match root_of(&mut volume) {
            Ok(root) => root,
            Err(err) => return linux_errno(err),
        };
        match try_box_nxfs_k(NxfsK::new(dev, volume, root)) {
            Ok(ptr) => {
                *out = ptr;
                0
            }
            Err(errno) => errno,
        }
    })
}

#[unsafe(no_mangle)]
/// Unmount and release a handle returned by [`nxfs_k_mount`].
///
/// # Safety
/// `fs` must be null or one live handle passed exactly once.
pub unsafe extern "C" fn nxfs_k_umount(fs: *mut NxfsK) {
    guarded_last(fs, (), move || {
        let _ctx = AllocCtxGuard::read_only();
        if !fs.is_null() {
            // SAFETY: the C shim passes each handle returned by `nxfs_k_mount`
            // exactly once and no call holds the superblock mutex concurrently.
            drop(unsafe { Box::from_raw(fs) });
        }
    })
}

#[unsafe(no_mangle)]
/// Return the root inode attributes.
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_root(fs: *mut NxfsK, out: *mut NxfsKAttr) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        match fs.volume.getattr(fs.root) {
            Ok(item) => {
                *out = attr(fs.root.ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Return filesystem statistics.
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_statfs(fs: *mut NxfsK, out: *mut NxfsKStatfs) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let (total, used, generation) = fs.volume.statfs();
        let free = total.saturating_sub(used);
        *out = NxfsKStatfs {
            total_blocks: total,
            free_blocks: free,
            available_blocks: fs.volume.store.data_available().min(free),
            generation,
            end_block: fs.volume.store.data_end(),
            block_size: nxfs::BLOCK_SIZE as u32,
        };
        0
    })
}

#[unsafe(no_mangle)]
/// Write the 16 bytes of the UUID by which users and other programs know the
/// volume (FORMAT 3.4).
///
/// # Safety
/// `fs` must be valid for the call, and `out` writable for 16 bytes.
pub unsafe extern "C" fn nxfs_k_public_uuid(fs: *mut NxfsK, out: *mut [u8; 16]) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        *out = fs.volume.public_uuid();
        0
    })
}

#[unsafe(no_mangle)]
/// Whether `subvol` is the subvolume that is mounted: 0 or `-EBUSY`, or another error if
/// there is none like that. `id` receives the number of the one that is mounted.
///
/// # Safety
/// `fs`, `subvol` (or null) with its name, and `id` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_same_subvol(
    fs: *mut NxfsK,
    subvol: *const NxfsKSubvol,
    id: *mut u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let id = match checked_mut(id) {
            Ok(id) => id,
            Err(errno) => return errno,
        };
        *id = fs.volume.selected_subvol();
        match number_of(&mut fs.volume, subvol) {
            Ok(which) if which == *id => 0,
            Ok(which) => match fs.volume.check_subvol(which) {
                Ok(()) => -EBUSY,
                Err(err) => linux_errno(err),
            },
            Err(errno) => errno,
        }
    })
}

#[unsafe(no_mangle)]
/// Take a snapshot of the subvolume that is mounted, and commit it. `id` receives its number.
/// No page may be dirty: it could count on blocks that belong to the snapshot, too.
///
/// # Safety
/// `fs`, `id` and the `name_len`-byte `name` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_snapshot(
    fs: *mut NxfsK,
    name: *const u8,
    name_len: usize,
    read_only: bool,
    sec: i64,
    nsec: u32,
    id: *mut u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let id = match checked_mut(id) {
            Ok(id) => id,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let made = fs.volume.snapshot(name, read_only);
        match made.and_then(|made| fs.volume.commit_batch().map(|()| made)) {
            Ok(made) => {
                *id = made;
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Delete subvolume `id`. `nxfs_k_reclaim_step` frees its space. `-EBUSY` if it is mounted,
/// `-EINVAL` if it is the default one.
///
/// # Safety
/// `fs` must be valid.
pub unsafe extern "C" fn nxfs_k_delete_subvol(fs: *mut NxfsK, id: u64, sec: i64, nsec: u32) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        if id == fs.volume.selected_subvol() || fs.volume.is_subvol_pinned(id) {
            return -EBUSY;
        }
        match fs.volume.delete_subvol_later(id) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// The subvolumes with numbers above `after`, in order: up to `*count` of them. `*count`
/// receives how many there are in `out`, and `default_id` the number of the default one.
///
/// # Safety
/// `fs`, `count` and `default_id` must be valid, and `out` writable for `*count` entries.
pub unsafe extern "C" fn nxfs_k_subvols(
    fs: *mut NxfsK,
    after: u64,
    out: *mut NxfsKSubvolInfo,
    count: *mut u32,
    default_id: *mut u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let (count, default_id) = match (checked_mut(count), checked_mut(default_id)) {
            (Ok(count), Ok(default_id)) => (count, default_id),
            _ => return -EINVAL,
        };
        if out.is_null() && *count != 0 {
            return -EINVAL;
        }
        *default_id = match fs.volume.default_subvol() {
            Ok(id) => id,
            Err(err) => return linux_errno(err),
        };
        let list = match fs.volume.list_subvols_after(after, *count as usize) {
            Ok(list) => list,
            Err(err) => return linux_errno(err),
        };
        let mut n = 0;
        for sv in list.iter().take(*count as usize) {
            let bit = |on: bool, bit: u32| if on { bit } else { 0 };
            let mut info = NxfsKSubvolInfo {
                id: sv.id,
                parent: sv.parent,
                created_sec: sv.created.0 as i64,
                created_nsec: sv.created.1,
                flags: bit(sv.read_only, SUBVOL_INFO_READ_ONLY)
                    | bit(sv.encrypted, SUBVOL_INFO_ENCRYPTED)
                    | bit(sv.basic, SUBVOL_INFO_BASIC)
                    | bit(sv.deleting, SUBVOL_INFO_DELETING)
                    | bit(sv.damaged, SUBVOL_INFO_DAMAGED),
                name_len: 0,
                reserved: 0,
                name: [0; 256],
            };
            // (The name of a damaged one can have any length.)
            let len = sv.name.len().min(info.name.len());
            info.name_len = len as u32;
            info.name[..len].copy_from_slice(&sv.name[..len]);
            // SAFETY: `out` has room for `*count` entries, and `n` is below that.
            unsafe { out.add(n as usize).write(info) };
            n += 1;
        }
        *count = n;
        0
    })
}

/// A stream that is being sent (`nxfs_k_send_begin`).
pub struct NxfsKSend {
    cursor: SendCursor,
    /// What the last step has made, and how much of it was fetched.
    made: Vec<u8>,
    fetched: usize,
}

/// The volume is locked for a step: about so many bytes, and at most one record more.
const SEND_STEP: usize = 128 * 1024;

#[unsafe(no_mangle)]
/// Begin the stream of the read-only snapshot `id`, or of what has changed since the
/// snapshot `parent` (0: none). Neither can be deleted until `nxfs_k_send_end`.
///
/// # Safety
/// `fs` and `out` must be valid. Each stream that `out` receives must be given to
/// `nxfs_k_send_end` once, and be used with this `fs` only.
pub unsafe extern "C" fn nxfs_k_send_begin(
    fs: *mut NxfsK,
    id: u64,
    parent: u64,
    lz4: bool,
    out: *mut *mut NxfsKSend,
) -> i32 {
    guarded(fs, -EIO, move || {
        // Nothing changes, but this code needs its memory.
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let (fs, out) = match (checked_mut(fs), checked_mut(out)) {
            (Ok(fs), Ok(out)) => (fs, out),
            _ => return -EINVAL,
        };
        let opts = SendOptions::new().with_lz4(lz4);
        match fs
            .volume
            .send_begin(id, (parent != 0).then_some(parent), &opts)
        {
            Ok(cursor) => {
                *out = Box::into_raw(Box::new(NxfsKSend {
                    cursor,
                    made: Vec::new(),
                    fetched: 0,
                }));
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// The next bytes of the stream: up to `*len`, which receives how many there are. 0: the
/// stream is complete. `-EAGAIN`: nothing yet, call again. After any other error there is
/// no more of it, and `out` receives the path of the file that could not be read, if it is
/// one (of a long path the end).
///
/// # Safety
/// `fs`, `send` and `len` must be valid, and `out` writable for `*len` bytes.
pub unsafe extern "C" fn nxfs_k_send_read(
    fs: *mut NxfsK,
    send: *mut NxfsKSend,
    out: *mut u8,
    len: *mut usize,
) -> i32 {
    // (Nothing is in `out` either if the core cannot be used any more.)
    let room = match checked_mut(len) {
        Ok(len) => core::mem::take(len),
        Err(_) => return -EINVAL,
    };
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let (fs, send, len) = match (checked_mut(fs), checked_mut(send), checked_mut(len)) {
            (Ok(fs), Ok(send), Ok(len)) => (fs, send, len),
            _ => return -EINVAL,
        };
        if out.is_null() {
            return -EINVAL;
        }
        if send.fetched == send.made.len() {
            send.made.clear();
            send.fetched = 0;
            let done = fs
                .volume
                .send_step(&mut send.cursor, &mut send.made, SEND_STEP);
            match done {
                Ok(done) if done || !send.made.is_empty() => {}
                // (Many items without a difference: the others get the volume in between.)
                Ok(_) => return -EAGAIN,
                Err(err) => {
                    // A part of a record is of no use.
                    send.made.clear();
                    let path = fs.volume.send_failed_at().unwrap_or_default();
                    // SAFETY: as below.
                    *len = unsafe { give(end_of(path.as_bytes()), out, room) };
                    return linux_errno(err);
                }
            }
        }
        // SAFETY: `out` has room for `*len` bytes, and is not memory of the core.
        *len = unsafe { give(&send.made[send.fetched..], out, room) };
        send.fetched += *len;
        0
    })
}

/// The part of a path that a line of the kernel log has room for: its end, with the name.
/// (A byte can take four characters there, and a line ends after about 1000.)
fn end_of(path: &[u8]) -> &[u8] {
    &path[path.len().saturating_sub(200)..]
}

/// As much of `from` as `room` allows. Returns how much that is.
///
/// # Safety
/// `out` must be writable for `room` bytes that are not in `from`.
unsafe fn give(from: &[u8], out: *mut u8, room: usize) -> usize {
    let len = from.len().min(room);
    // SAFETY: the caller promises it.
    unsafe { ptr::copy_nonoverlapping(from.as_ptr(), out, len) };
    len
}

#[unsafe(no_mangle)]
/// End a stream, complete or not. (After an internal error, its memory stays.)
///
/// # Safety
/// `fs` must be valid, and `send` a stream of it that was not ended.
pub unsafe extern "C" fn nxfs_k_send_end(fs: *mut NxfsK, send: *mut NxfsKSend) {
    guarded(fs, (), move || {
        let _ctx = AllocCtxGuard::read_only();
        let Ok(fs) = checked_mut(fs) else { return };
        if !send.is_null() {
            // SAFETY: it comes from `Box::into_raw`, and the caller gives it up.
            let send = unsafe { Box::from_raw(send) };
            fs.volume.send_end(send.cursor);
        }
    })
}

/// A check of the volume while it is in use (`nxfs_k_check_begin`).
pub struct NxfsKCheck {
    /// `None`: the check has ended, and `report` is what it has found.
    cursor: Option<OnlineCheckCursor>,
    report: String,
    fetched: usize,
    /// What the caller gets after the report.
    end: i32,
}

/// The volume is locked while so many nodes are read.
const CHECK_STEP: usize = 32;

#[unsafe(no_mangle)]
/// Begin a check of the metadata of the last commit. The volume can be used and changed
/// meanwhile, and nothing is written. `-EBUSY`: there is another one already.
///
/// # Safety
/// `fs` and `out` must be valid. Each check that `out` receives must be given to
/// `nxfs_k_check_end` once, and be used with this `fs` only.
pub unsafe extern "C" fn nxfs_k_check_begin(fs: *mut NxfsK, out: *mut *mut NxfsKCheck) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let (fs, out) = match (checked_mut(fs), checked_mut(out)) {
            (Ok(fs), Ok(out)) => (fs, out),
            _ => return -EINVAL,
        };
        match fs.volume.check_online_begin(&CheckOptions::default()) {
            Ok(cursor) => {
                *out = Box::into_raw(Box::new(NxfsKCheck {
                    cursor: Some(cursor),
                    report: String::new(),
                    fetched: 0,
                    end: 0,
                }));
                0
            }
            Err(NxfsError::Invalid) => -EBUSY,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// The next bytes of the report: up to `*len`, which receives how many there are.
/// `-EAGAIN`: the check goes on, call again. After the last bytes: 0 and none if the
/// volume is in order, `-EUCLEAN` if there are findings, `-ENOMEM` if memory was short.
/// Without a report: `-ENOSPC` if writes needed the space that the check had kept, and
/// `-ECANCELED` if the volume has changed so that the check could not go on.
///
/// # Safety
/// `fs`, `check` and `len` must be valid, and `out` writable for `*len` bytes.
pub unsafe extern "C" fn nxfs_k_check_read(
    fs: *mut NxfsK,
    check: *mut NxfsKCheck,
    out: *mut u8,
    len: *mut usize,
) -> i32 {
    let room = match checked_mut(len) {
        Ok(len) => core::mem::take(len),
        Err(_) => return -EINVAL,
    };
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let (fs, check, len) = match (checked_mut(fs), checked_mut(check), checked_mut(len)) {
            (Ok(fs), Ok(check), Ok(len)) => (fs, check, len),
            _ => return -EINVAL,
        };
        if out.is_null() {
            return -EINVAL;
        }
        if let Some(mut cursor) = check.cursor.take() {
            let step = fs.volume.check_online_step(&mut cursor, CHECK_STEP);
            if step == Ok(false) {
                check.cursor = Some(cursor);
                return -EAGAIN;
            }
            let report = fs.volume.check_online_end(cursor);
            check.end = match step {
                Err(NxfsError::Invalid) => -ECANCELED,
                Err(err) => linux_errno(err),
                Ok(_) => {
                    check.report = format_report(&report);
                    match report.ok() {
                        true => 0,
                        false if report.no_memory => -ENOMEM,
                        false => linux_errno(NxfsError::Corrupted),
                    }
                }
            };
        }
        let rest = &check.report.as_bytes()[check.fetched..];
        if rest.is_empty() {
            return check.end;
        }
        // SAFETY: `out` has room for `room` bytes, and is not memory of the core.
        *len = unsafe { give(rest, out, room) };
        check.fetched += *len;
        0
    })
}

#[unsafe(no_mangle)]
/// End a check, complete or not. (After an internal error, its memory stays.)
///
/// # Safety
/// `fs` must be valid, and `check` one of its checks that was not ended.
pub unsafe extern "C" fn nxfs_k_check_end(fs: *mut NxfsK, check: *mut NxfsKCheck) {
    guarded(fs, (), move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(_) => return,
        };
        let Ok(fs) = checked_mut(fs) else { return };
        if !check.is_null() {
            // SAFETY: it comes from `Box::into_raw`, and the caller gives it up.
            let mut check = unsafe { Box::from_raw(check) };
            if let Some(cursor) = check.cursor.take() {
                fs.volume.check_online_end(cursor);
            }
        }
    })
}

#[unsafe(no_mangle)]
/// Look up one directory entry and return its attributes; with the name `..`, those of the
/// parent directory (for the root itself).
///
/// # Safety
/// `fs`, `out`, and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_lookup(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        // (The VFS knows the parent itself, except for a directory that it got by a handle.)
        let child = if name == b".." {
            fs.volume.parent_of(dir)
        } else {
            fs.volume.lookup(dir, name)
        };
        match child.and_then(|child| fs.volume.getattr(child).map(|item| (child.ino, item))) {
            Ok((ino, item)) => {
                *out = attr(ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Return current attributes by inode number.
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_getattr(fs: *mut NxfsK, ino: u64, out: *mut NxfsKAttr) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        getattr(fs, ino, out)
    })
}

#[unsafe(no_mangle)]
/// `nxfs_k_getattr` as a part of a change that has already been accepted: like the
/// calls that change something it waits for small amounts of memory instead of failing.
/// The nodes that it needs may have been dropped from the cache (`nxfs_k_shrink_cache`).
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_getattr_changing(
    fs: *mut NxfsK,
    ino: u64,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        getattr(fs, ino, out)
    })
}

fn getattr(fs: *mut NxfsK, ino: u64, out: *mut NxfsKAttr) -> i32 {
    let fs = match checked_mut(fs) {
        Ok(fs) => fs,
        Err(errno) => return errno,
    };
    let out = match checked_mut(out) {
        Ok(out) => out,
        Err(errno) => return errno,
    };
    match fs.volume.getattr_ino(ino) {
        Ok(item) => {
            *out = attr(ino, &item);
            0
        }
        Err(err) => linux_errno(err),
    }
}

#[unsafe(no_mangle)]
/// Emit one bounded batch of directory entries.
///
/// # Safety
/// `fs` and `ctx` must be valid for the callback. The callback must not retain
/// name pointers after it returns.
pub unsafe extern "C" fn nxfs_k_readdir(
    fs: *mut NxfsK,
    dir_ino: u64,
    cookie: u64,
    cb: NxfsKDirCb,
    ctx: *mut c_void,
) -> isize {
    guarded(fs, -EIO as isize, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno as isize,
        };
        let Some(cb) = cb else {
            return -EINVAL as isize;
        };
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err) as isize,
        };
        let mut emitted: isize = 0;
        // (Without the access time, as in `nxfs_k_read`.)
        let now = fs.volume.now();
        match fs
            .volume
            .readdir_visit_shared(dir, cookie, 128, now, |entry| {
                // SAFETY: `entry.name` is borrowed from the pinned B-tree leaf for the
                // duration of the callback, and the C callback must not retain the
                // pointer after returning.
                if unsafe {
                    cb(
                        ctx,
                        entry.ino,
                        entry.name.as_ptr(),
                        entry.name.len(),
                        entry.ty,
                        entry.next,
                    )
                } == 0
                {
                    return Ok(false);
                }
                emitted += 1;
                Ok(true)
            }) {
            Ok(_) => emitted,
            Err(err) => linux_errno(err) as isize,
        }
    })
}

#[unsafe(no_mangle)]
/// Read regular-file bytes by inode and byte offset.
///
/// # Safety
/// `fs` must be valid. `buf` must address `len` writable bytes when `len != 0`.
pub unsafe extern "C" fn nxfs_k_read(
    fs: *mut NxfsK,
    ino: u64,
    off: u64,
    buf: *mut u8,
    len: usize,
) -> isize {
    guarded(fs, -EIO as isize, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno as isize,
        };
        if len == 0 {
            return 0;
        }
        if buf.is_null() || len > isize::MAX as usize {
            return -EINVAL as isize;
        }
        let inode = match fs.volume.inode_ref(ino) {
            Ok(inode) => inode,
            Err(err) => return linux_errno(err) as isize,
        };
        // SAFETY: the C caller provides `len` writable bytes for this call.
        let out = unsafe { slice::from_raw_parts_mut(buf, len) };
        // (Never with a change of the access time, which would need more stack than a
        // reading call has asked for: the times are up to the caller.)
        match fs.volume.read_at_shared(inode, off, out, fs.volume.now()) {
            Ok((n, _)) => n as isize,
            Err(err) => linux_errno(err) as isize,
        }
    })
}

#[unsafe(no_mangle)]
/// Where file block `block` is, for a caller that reads the device itself:
/// `*phys` is its device block and `crcs` gets the CRC-32C of each block. At
/// most `max` blocks, and none past the end of the file.
///
/// Returns their number; 0: use [`nxfs_k_read`] (a hole, inline or compressed
/// data); or a negative errno. Once the caller lets other calls run, the
/// blocks can be freed and written anew: if a checksum differs, it must read
/// again with [`nxfs_k_read`] before it reports an error.
///
/// # Safety
/// `fs` must be valid, `phys` writable, `crcs` writable for `max` values.
pub unsafe extern "C" fn nxfs_k_map(
    fs: *mut NxfsK,
    ino: u64,
    block: u64,
    max: u32,
    phys: *mut u64,
    crcs: *mut u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let phys = match checked_mut(phys) {
            Ok(phys) => phys,
            Err(errno) => return errno,
        };
        if crcs.is_null() || max > i32::MAX as u32 {
            return -EINVAL;
        }
        let inode = match fs.volume.inode_ref(ino) {
            Ok(inode) => inode,
            Err(err) => return linux_errno(err),
        };
        let mut found = alloc::vec::Vec::new();
        match fs.volume.map_read(inode, block, u64::from(max), &mut found) {
            Ok(Some((start, _))) => {
                *phys = start;
                // SAFETY: `map_read` returns at most `max` checksums, for which
                // the caller has room.
                unsafe { ptr::copy_nonoverlapping(found.as_ptr(), crcs, found.len()) };
                found.len() as i32
            }
            Ok(None) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Read a symlink target, returning `-EINVAL` when `len` is too small.
///
/// # Safety
/// `fs` must be valid; `buf` must address `len` writable bytes when non-null.
pub unsafe extern "C" fn nxfs_k_readlink(
    fs: *mut NxfsK,
    ino: u64,
    buf: *mut u8,
    len: usize,
) -> isize {
    guarded(fs, -EIO as isize, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno as isize,
        };
        if buf.is_null() || len > isize::MAX as usize {
            return -EINVAL as isize;
        }
        let inode = match fs.volume.inode_ref(ino) {
            Ok(inode) => inode,
            Err(err) => return linux_errno(err) as isize,
        };
        // SAFETY: the C caller provides `len` writable bytes for this call.
        let out = unsafe { slice::from_raw_parts_mut(buf, len) };
        match fs.volume.readlink_into(inode, out) {
            Ok(n) => n as isize,
            Err(err) => linux_errno(err) as isize,
        }
    })
}

#[unsafe(no_mangle)]
/// Read one extended attribute value by inode and full attribute name.
///
/// Follows Linux `getxattr` semantics: `size == 0` returns the needed length
/// without writing `buf`, a smaller non-zero `size` returns `-ERANGE`, and a
/// missing attribute returns `-ENODATA`.
///
/// # Safety
/// `fs` and the `name_len`-byte `name` slice must be valid for the call.
/// `buf` must address `size` writable bytes when `size != 0` (may be null
/// when `size == 0`).
pub unsafe extern "C" fn nxfs_k_getxattr(
    fs: *mut NxfsK,
    ino: u64,
    name: *const u8,
    name_len: usize,
    buf: *mut u8,
    size: usize,
) -> isize {
    guarded(fs, -EIO as isize, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno as isize,
        };
        if name.is_null() || name_len > isize::MAX as usize || size > isize::MAX as usize {
            return -EINVAL as isize;
        }
        if size != 0 && buf.is_null() {
            return -EINVAL as isize;
        }
        // SAFETY: `name` is non-null and valid for `name_len` bytes during the call.
        let name = unsafe { slice::from_raw_parts(name, name_len) };
        if !known_xattr(name) {
            return -EOPNOTSUPP as isize;
        }
        let inode = match fs.volume.inode_ref(ino) {
            Ok(inode) => inode,
            Err(err) => return linux_errno(err) as isize,
        };
        let value = match fs.volume.get_xattr(inode, name) {
            Ok(value) => value,
            Err(err) => return linux_errno(err) as isize,
        };
        if value.len() > isize::MAX as usize {
            return -ERANGE as isize;
        }
        if size == 0 {
            return value.len() as isize;
        }
        if value.len() > size {
            return -ERANGE as isize;
        }
        if !value.is_empty() {
            // SAFETY: `buf` is non-null and `size >= value.len() > 0`.
            let out = unsafe { slice::from_raw_parts_mut(buf, value.len()) };
            out.copy_from_slice(&value);
        }
        value.len() as isize
    })
}

/// Whether the setxattr and removexattr calls may change `name`.
fn can_change_xattr(name: &[u8]) -> bool {
    let prefixes: [&[u8]; 3] = [b"user.", b"trusted.", b"security."];
    prefixes.iter().any(|p| name.starts_with(p))
}

/// Of `system.*` only the ACLs, as with FUSE: the kernel leaves the checks for the
/// others to the file system, and there are none.
fn known_xattr(name: &[u8]) -> bool {
    !name.starts_with(b"system.") || name == ACL_ACCESS || name == ACL_DEFAULT
}

#[unsafe(no_mangle)]
/// List the extended attribute names of an inode as NUL-separated strings.
/// `trusted.*` names only with `trusted != 0`: they are for the administrator.
///
/// Follows Linux `listxattr` semantics: `size == 0` returns the needed length
/// without writing `buf`, and a smaller non-zero `size` returns `-ERANGE`.
///
/// # Safety
/// `fs` must be valid for the call. `buf` must address `size` writable bytes
/// when `size != 0` (may be null when `size == 0`).
pub unsafe extern "C" fn nxfs_k_listxattr(
    fs: *mut NxfsK,
    ino: u64,
    buf: *mut u8,
    size: usize,
    trusted: u32,
) -> isize {
    guarded(fs, -EIO as isize, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno as isize,
        };
        if size > isize::MAX as usize || (size != 0 && buf.is_null()) {
            return -EINVAL as isize;
        }
        let inode = match fs.volume.inode_ref(ino) {
            Ok(inode) => inode,
            Err(err) => return linux_errno(err) as isize,
        };
        let mut out = if size == 0 {
            &mut [][..]
        } else {
            // SAFETY: `buf` is non-null and valid for `size` writable bytes.
            unsafe { slice::from_raw_parts_mut(buf, size) }
        };
        // Name by name into the buffer: a file can have more of them than
        // should be in the memory of the kernel.
        let mut total: usize = 0;
        let mut fits = true;
        let seen = fs.volume.list_xattr_visit_shared(inode, |name| {
            if !known_xattr(name) || (trusted == 0 && name.starts_with(b"trusted.")) {
                return true;
            }
            let len = name.len() + 1;
            total = total.saturating_add(len);
            if size == 0 {
                return true;
            }
            let Some((to, rest)) = core::mem::take(&mut out).split_at_mut_checked(len) else {
                fits = false;
                return false;
            };
            to[..len - 1].copy_from_slice(name);
            to[len - 1] = 0;
            out = rest;
            true
        });
        match seen {
            Err(err) => linux_errno(err) as isize,
            Ok(()) if !fits => -ERANGE as isize,
            Ok(()) => isize::try_from(total).unwrap_or(-ERANGE as isize),
        }
    })
}

#[unsafe(no_mangle)]
/// Mount an NXFS image with explicit read-only or read-write options.
///
/// Read-write mounts enable `defer_reclaim` and `reclaim_on_request`
/// (drained incrementally via [`nxfs_k_reclaim_step`]), set
/// `client_keeps_times(true)`, and select `Durability::Batched` (or
/// `Durability::PerCall` when `NXFS_K_MNT_SYNC` is set). Multi-device pools
/// are refused with `-EOPNOTSUPP`; read-only fallback or read-only
/// subvolumes refuse read-write mounts with `-EROFS`.
///
/// # Safety
/// `dev`, `opts`, and `out` must be valid for the call. The caller keeps
/// `dev` alive until unmount and serializes calls on the returned handle.
pub unsafe extern "C" fn nxfs_k_mount_ex(
    dev: *mut c_void,
    nblocks: u64,
    opts: *const NxfsKMountOpts,
    out: *mut *mut NxfsK,
) -> i32 {
    guarded_first(dev, move || {
        if dev.is_null() || nblocks == 0 || opts.is_null() || out.is_null() {
            return -EINVAL;
        }
        let opts = match checked_ref(opts) {
            Ok(opts) => opts,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        *out = ptr::null_mut();
        let parsed = match parse_mount_opts(opts) {
            Ok(parsed) => parsed,
            Err(errno) => return errno,
        };
        let _ctx = if parsed.read_only {
            AllocCtxGuard::read_only()
        } else {
            match AllocCtxGuard::try_changing() {
                Ok(ctx) => ctx,
                Err(errno) => return errno,
            }
        };
        let mut mopts = MountOptions::default();
        // (As through FUSE. Data of small files goes into the tree.)
        mopts.inline_data = true;
        let cache_bytes = match opts.cache_mib as usize {
            0 => KERNEL_CACHE_BYTES,
            mib => mib << 20,
        };
        // A node takes 8 KiB at most, often less.
        mopts.cache_limit = KERNEL_CACHE_LIMIT.max(cache_bytes / 4096);
        mopts.cache_bytes = Some(cache_bytes);
        // As much for the bitmaps: 4 MiB are enough for those of 128 GiB at a time.
        mopts.bitmap_bytes = Some(cache_bytes);
        mopts.defer_reclaim = parsed.defer_reclaim;
        mopts.reclaim_on_request = !parsed.read_only;
        mopts.atime = parsed.atime;
        mopts.no_dir_atime = parsed.no_dir_atime;
        mopts.discards = parsed.discards;
        mopts.compress = parsed.compress;
        // Always read-only first: a mount that is refused below has written nothing.
        let mut volume = match Volume::mount_with(
            KernelDevice {
                dev,
                nblocks,
                writable: !parsed.read_only,
            },
            true,
            parsed.now,
            &mopts,
        ) {
            Ok(volume) => volume,
            Err(err) => return linux_errno(err),
        };
        if volume.store.is_pool() {
            return -EOPNOTSUPP;
        }
        if !parsed.read_only && volume.mounted_fallback().is_some() {
            return -EROFS;
        }
        // Before the next question: without a subvolume the volume says "read-only", too.
        if !opts.subvol.is_null() {
            let id = match number_of(&mut volume, opts.subvol) {
                Ok(id) => id,
                Err(errno) => return errno,
            };
            if let Err(err) = volume.select_subvol_now(id) {
                return linux_errno(err);
            }
        }
        let root = match root_of(&mut volume) {
            Ok(root) => root,
            Err(err) => return linux_errno(err),
        };
        if !parsed.read_only {
            if let Err(err) = volume.remount(false, parsed.now) {
                return linux_errno(err);
            }
            volume.set_client_keeps_times(true);
            if let Err(err) = volume.set_durability(parsed.durability) {
                return linux_errno(err);
            }
        }
        match try_box_nxfs_k(NxfsK::new(dev, volume, root)) {
            Ok(ptr) => {
                *out = ptr;
                0
            }
            Err(errno) => errno,
        }
    })
}

#[unsafe(no_mangle)]
/// Remount an active handle between read-only and read-write or update
/// durability and atime options.
///
/// # Safety
/// `fs` and `opts` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_remount(fs: *mut NxfsK, opts: *const NxfsKMountOpts) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let opts = match checked_ref(opts) {
            Ok(opts) => opts,
            Err(errno) => return errno,
        };
        let parsed = match parse_mount_opts(opts) {
            Ok(parsed) => parsed,
            Err(errno) => return errno,
        };
        // The only option that can be refused: before anything else has changed.
        if parsed.compress && !fs.volume.has_lz4_feature() {
            return -EOPNOTSUPP;
        }
        if parsed.read_only {
            if let Err(err) = fs.volume.remount(true, parsed.now) {
                return linux_errno(err);
            }
            fs.volume.store.dev.writable = false;
            fs.volume.set_atime_mode(parsed.atime, parsed.no_dir_atime);
            fs.volume.set_discards(parsed.discards);
            return fs
                .volume
                .set_compress(parsed.compress)
                .map_or_else(linux_errno, |()| 0);
        }
        if fs.volume.is_aborted() {
            return -EIO;
        }
        let prev_writable = fs.volume.store.dev.writable;
        fs.volume.store.dev.writable = true;
        // Before the call, which else reclaims all that is pending at once.
        fs.volume.set_reclaim_on_request(true);
        if let Err(err) = fs.volume.remount(false, parsed.now) {
            fs.volume.store.dev.writable = prev_writable;
            return linux_errno(err);
        }
        fs.volume.set_client_keeps_times(true);
        fs.volume.set_atime_mode(parsed.atime, parsed.no_dir_atime);
        if let Err(err) = fs.volume.set_durability(parsed.durability) {
            return linux_errno(err);
        }
        // Last: after an error the options are those from before.
        fs.volume.set_discards(parsed.discards);
        fs.volume
            .set_compress(parsed.compress)
            .map_or_else(linux_errno, |()| 0)
    })
}

#[unsafe(no_mangle)]
/// Commit any open batch, mark the volume cleanly unmounted, and release `fs`.
///
/// Always frees `fs` when non-null (unless refused by the debug wrong-context
/// check before taking ownership), returning `-EIO` if the mount had aborted.
///
/// # Safety
/// `fs` must be one live handle passed exactly once.
pub unsafe extern "C" fn nxfs_k_umount_clean(fs: *mut NxfsK, sec: i64, nsec: u32) -> i32 {
    guarded_last(fs, -EIO, move || {
        if fs.is_null() {
            return -EINVAL;
        }
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        // SAFETY: caller transfers ownership of one live `NxfsK` handle once.
        let mut boxed = unsafe { Box::from_raw(fs) };
        if boxed.volume.is_aborted() {
            return -EIO;
        }
        if boxed.volume.is_read_only() {
            return 0;
        }
        if let Err(err) = boxed.volume.set_now((sec as u64, nsec)) {
            return linux_errno(err);
        }
        match boxed.volume.finish() {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Commit the running batched transaction, if any.
///
/// # Safety
/// `fs` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_commit_batch(fs: *mut NxfsK, sec: i64, nsec: u32) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if let Err(err) = fs.volume.set_now((sec as u64, nsec)) {
            return linux_errno(err);
        }
        if fs.volume.is_aborted() {
            return -EIO;
        }
        match fs.volume.commit_batch() {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

fn reclaim_with<D: BlockDevice>(
    volume: &mut Volume<D>,
    items: usize,
    blocks: Option<usize>,
    budget: u64,
) -> nxfs::Result<()> {
    volume.set_reclaim_items_per_txn(items)?;
    volume.set_reclaim_blocks_per_txn(blocks);
    let res = volume.reclaim(budget);
    // Both also bound other calls: a truncate must not take so much.
    volume.set_reclaim_blocks_per_txn(None);
    volume.set_reclaim_items_per_txn(nxfs::engine::fs::RECLAIM_ITEMS_PER_TXN)?;
    res.map(|_| ())
}

#[unsafe(no_mangle)]
/// Perform up to `budget` bounded reclamation transactions and report via
/// `more_pending` (when non-null) whether runnable reclamation work remains.
/// `roomy`: 0, or the space for one larger transaction is set aside.
///
/// # Safety
/// `fs` must be valid; `more_pending` may be null or writable for one `i32`.
pub unsafe extern "C" fn nxfs_k_reclaim_step(
    fs: *mut NxfsK,
    budget: u64,
    roomy: u32,
    sec: i64,
    nsec: u32,
    more_pending: *mut i32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if let Err(err) = fs.volume.set_now((sec as u64, nsec)) {
            return linux_errno(err);
        }
        if fs.volume.is_aborted() {
            return -EIO;
        }
        if fs.volume.is_read_only() {
            if !more_pending.is_null() {
                // SAFETY: caller supplied a writable `i32` output pointer.
                unsafe { *more_pending = 0 };
            }
            return 0;
        }
        let gen_before = fs.volume.store.generation();
        // With plenty of space, more in one transaction: each one is a commit.
        let mut res = Err(NxfsError::NoSpace);
        if roomy != 0 {
            res = reclaim_with(
                &mut fs.volume,
                RECLAIM_ITEMS_ROOMY,
                Some(RECLAIM_BLOCKS_ROOMY),
                budget.min(1),
            );
        }
        // Not even then: in small steps, or it would fail in the same way for ever.
        if matches!(res, Err(NxfsError::NoSpace)) {
            let items = nxfs::engine::fs::RECLAIM_ITEMS_PER_TXN;
            res = reclaim_with(&mut fs.volume, items, None, budget);
        }
        if let Err(err) = res {
            return linux_errno(err);
        }
        if !more_pending.is_null() {
            let gen_after = fs.volume.store.generation();
            let more = if budget == 0 || fs.volume.batch_pending() || gen_after != gen_before {
                match fs.volume.reclaim_pending() {
                    Ok(pending) => pending,
                    Err(err) => return linux_errno(err),
                }
            } else {
                // Zero reclaim transactions ran despite non-zero budget and no
                // open batch: any remaining markers belong to open-pinned inodes
                // or locked roots and cannot make progress right now.
                false
            };
            // SAFETY: caller supplied a writable `i32` output pointer.
            unsafe { *more_pending = i32::from(more) };
        }
        0
    })
}

#[unsafe(no_mangle)]
/// Return `1` if a commit failure (`lost_batch` / `needs_remount`) has
/// aborted this mount, `0` if healthy, or `-EINVAL` on null `fs`.
///
/// # Safety
/// `fs` must be null or valid for the call.
pub unsafe extern "C" fn nxfs_k_is_aborted(fs: *mut NxfsK) -> i32 {
    guarded(fs, 1, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        i32::from(fs.volume.is_aborted())
    })
}

#[unsafe(no_mangle)]
/// Give the volume up, for the shutdown call of Linux: drop the open batch, or commit
/// it first (`commit`), and refuse every change from here on, as after a failed commit.
/// Returns the error of that commit.
///
/// # Safety
/// `fs` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_shut_down(
    fs: *mut NxfsK,
    commit: bool,
    sec: i64,
    nsec: u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let mut ret = 0;
        if commit {
            let done = fs.volume.set_now((sec as u64, nsec));
            if let Err(err) = done.and_then(|()| fs.volume.commit_batch()) {
                ret = linux_errno(err);
            }
        }
        fs.volume.shut_down();
        ret
    })
}

#[unsafe(no_mangle)]
/// Tell the device about free blocks of `[from, to)`, in runs of at least `min` blocks,
/// whatever the mount options say. One call does a limited part. `*next`: where the next
/// call has to go on; `to` or more when nothing is left. `*blocks`: how many were told.
///
/// # Safety
/// `fs`, `next` and `blocks` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_trim(
    fs: *mut NxfsK,
    from: u64,
    to: u64,
    min: u64,
    next: *mut u64,
    blocks: *mut u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let (fs, next, blocks) = match (checked_mut(fs), checked_mut(next), checked_mut(blocks)) {
            (Ok(fs), Ok(next), Ok(blocks)) => (fs, next, blocks),
            _ => return -EINVAL,
        };
        if fs.volume.is_aborted() {
            return -EIO;
        }
        match fs.volume.trim(from, to, min) {
            Ok((at, done)) => {
                (*next, *blocks) = (at, done);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Tell the device about at most `ranges` runs of blocks that commits have freed (mount
/// option `discard`). `*left`: how many runs still wait. Commits nothing.
///
/// # Safety
/// `fs` and `left` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_discard_some(fs: *mut NxfsK, ranges: u32, left: *mut u64) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let (fs, left) = match (checked_mut(fs), checked_mut(left)) {
            (Ok(fs), Ok(left)) => (fs, left),
            _ => return -EINVAL,
        };
        *left = fs.volume.discard_pending(ranges as usize) as u64;
        0
    })
}

#[unsafe(no_mangle)]
/// Whether a call on this handle has panicked (`guarded`): the shim then gives the mount up.
///
/// # Safety
/// `fs` must be null or valid for the call.
pub unsafe extern "C" fn nxfs_k_is_dead(fs: *mut NxfsK) -> bool {
    is_dead(fs)
}

#[unsafe(no_mangle)]
/// Return the current number of data-allocatable blocks (excluding reserve
/// and accounting for any uncommitted in-flight transaction).
///
/// # Safety
/// `fs` and `out_avail` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_avail_blocks(fs: *mut NxfsK, out_avail: *mut u64) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out_avail = match checked_mut(out_avail) {
            Ok(out_avail) => out_avail,
            Err(errno) => return errno,
        };
        *out_avail = fs.volume.store.data_available();
        0
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Create a new regular file in `dir_ino` and return its attributes. If `name` is null,
/// it has no name (`O_TMPFILE`) and is pinned, as by [`nxfs_k_open_pin`].
///
/// # Safety
/// `fs`, `out`, and the `name_len`-byte `name` slice must be valid for the call; `name`
/// can be null.
pub unsafe extern "C" fn nxfs_k_create(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    mode: u32,
    uid: u32,
    gid: u32,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let acls = core::mem::take(&mut fs.next_acls);
        let xattrs = core::mem::take(&mut fs.next_xattrs);
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let unnamed = name.is_null() && name_len == 0;
        let name = match unnamed {
            true => Ok(&[][..]),
            false => checked_bytes(name, name_len),
        };
        let name = match name {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if mode & S_IFMT != 0 && mode & S_IFMT != S_IFREG {
            return -EINVAL;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        fs.volume.set_creator(uid, gid);
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let made = acls.with(xattrs, &mut fs.volume, Cost::CREATE, false, |v| {
            let child = match unnamed {
                true => v.create_unnamed(dir, mode & 0o7777)?,
                false => v.create(dir, name, mode & 0o7777)?,
            };
            Ok((child, ()))
        });
        let made = made.and_then(|(child, ())| {
            let item = fs.volume.getattr(child)?;
            if unnamed {
                fs.volume.open(child)?;
            }
            Ok((child.ino, item))
        });
        match made {
            Ok((ino, item)) => {
                *out = attr(ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Create a new directory in `dir_ino` and return its attributes.
///
/// # Safety
/// `fs`, `out`, and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_mkdir(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    mode: u32,
    uid: u32,
    gid: u32,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let acls = core::mem::take(&mut fs.next_acls);
        let xattrs = core::mem::take(&mut fs.next_xattrs);
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if mode & S_IFMT != 0 && mode & S_IFMT != S_IFDIR {
            return -EINVAL;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        fs.volume.set_creator(uid, gid);
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let made = acls.with(xattrs, &mut fs.volume, Cost::CREATE, false, |v| {
            let child = v.mkdir(dir, name, mode & 0o7777)?;
            Ok((child, ()))
        });
        match made.and_then(|(child, ())| fs.volume.getattr(child).map(|item| (child.ino, item))) {
            Ok((ino, item)) => {
                *out = attr(ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Create a device node, FIFO, or socket in `dir_ino` and return its attributes.
///
/// # Safety
/// `fs`, `out`, and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_mknod(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    mode: u32,
    rdev: u64,
    uid: u32,
    gid: u32,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let acls = core::mem::take(&mut fs.next_acls);
        let xattrs = core::mem::take(&mut fs.next_xattrs);
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        fs.volume.set_creator(uid, gid);
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let made = acls.with(xattrs, &mut fs.volume, Cost::CREATE, false, |v| {
            let child = v.mknod(dir, name, mode, rdev)?;
            Ok((child, ()))
        });
        match made.and_then(|(child, ())| fs.volume.getattr(child).map(|item| (child.ino, item))) {
            Ok((ino, item)) => {
                *out = attr(ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Create a symlink in `dir_ino` pointing to `target` and return its attributes.
///
/// # Safety
/// `fs`, `out`, `name` (`name_len` bytes), and `target` (`target_len` bytes)
/// must be valid for the call.
pub unsafe extern "C" fn nxfs_k_symlink(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    target: *const u8,
    target_len: usize,
    uid: u32,
    gid: u32,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let _acls = core::mem::take(&mut fs.next_acls);
        let xattrs = core::mem::take(&mut fs.next_xattrs);
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        let target = match checked_bytes(target, target_len) {
            Ok(target) => target,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        fs.volume.set_creator(uid, gid);
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let mut cost = Cost::CREATE + Cost::items(1, 1);
        if target.len() > MAX_INLINE {
            cost = cost + Cost::written(1, 1);
        }
        let made = NextAcls::default().with(xattrs, &mut fs.volume, cost, false, |v| {
            let child = v.symlink(dir, name, target)?;
            Ok((child, ()))
        });
        match made.and_then(|(child, ())| fs.volume.getattr(child).map(|item| (child.ino, item))) {
            Ok((ino, item)) => {
                *out = attr(ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Create a hard link to `ino` inside `new_dir_ino` and return updated attributes.
/// `unnamed`: `ino` can be a pinned file without a name, which gets its first one.
///
/// # Safety
/// `fs`, `out`, and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_link(
    fs: *mut NxfsK,
    ino: u64,
    new_dir_ino: u64,
    name: *const u8,
    name_len: usize,
    unnamed: bool,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        let new_dir = match fs.volume.inode_ref(new_dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let linked = match unnamed {
            true => fs.volume.link_unnamed(target, new_dir, name),
            false => fs.volume.link(target, new_dir, name),
        };
        match linked.and_then(|()| fs.volume.getattr(target)) {
            Ok(item) => {
                *out = attr(target.ino, &item);
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Unlink a non-directory entry from `dir_ino`.
///
/// # Safety
/// `fs` and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_unlink(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    sec: i64,
    nsec: u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.unlink(dir, name) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Remove an empty subdirectory entry from `dir_ino`.
///
/// # Safety
/// `fs` and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_rmdir(
    fs: *mut NxfsK,
    dir_ino: u64,
    name: *const u8,
    name_len: usize,
    sec: i64,
    nsec: u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let dir = match fs.volume.inode_ref(dir_ino) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.rmdir(dir, name) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Rename or exchange directory entries (`0`, `NXFS_K_RENAME_NOREPLACE`, or
/// `NXFS_K_RENAME_EXCHANGE`). With `NXFS_K_RENAME_WHITEOUT` a character device 0/0 of
/// user `uid` and group `gid` takes the old name.
///
/// # Safety
/// `fs`, `old_name` (`old_len` bytes), and `new_name` (`new_len` bytes) must
/// be valid for the call.
pub unsafe extern "C" fn nxfs_k_rename(
    fs: *mut NxfsK,
    old_dir: u64,
    old_name: *const u8,
    old_len: usize,
    new_dir: u64,
    new_name: *const u8,
    new_len: usize,
    flags: u32,
    uid: u32,
    gid: u32,
    sec: i64,
    nsec: u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let xattrs = core::mem::take(&mut fs.next_xattrs);
        let old_name = match checked_bytes(old_name, old_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        let new_name = match checked_bytes(new_name, new_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let sdir = match fs.volume.inode_ref(old_dir) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let ddir = match fs.volume.inode_ref(new_dir) {
            Ok(dir) => dir,
            Err(err) => return linux_errno(err),
        };
        let renamed = if flags & RENAME_WHITEOUT == 0 {
            fs.volume.rename(sdir, old_name, ddir, new_name, flags)
        } else {
            fs.volume.set_creator(uid, gid);
            let cost = Cost::RENAME + Cost::CREATE;
            NextAcls::default()
                .with(xattrs, &mut fs.volume, cost, false, |v| {
                    // (None: both names are the same file already, and `sdir` gets nothing.)
                    let made = v.rename_made(sdir, old_name, ddir, new_name, flags)?;
                    made.map(|r| (r, ())).ok_or(NxfsError::Exist)
                })
                .map(|_| ())
        };
        match renamed {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Change inode attributes. With `NXFS_K_ATTR_SIZE` the file is truncated or
/// extended (a hole) in the same transaction as the other changes.
///
/// # Safety
/// `fs` and `req` must be valid; `out` may be null or writable for one
/// `NxfsKAttr`.
pub unsafe extern "C" fn nxfs_k_setattr(
    fs: *mut NxfsK,
    ino: u64,
    req: *const NxfsKSetAttr,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let acls = core::mem::take(&mut fs.next_acls);
        let _ = core::mem::take(&mut fs.next_xattrs);
        let req = match checked_ref(req) {
            Ok(req) => req,
            Err(errno) => return errno,
        };
        let resize = req.valid & NXFS_K_ATTR_SIZE != 0;
        let promised = req.valid & NXFS_K_ATTR_PROMISED != 0;
        if req.valid & !NXFS_K_ATTR_ALL != 0 || resize && promised {
            return -EINVAL;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        let sa = set_attr(req);
        let res = if resize {
            fs.volume.truncate_setattr(target, req.size, &sa)
        } else if promised {
            fs.volume.setattr_promised(target, &sa)
        } else {
            let mut item = None;
            let set = |v: &mut Volume<KernelDevice>| {
                item = Some(v.setattr_with(target, &sa)?);
                Ok((target, ()))
            };
            acls.with(Vec::new(), &mut fs.volume, Cost::INODE, true, set)
                .and_then(|_| item.ok_or(NxfsError::Invalid))
        };
        match res {
            Ok(item) => {
                if !out.is_null() {
                    // SAFETY: caller supplied a writable `NxfsKAttr` output pointer.
                    unsafe { *out = attr(ino, &item) };
                }
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Make changes durable for `ino` (commits the open batch and flushes).
///
/// Once the mount has aborted (`lost_batch` / `needs_remount`), every `fsync`
/// call on every inode returns `-EIO` until remounted fresh.
///
/// # Safety
/// `fs` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_fsync(fs: *mut NxfsK, ino: u64, sec: i64, nsec: u32) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if let Err(err) = fs.volume.set_now((sec as u64, nsec)) {
            return linux_errno(err);
        }
        if fs.volume.is_aborted() {
            return -EIO;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.fsync(target) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Pin an inode open inside the engine so unlinking or renaming over it keeps
/// its extents alive as an orphan until [`nxfs_k_release_pin`].
/// `-EOPNOTSUPP`: what is in it is of a later version, and nobody can use it.
///
/// # Safety
/// `fs` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_open_pin(fs: *mut NxfsK, ino: u64) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if fs.volume.is_aborted() {
            return -EIO;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.open(target) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Release one open pin held by [`nxfs_k_open_pin`] (called from `evict_inode`
/// when an unlinked inode loses its last VFS reference).
///
/// # Safety
/// `fs` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_release_pin(fs: *mut NxfsK, ino: u64, sec: i64, nsec: u32) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if let Err(err) = fs.volume.set_now((sec as u64, nsec)) {
            return linux_errno(err);
        }
        if fs.volume.is_aborted() {
            return -EIO;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.release(target) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Write one run of file data at `off` (at most 16 MiB): all or nothing. The
/// size grows to the end of the run if that is larger. `times`, when not
/// null, may set the three times in the same transaction; otherwise they stay
/// as they are (the shim's inode keeps them). Returns 0 or `-errno`.
///
/// # Safety
/// `fs` must be valid and `buf` must address `len` readable bytes; `times`
/// and `out` may be null or valid for the call.
pub unsafe extern "C" fn nxfs_k_write(
    fs: *mut NxfsK,
    ino: u64,
    off: u64,
    buf: *const u8,
    len: usize,
    times: *const NxfsKSetAttr,
    flags: u32,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let data = match checked_bytes(buf, len) {
            Ok(data) => data,
            Err(errno) => return errno,
        };
        if flags & !NXFS_K_WRITE_PROMISED != 0 {
            return -EINVAL;
        }
        let sa = match checked_ref(times) {
            Ok(times) if times.valid & !NXFS_K_ATTR_TIMES != 0 => return -EINVAL,
            Ok(times) => set_attr(times),
            Err(_) => SetAttr::default(),
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        let promised = flags & NXFS_K_WRITE_PROMISED != 0;
        match fs.volume.write_cached(target, off, data, &sa, promised) {
            Ok(item) => {
                if !out.is_null() {
                    // SAFETY: caller supplied a writable `NxfsKAttr` output pointer.
                    unsafe { *out = attr(ino, &item) };
                }
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// [`nxfs_k_write`] for `nr` pieces of the file, in ascending order, whose data is in
/// `buf` one behind the other. Writes the first ones, at least one, as many as go
/// together: all of these or none. `done` gets their number.
///
/// # Safety
/// `fs` must be valid, `pieces` must address `nr` pieces and `buf` `len` readable
/// bytes, and `done` must be writable; `times` and `out` may be null or valid.
pub unsafe extern "C" fn nxfs_k_write_pieces(
    fs: *mut NxfsK,
    ino: u64,
    pieces: *const Piece,
    nr: u32,
    buf: *const u8,
    len: usize,
    times: *const NxfsKSetAttr,
    flags: u32,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
    done: *mut u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let data = match checked_bytes(buf, len) {
            Ok(data) => data,
            Err(errno) => return errno,
        };
        let done = match checked_mut(done) {
            Ok(done) => done,
            Err(errno) => return errno,
        };
        if pieces.is_null()
            || !pieces.is_aligned()
            || nr == 0
            || flags & !NXFS_K_WRITE_PROMISED != 0
        {
            return -EINVAL;
        }
        // SAFETY: the caller has `nr` pieces there, which nobody changes meanwhile.
        let pieces = unsafe { core::slice::from_raw_parts(pieces, nr as usize) };
        let sa = match checked_ref(times) {
            Ok(times) if times.valid & !NXFS_K_ATTR_TIMES != 0 => return -EINVAL,
            Ok(times) => set_attr(times),
            Err(_) => SetAttr::default(),
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        let promised = flags & NXFS_K_WRITE_PROMISED != 0;
        let res = fs
            .volume
            .write_cached_pieces(target, pieces, data, &sa, promised);
        match res {
            Ok((item, n)) => {
                *done = n as u32;
                if !out.is_null() {
                    // SAFETY: caller supplied a writable `NxfsKAttr` output pointer.
                    unsafe { *out = attr(ino, &item) };
                }
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Preallocate, punch, or zero a file range of at most `NXFS_K_RANGE_MAX` bytes.
/// With `NXFS_K_FALLOC_PUNCH_HOLE`, what `nxfs_k_unmapped` returns for it comes on top.
///
/// # Safety
/// `fs` must be valid; `out` may be null or writable for one `NxfsKAttr`.
pub unsafe extern "C" fn nxfs_k_fallocate(
    fs: *mut NxfsK,
    ino: u64,
    mode: u32,
    off: u64,
    len: u64,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if len == 0 || (len > NXFS_K_RANGE_MAX && mode & NXFS_K_FALLOC_PUNCH_HOLE == 0) {
            return -EINVAL;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        if len > NXFS_K_RANGE_MAX {
            match fs.volume.unmapped_bytes(target, off, len) {
                Ok(hole) if len - hole <= NXFS_K_RANGE_MAX => {}
                Ok(_) => return -EINVAL,
                Err(err) => return linux_errno(err),
            }
        }
        if let Err(err) = fs.volume.fallocate(target, mode, off, len) {
            return linux_errno(err);
        }
        if !out.is_null() {
            match fs.volume.getattr(target) {
                Ok(item) => {
                    // SAFETY: caller supplied a writable `NxfsKAttr` output pointer.
                    unsafe { *out = attr(ino, &item) };
                }
                Err(err) => return linux_errno(err),
            }
        }
        0
    })
}

#[unsafe(no_mangle)]
/// Set and clear `INODE_COMPRESS`, `INODE_IMMUTABLE` and `INODE_APPEND`.
///
/// # Safety
/// `fs` must be valid; `out` may be null or writable for one `NxfsKAttr`.
pub unsafe extern "C" fn nxfs_k_set_flags(
    fs: *mut NxfsK,
    ino: u64,
    set: u64,
    clear: u64,
    sec: i64,
    nsec: u32,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let res = fs.volume.inode_ref(ino).and_then(|target| {
            fs.volume.set_file_flags(target, set, clear)?;
            fs.volume.getattr(target)
        });
        match res {
            Ok(item) => {
                if !out.is_null() {
                    // SAFETY: caller supplied a writable `NxfsKAttr` output pointer.
                    unsafe { *out = attr(ino, &item) };
                }
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// How many of the `len` bytes behind `off` come before the first extent of the file.
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_unmapped(
    fs: *mut NxfsK,
    ino: u64,
    off: u64,
    len: u64,
    out: *mut u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let res = fs.volume.inode_ref(ino);
        match res.and_then(|target| fs.volume.unmapped_bytes(target, off, len)) {
            Ok(n) => {
                *out = n;
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Find the next data (`hole == 0`) or hole (`hole == 1`) offset at or after `off`.
/// Returns `-ENXIO` when none exists before EOF.
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_seek(
    fs: *mut NxfsK,
    ino: u64,
    off: u64,
    hole: u32,
    out: *mut u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        if hole > 1 {
            return -EINVAL;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        let res = if hole != 0 {
            fs.volume.seek_hole(target, off)
        } else {
            fs.volume.seek_data(target, off)
        };
        match res {
            Ok(pos) => {
                *out = pos;
                0
            }
            Err(err) => linux_errno(err),
        }
    })
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKRun {
    pub start: u64,
    pub len: u64,
    pub device: u64,
    /// `FIEMAP_EXTENT_*` of Linux.
    pub flags: u32,
    pub reserved: u32,
}

#[unsafe(no_mangle)]
/// Where a file is on the device: the first run that ends behind `off`. Returns 1, 0 if
/// only holes follow, or a negative errno.
///
/// # Safety
/// `fs` and `out` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_next_run(
    fs: *mut NxfsK,
    ino: u64,
    off: u64,
    out: *mut NxfsKRun,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let out = match checked_mut(out) {
            Ok(out) => out,
            Err(errno) => return errno,
        };
        let run = match fs
            .volume
            .inode_ref(ino)
            .and_then(|inode| fs.volume.next_run(inode, off))
        {
            Ok(Some(run)) => run,
            Ok(None) => return 0,
            Err(err) => return linux_errno(err),
        };
        let mut flags = 0;
        for (is, flag) in [
            // ENCODED: what is on the device is not what a read returns.
            (run.compressed, 0x8),
            (run.encrypted, 0x80 | 0x8),
            // DATA_INLINE comes with NOT_ALIGNED.
            (run.device.is_none(), 0x200 | 0x100),
            (run.unwritten, 0x800),
            (run.shared, 0x2000),
        ] {
            if is {
                flags |= flag;
            }
        }
        *out = NxfsKRun {
            start: run.start,
            len: run.len,
            device: run.device.unwrap_or(0),
            flags,
            reserved: 0,
        };
        1
    })
}

#[unsafe(no_mangle)]
/// 1 if a write of `len` bytes at `off` goes only to blocks that `nxfs_k_fallocate` has
/// reserved, 0 if not, or an error. Such a write may use the reserve
/// (`NXFS_K_WRITE_PROMISED`), one page at a time. Nothing is changed.
///
/// # Safety
/// `fs` must be valid for the call.
pub unsafe extern "C" fn nxfs_k_write_is_reserved(
    fs: *mut NxfsK,
    ino: u64,
    off: u64,
    len: u64,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = AllocCtxGuard::read_only();
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        if len == 0 || len > NXFS_K_RANGE_MAX {
            return -EINVAL;
        }
        let res = fs.volume.inode_ref(ino);
        match res.and_then(|target| fs.volume.write_is_reserved(target, off, len)) {
            Ok(reserved) => i32::from(reserved),
            Err(err) => linux_errno(err),
        }
    })
}

/// The attributes of `ino` into `out`, if that is not null.
///
/// # Safety
/// `out` must be null or writable for one `NxfsKAttr`.
#[inline(never)]
unsafe fn attr_to(fs: &mut NxfsK, ino: u64, out: *mut NxfsKAttr) -> i32 {
    if out.is_null() {
        return 0;
    }
    match fs.volume.inode_ref(ino).and_then(|r| fs.volume.getattr(r)) {
        Ok(item) => {
            // SAFETY: as the caller says.
            unsafe { *out = attr(ino, &item) };
            0
        }
        Err(err) => linux_errno(err),
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Let `dst_ino` share the blocks of `src_ino` in a range in which both have the same data
/// (`Volume::dedupe_range`): at most `NXFS_K_RANGE_MAX` bytes. `done`: how many bytes are
/// done; 0 if the data differs at the start of the range. No time changes.
///
/// # Safety
/// `fs` and `done` must be valid; `out` may be null or writable for one `NxfsKAttr`.
pub unsafe extern "C" fn nxfs_k_dedupe_range(
    fs: *mut NxfsK,
    src_ino: u64,
    src_off: u64,
    dst_ino: u64,
    dst_off: u64,
    len: u64,
    sec: i64,
    nsec: u32,
    done: *mut u64,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let done = match checked_mut(done) {
            Ok(done) => done,
            Err(errno) => return errno,
        };
        *done = 0;
        if len == 0 || len > NXFS_K_RANGE_MAX {
            return -EINVAL;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let v = &mut fs.volume;
        let res = v.inode_ref(src_ino).and_then(|src| {
            let dst = v.inode_ref(dst_ino)?;
            v.dedupe_range(src, src_off, dst, dst_off, len)
        });
        match res {
            Ok(n) => *done = n,
            Err(err) => return linux_errno(err),
        }
        // SAFETY: the caller supplied a writable `NxfsKAttr`, or null.
        unsafe { attr_to(fs, dst_ino, out) }
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Clone up to `NXFS_K_RANGE_MAX` bytes, and a hole before them, from `src_ino` to `dst_ino`, sharing
/// aligned plain extents where possible and copying otherwise.
///
/// # Safety
/// `fs` and `cloned` must be valid; `out` may be null or writable for one
/// `NxfsKAttr`.
pub unsafe extern "C" fn nxfs_k_clone_range(
    fs: *mut NxfsK,
    src_ino: u64,
    src_off: u64,
    dst_ino: u64,
    dst_off: u64,
    len: u64,
    sec: i64,
    nsec: u32,
    cloned: *mut u64,
    out: *mut NxfsKAttr,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let cloned = match checked_mut(cloned) {
            Ok(cloned) => cloned,
            Err(errno) => return errno,
        };
        *cloned = 0;
        if len == 0 {
            return -EINVAL;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let src = match fs.volume.inode_ref(src_ino) {
            Ok(src) => src,
            Err(err) => return linux_errno(err),
        };
        let dst = match fs.volume.inode_ref(dst_ino) {
            Ok(dst) => dst,
            Err(err) => return linux_errno(err),
        };
        // Only a hole in both files makes the call longer.
        let mut most = NXFS_K_RANGE_MAX;
        if len > most {
            let hole = fs
                .volume
                .unmapped_bytes(src, src_off, len)
                .and_then(|a| Ok(a.min(fs.volume.unmapped_bytes(dst, dst_off, len)?)));
            match hole {
                Ok(hole) => most = most.saturating_add(hole),
                Err(err) => return linux_errno(err),
            }
        }
        let len = len.min(most);
        // Copy fallback writes go through stamp_write(); let them update
        // mtime/ctime even when the destination is newly created.
        fs.volume.set_client_keeps_times(false);
        let res = fs.volume.clone_range(src, src_off, dst, dst_off, len);
        fs.volume.set_client_keeps_times(true);
        let n = match res {
            Ok(n) => n,
            Err(err) => return linux_errno(err),
        };
        *cloned = n;
        if !out.is_null() {
            match fs.volume.getattr(dst) {
                Ok(item) => {
                    // SAFETY: caller supplied a writable `NxfsKAttr` output pointer.
                    unsafe { *out = attr(dst_ino, &item) };
                }
                Err(err) => return linux_errno(err),
            }
        }
        0
    })
}

#[unsafe(no_mangle)]
/// ACLs for the next `nxfs_k_create`, `_mkdir`, `_mknod` or `_setattr` (not of the size),
/// which stores them in the same transaction, or drops them if it fails. Null: as it is;
/// a length of 0: none any more.
///
/// # Safety
/// `fs` must be valid for the call, and `access` and `default` null or valid for their
/// lengths.
pub unsafe extern "C" fn nxfs_k_next_acls(
    fs: *mut NxfsK,
    access: *const u8,
    access_len: usize,
    default: *const u8,
    default_len: usize,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let copy = |p: *const u8, len: usize| -> Result<Option<Vec<u8>>, i32> {
            if p.is_null() {
                return Ok(None);
            }
            if len > XATTR_VALUE_MAX {
                return Err(-E2BIG);
            }
            let from = checked_bytes(p, len)?;
            let mut to = Vec::new();
            to.try_reserve_exact(len).map_err(|_| -ENOMEM)?;
            to.extend_from_slice(from);
            Ok(Some(to))
        };
        fs.next_acls = NextAcls::default();
        match (copy(access, access_len), copy(default, default_len)) {
            (Ok(access), Ok(default)) => {
                fs.next_acls = NextAcls { access, default };
                0
            }
            (Err(errno), _) | (_, Err(errno)) => errno,
        }
    })
}

#[unsafe(no_mangle)]
/// Stage initial `security.*` attributes for the next `nxfs_k_create`,
/// `_mkdir`, `_mknod` or `_symlink`, which stores them in the same transaction
/// as the creation (and any ACLs from `nxfs_k_next_acls`), or drops them if it
/// fails. Replaces any previously staged list.
///
/// # Safety
/// `fs` must be valid for the call; when `count != 0`, `xattrs` must address
/// `count` readable `NxfsKXattr` entries whose name/value pointers are valid
/// for their lengths (`value` may be null when `value_len == 0`).
pub unsafe extern "C" fn nxfs_k_next_xattrs(
    fs: *mut NxfsK,
    xattrs: *const NxfsKXattr,
    count: usize,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        fs.next_xattrs.clear();
        if count == 0 {
            return 0;
        }
        if count > MAX_NEXT_XATTRS || xattrs.is_null() {
            return -EINVAL;
        }
        // SAFETY: caller provides `count` readable `NxfsKXattr` entries.
        let entries = unsafe { slice::from_raw_parts(xattrs, count) };
        let mut staged: NextXattrs = Vec::new();
        if staged.try_reserve_exact(count).is_err() {
            return -ENOMEM;
        }
        for e in entries {
            let name = match checked_bytes(e.name, e.name_len) {
                Ok(name) => name,
                Err(errno) => return errno,
            };
            if name.contains(&0) {
                return -EINVAL;
            }
            if name.len() > MAX_NAME {
                return -E2BIG;
            }
            if !name.starts_with(SECURITY_PREFIX) || name.len() <= SECURITY_PREFIX.len() {
                return -EOPNOTSUPP;
            }
            let value = if e.value_len == 0 {
                &[][..]
            } else {
                match checked_bytes(e.value, e.value_len) {
                    Ok(value) => value,
                    Err(errno) => return errno,
                }
            };
            if value.len() > XATTR_VALUE_MAX {
                return -E2BIG;
            }
            let mut name_buf = Vec::new();
            if name_buf.try_reserve_exact(name.len()).is_err() {
                return -ENOMEM;
            }
            name_buf.extend_from_slice(name);
            let mut val_buf = Vec::new();
            if val_buf.try_reserve_exact(value.len()).is_err() {
                return -ENOMEM;
            }
            val_buf.extend_from_slice(value);
            staged.push((name_buf, val_buf));
        }
        fs.next_xattrs = staged;
        0
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
/// Set one extended attribute. `flags`: `XATTR_CREATE` and `XATTR_REPLACE` as in Linux.
/// New ones only in the namespaces that the kernel guards; ACLs come with
/// `nxfs_k_next_acls`.
///
/// # Safety
/// `fs`, the `name_len`-byte `name` slice and the `len`-byte `value` slice must be valid
/// for the call; `value` may be null if `len` is 0.
pub unsafe extern "C" fn nxfs_k_setxattr(
    fs: *mut NxfsK,
    ino: u64,
    name: *const u8,
    name_len: usize,
    value: *const u8,
    len: usize,
    flags: u32,
    sec: i64,
    nsec: u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        let value = match len {
            0 => Ok(&[][..]),
            _ => checked_bytes(value, len),
        };
        let value = match value {
            Ok(value) => value,
            Err(errno) => return errno,
        };
        if !can_change_xattr(name) {
            return -EOPNOTSUPP;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.set_xattr(target, name, value, flags) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Remove one extended attribute (`-ENODATA` if absent).
///
/// # Safety
/// `fs` and the `name_len`-byte `name` slice must be valid for the call.
pub unsafe extern "C" fn nxfs_k_removexattr(
    fs: *mut NxfsK,
    ino: u64,
    name: *const u8,
    name_len: usize,
    sec: i64,
    nsec: u32,
) -> i32 {
    guarded(fs, -EIO, move || {
        let _ctx = match AllocCtxGuard::try_changing() {
            Ok(ctx) => ctx,
            Err(errno) => return errno,
        };
        let fs = match checked_mut(fs) {
            Ok(fs) => fs,
            Err(errno) => return errno,
        };
        let name = match checked_bytes(name, name_len) {
            Ok(name) => name,
            Err(errno) => return errno,
        };
        if !can_change_xattr(name) {
            return -EOPNOTSUPP;
        }
        if let Err(errno) = prepare_mutation(fs, sec, nsec) {
            return errno;
        }
        let target = match fs.volume.inode_ref(ino) {
            Ok(target) => target,
            Err(err) => return linux_errno(err),
        };
        match fs.volume.remove_xattr(target, name) {
            Ok(()) => 0,
            Err(err) => linux_errno(err),
        }
    })
}

#[unsafe(no_mangle)]
/// Blocks that writes still to come can count on (`Volume::cached_room`): the
/// shim admits dirty pages against this, `NXFS_PAGE_CHARGE` blocks for each.
/// Low while a batch is open.
///
/// # Safety
/// `fs` must be null or valid for the call.
pub unsafe extern "C" fn nxfs_k_room(fs: *mut NxfsK) -> u64 {
    guarded(fs, 0, move || match checked_ref(fs.cast_const()) {
        Ok(fs) => fs.volume.cached_room(),
        Err(_) => 0,
    })
}

/// A bad block that a call has met (`Volume::take_fault`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NxfsKFault {
    pub block: u64,
    /// It is a node of this tree; 0: data of a file.
    pub tree: u64,
    pub error: i32,
}

#[unsafe(no_mangle)]
/// The next bad block that was not given out yet: 1, or 0 if there is none.
///
/// # Safety
/// `fs` and `out` must be null or valid for the call.
pub unsafe extern "C" fn nxfs_k_take_fault(fs: *mut NxfsK, out: *mut NxfsKFault) -> i32 {
    guarded(fs, 0, move || {
        let (Ok(fs), Ok(out)) = (checked_ref(fs.cast_const()), checked_mut(out)) else {
            return 0;
        };
        // (There is one device, so never another copy: `error` is always there.)
        let Some(fault) = fs.volume.take_fault() else {
            return 0;
        };
        *out = NxfsKFault {
            block: fault.block,
            tree: fault.tree.unwrap_or(0),
            error: fault.error.map_or(0, linux_errno),
        };
        1
    })
}

#[unsafe(no_mangle)]
/// Clean nodes currently held in the node cache. Allocates nothing.
///
/// # Safety
/// `fs` must be null or valid for the call.
pub unsafe extern "C" fn nxfs_k_cache_nodes(fs: *mut NxfsK) -> usize {
    guarded_direct(fs, 0, move || match checked_mut(fs) {
        Ok(fs) => fs.volume.store.cache_nodes_mut(),
        Err(_) => 0,
    })
}

#[unsafe(no_mangle)]
/// Evict up to `nr` clean nodes from the node cache without allocating or
/// doing I/O; never drops uncommitted nodes. Writes the remaining count to
/// `*left` if non-null and returns how many were evicted.
///
/// # Safety
/// `fs` must be null or valid for the call; `left` may be null or writable.
pub unsafe extern "C" fn nxfs_k_shrink_cache(fs: *mut NxfsK, nr: usize, left: *mut usize) -> usize {
    if !left.is_null() {
        // SAFETY: caller supplied a writable `usize` output pointer.
        unsafe { *left = 0 };
    }
    guarded_direct(fs, 0, move || {
        let Ok(fs) = checked_mut(fs) else {
            return 0;
        };
        let freed = fs.volume.shrink_cache(nr);
        if !left.is_null() {
            // SAFETY: caller supplied a writable `usize` output pointer.
            unsafe { *left = fs.volume.store.cache_nodes_mut() };
        }
        freed
    })
}

/// Kernel heap allocator glue.
///
/// The C shim invokes every `nxfs_k_*` entry point inside a
/// `memalloc_nofs_save()` / `memalloc_nofs_restore()` scope and `nxfs_c_alloc`
/// also passes `GFP_NOFS | __GFP_NOWARN`, so allocations never recurse into
/// filesystem reclaim. Every allocation reachable from the read-only `nxfs_k_*`
/// entry points uses fallible primitives (`alloc::alloc::alloc` /
/// `alloc_zeroed` / `Vec::try_reserve*`) and propagates failure as
/// `NxfsError::NoMem` -> `-ENOMEM` rather than reaching the global alloc-error
/// handler (`#[panic_handler]` -> `nxfs_c_panic`).
#[cfg(all(not(test), target_os = "none"))]
struct KernelAllocator;

#[cfg(all(not(test), target_os = "none"))]
unsafe impl core::alloc::GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let size = layout.size().max(1);
        // SAFETY: the C allocator is required for every layout the engine
        // requests and receives the exact size/alignment for deallocation.
        unsafe { nxfs_c_alloc(size, layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        // SAFETY: `ptr` came from the matching C allocator with this layout.
        unsafe { nxfs_c_free(ptr, layout.size().max(1), layout.align()) }
    }
}

#[cfg(all(not(test), target_os = "none"))]
#[global_allocator]
static KERNEL_ALLOCATOR: KernelAllocator = KernelAllocator;

#[cfg(all(not(test), target_os = "none"))]
#[panic_handler]
fn panic_handler(info: &core::panic::PanicInfo<'_>) -> ! {
    // (Only the place: writing the message itself takes stack and may panic again.)
    let (file, line) = info.location().map_or(("?", 0), |l| (l.file(), l.line()));
    // SAFETY: `file` is static and the C bridge does not return.
    unsafe { nxfs_c_panic(file.as_ptr(), file.len(), line) };
    // (Never reached. objtool wants an end that it can see.)
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod fault_alloc {
    use core::alloc::{GlobalAlloc, Layout};
    use core::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};
    use std::alloc::System;
    use std::sync::{Mutex, MutexGuard};

    const MODE_PASS: usize = 0;
    const MODE_ONCE: usize = 1;
    const MODE_ALL: usize = 2;

    static OOM_LOCK: Mutex<()> = Mutex::new(());
    static TARGET_THREAD: AtomicU64 = AtomicU64::new(0);
    static FAIL_MODE: AtomicUsize = AtomicUsize::new(MODE_PASS);
    static FAIL_AFTER: AtomicIsize = AtomicIsize::new(0);
    static FAILED_COUNT: AtomicUsize = AtomicUsize::new(0);
    static LIVE_ALLOCS: AtomicIsize = AtomicIsize::new(0);

    #[inline(always)]
    fn current_tid() -> u64 {
        // SAFETY: `pthread_self` reads the calling thread id without locking
        // or heap allocation.
        unsafe { libc::pthread_self() as u64 }
    }

    #[inline(always)]
    fn is_target_thread() -> bool {
        let target = TARGET_THREAD.load(Ordering::Relaxed);
        target != 0 && current_tid() == target
    }

    #[inline]
    fn should_fail(size: usize) -> bool {
        if super::current_alloc_ctx() == super::AllocCtx::Changing
            && size <= super::NXFS_NOFAIL_MAX_ALLOC
        {
            return false;
        }
        match FAIL_MODE.load(Ordering::Relaxed) {
            MODE_PASS => false,
            MODE_ALL => {
                FAILED_COUNT.fetch_add(1, Ordering::Relaxed);
                true
            }
            MODE_ONCE if FAIL_AFTER.fetch_sub(1, Ordering::Relaxed) == 0 => {
                FAILED_COUNT.fetch_add(1, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    struct FaultAllocator;

    unsafe impl GlobalAlloc for FaultAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if is_target_thread() {
                if should_fail(layout.size()) {
                    return core::ptr::null_mut();
                }
                // SAFETY: delegates to `std::alloc::System`.
                let ptr = unsafe { System.alloc(layout) };
                if !ptr.is_null() {
                    LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                }
                return ptr;
            }
            // SAFETY: delegates to `std::alloc::System`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if is_target_thread() {
                if should_fail(layout.size()) {
                    return core::ptr::null_mut();
                }
                // SAFETY: delegates to `std::alloc::System`.
                let ptr = unsafe { System.alloc_zeroed(layout) };
                if !ptr.is_null() {
                    LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                }
                return ptr;
            }
            // SAFETY: delegates to `std::alloc::System`.
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if is_target_thread() && should_fail(new_size) {
                return core::ptr::null_mut();
            }
            // SAFETY: delegates to `std::alloc::System`.
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if is_target_thread() {
                LIVE_ALLOCS.fetch_sub(1, Ordering::Relaxed);
            }
            // SAFETY: delegates to `std::alloc::System`.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static FAULT_ALLOCATOR: FaultAllocator = FaultAllocator;

    pub(super) struct FaultSession {
        _guard: MutexGuard<'static, ()>,
    }

    impl FaultSession {
        pub(super) fn begin() -> Self {
            let guard = OOM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            FAIL_MODE.store(MODE_PASS, Ordering::Relaxed);
            FAIL_AFTER.store(0, Ordering::Relaxed);
            FAILED_COUNT.store(0, Ordering::Relaxed);
            LIVE_ALLOCS.store(0, Ordering::Relaxed);
            TARGET_THREAD.store(current_tid(), Ordering::Release);
            Self { _guard: guard }
        }

        pub(super) fn arm_once(&self, fail_at: usize) {
            FAILED_COUNT.store(0, Ordering::Relaxed);
            FAIL_AFTER.store(fail_at as isize, Ordering::Relaxed);
            FAIL_MODE.store(MODE_ONCE, Ordering::Release);
        }

        pub(super) fn arm_all(&self) {
            FAILED_COUNT.store(0, Ordering::Relaxed);
            FAIL_MODE.store(MODE_ALL, Ordering::Release);
        }

        pub(super) fn disarm(&self) -> usize {
            FAIL_MODE.store(MODE_PASS, Ordering::Release);
            FAILED_COUNT.load(Ordering::Acquire)
        }

        pub(super) fn finish(self) -> isize {
            FAIL_MODE.store(MODE_PASS, Ordering::Release);
            TARGET_THREAD.store(0, Ordering::Release);
            LIVE_ALLOCS.load(Ordering::Acquire)
        }
    }

    impl Drop for FaultSession {
        fn drop(&mut self) {
            FAIL_MODE.store(MODE_PASS, Ordering::Release);
            TARGET_THREAD.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nxfs::engine::format::{WITH_INLINE, WITH_LZ4};
    use nxfs::storage::MemoryDisk;

    use super::*;

    mod data_tests;
    mod range_tests;
    mod shrink_tests;
    mod subvol_tests;
    mod xattr_tests;

    const UUID: [u8; 16] = [0x41; 16];
    const HKEY: [u8; 16] = [0x24; 16];
    static BULK_BLOCKS: AtomicUsize = AtomicUsize::new(0);

    struct TestImage {
        disk: Mutex<MemoryDisk>,
    }

    #[derive(Clone)]
    enum WriteRecord {
        Block(u64, Box<[u8; nxfs::BLOCK_SIZE]>),
        Blocks(u64, Vec<u8>),
        Flush,
    }

    #[derive(Clone, Default)]
    struct WriteHookState {
        write_block_calls: usize,
        write_blocks_calls: usize,
        write_blocks_total: usize,
        flush_calls: usize,
        discard_calls: usize,
        discard_blocks_total: u64,
        fail_write_after: Option<usize>,
        fail_write_err: i32,
        fail_flush_after: Option<usize>,
        fail_flush_err: i32,
        fail_discard_err: Option<i32>,
        record_writes: bool,
        write_log: Vec<WriteRecord>,
    }

    std::thread_local! {
        static WRITE_HOOK: core::cell::RefCell<WriteHookState> =
            core::cell::RefCell::new(WriteHookState::default());
    }

    fn reset_write_hook() {
        WRITE_HOOK.with(|s| *s.borrow_mut() = WriteHookState::default());
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_read_block(dev: *mut c_void, block: u64, buf: *mut u8) -> i32 {
        if dev.is_null() || buf.is_null() {
            return -EINVAL;
        }
        EARLY.with_borrow_mut(|e| {
            if let Some((_, read)) = e {
                read.push(block);
            }
        });
        // SAFETY: host tests retain the boxed image until after `NxfsK` is
        // unmounted; `buf` points at the engine's 4 KiB block scratch.
        let image = unsafe { &*(dev as *const TestImage) };
        let out = unsafe { &mut *(buf as *mut [u8; nxfs::BLOCK_SIZE]) };
        match image.disk.lock().unwrap().read_block(block, out) {
            Ok(()) => 0,
            Err(errno) => -errno,
        }
    }

    thread_local! {
        /// Blocks announced and blocks read one by one, while a test asks.
        static EARLY: core::cell::RefCell<Option<(Vec<u64>, Vec<u64>)>> =
            const { core::cell::RefCell::new(None) };
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_read_early(_dev: *mut c_void, block: u64) {
        EARLY.with_borrow_mut(|e| {
            if let Some((early, _)) = e {
                early.push(block);
            }
        });
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_read_blocks(
        dev: *mut c_void,
        start: u64,
        count: usize,
        buf: *mut u8,
    ) -> i32 {
        if dev.is_null() || buf.is_null() {
            return -EINVAL;
        }
        let Some(len) = count.checked_mul(nxfs::BLOCK_SIZE) else {
            return -EINVAL;
        };
        // SAFETY: the test C caller passes one writable `count * BLOCK_SIZE`
        // buffer and the image remains mounted for the call.
        let image = unsafe { &*(dev as *const TestImage) };
        let out = unsafe { slice::from_raw_parts_mut(buf, len) };
        match image.disk.lock().unwrap().read_blocks(start, out) {
            Ok(()) => {
                BULK_BLOCKS.fetch_add(count, Ordering::Relaxed);
                0
            }
            Err(errno) => -errno,
        }
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_write_block(
        dev: *mut c_void,
        block: u64,
        buf: *const u8,
        flags: u32,
    ) -> i32 {
        if dev.is_null() || buf.is_null() || (flags & !1) != 0 {
            return -EINVAL;
        }
        let injected = WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.write_block_calls += 1;
            if let Some(left) = st.fail_write_after.as_mut() {
                if *left == 0 {
                    return Some(st.fail_write_err);
                }
                *left -= 1;
            }
            None
        });
        if let Some(err) = injected {
            return err;
        }
        // SAFETY: host tests retain `dev` and pass one readable 4 KiB block.
        let image = unsafe { &*(dev as *const TestImage) };
        let src = unsafe { &*(buf as *const [u8; nxfs::BLOCK_SIZE]) };
        match image.disk.lock().unwrap().write_block(block, src) {
            Ok(()) => {
                WRITE_HOOK.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.record_writes {
                        st.write_log.push(WriteRecord::Block(block, Box::new(*src)));
                    }
                });
                0
            }
            Err(errno) => -errno,
        }
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_write_blocks(
        dev: *mut c_void,
        start: u64,
        count: usize,
        buf: *const u8,
        flags: u32,
    ) -> i32 {
        if dev.is_null() || buf.is_null() || (flags & !1) != 0 {
            return -EINVAL;
        }
        let Some(len) = count.checked_mul(nxfs::BLOCK_SIZE) else {
            return -EINVAL;
        };
        let injected = WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.write_blocks_calls += 1;
            if let Some(left) = st.fail_write_after.as_mut() {
                if *left == 0 {
                    return Some(st.fail_write_err);
                }
                *left -= 1;
            }
            st.write_blocks_total += count;
            None
        });
        if let Some(err) = injected {
            return err;
        }
        // SAFETY: host tests retain `dev` and pass `count * BLOCK_SIZE` readable bytes.
        let image = unsafe { &*(dev as *const TestImage) };
        let src = unsafe { slice::from_raw_parts(buf, len) };
        match image.disk.lock().unwrap().write_blocks(start, src) {
            Ok(()) => {
                WRITE_HOOK.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.record_writes {
                        st.write_log.push(WriteRecord::Blocks(start, src.to_vec()));
                    }
                });
                0
            }
            Err(errno) => -errno,
        }
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_flush(dev: *mut c_void) -> i32 {
        if dev.is_null() {
            return -EINVAL;
        }
        let injected = WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.flush_calls += 1;
            if let Some(left) = st.fail_flush_after.as_mut() {
                if *left == 0 {
                    return Some(st.fail_flush_err);
                }
                *left -= 1;
            }
            None
        });
        if let Some(err) = injected {
            return err;
        }
        // SAFETY: host tests retain `dev` for the call.
        let image = unsafe { &*(dev as *const TestImage) };
        match image.disk.lock().unwrap().flush() {
            Ok(()) => {
                WRITE_HOOK.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.record_writes {
                        st.write_log.push(WriteRecord::Flush);
                    }
                });
                0
            }
            Err(errno) => -errno,
        }
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn nxfs_c_discard(dev: *mut c_void, start: u64, count: u64) -> i32 {
        if dev.is_null() {
            return -EINVAL;
        }
        let injected = WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.discard_calls += 1;
            if let Some(err) = st.fail_discard_err {
                return Some(err);
            }
            st.discard_blocks_total = st.discard_blocks_total.saturating_add(count);
            None
        });
        if let Some(err) = injected {
            return err;
        }
        // SAFETY: host tests retain `dev` for the call.
        let image = unsafe { &*(dev as *const TestImage) };
        match image.disk.lock().unwrap().discard(start, count) {
            Ok(()) => 0,
            Err(errno) => -errno,
        }
    }

    fn image() -> (Box<TestImage>, u64) {
        let mut volume = Volume::format_features(
            MemoryDisk::new(32_768),
            UUID,
            HKEY,
            (1000, 0),
            32_768,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        let root = volume.root().unwrap();
        for i in 0..1000u32 {
            let name = alloc::format!("f{i:04}");
            volume.create(root, name.as_bytes(), 0o644).unwrap();
        }

        let inline = volume.create(root, b"inline", 0o644).unwrap();
        volume.write_at(inline, 0, b"small inline payload").unwrap();

        let extent = volume.create(root, b"extents", 0o644).unwrap();
        let first: Vec<u8> = (0..2 * nxfs::BLOCK_SIZE)
            .map(|i| (i as u8).wrapping_mul(3))
            .collect();
        let second: Vec<u8> = (0..2 * nxfs::BLOCK_SIZE)
            .map(|i| 0xff - (i % 251) as u8)
            .collect();
        volume.write_at(extent, 0, &first).unwrap();
        volume
            .write_at(extent, first.len() as u64, &second)
            .unwrap();

        let compressed = volume.create(root, b"compressed", 0o644).unwrap();
        volume.set_compression(compressed, true).unwrap();
        let compressed_data = alloc::vec![0x5a; 3 * nxfs::BLOCK_SIZE];
        volume.write_at(compressed, 0, &compressed_data).unwrap();

        volume.symlink(root, b"link", b"extents").unwrap();
        let disk = volume.unmount().unwrap();
        let nblocks = disk.total_blocks();
        (
            Box::new(TestImage {
                disk: Mutex::new(disk),
            }),
            nblocks,
        )
    }

    unsafe fn mount(image: &mut Box<TestImage>, nblocks: u64) -> *mut NxfsK {
        let dev = (&mut **image as *mut TestImage).cast();
        let mut fs = ptr::null_mut();
        assert_eq!(unsafe { nxfs_k_mount(dev, nblocks, &mut fs) }, 0);
        assert!(!fs.is_null());
        fs
    }

    /// Return `(stack_addr, caller_sp)` for this thread.
    #[inline(never)]
    unsafe fn stack_region() -> (usize, usize) {
        let mut marker = 0u8;
        let sp = (&raw mut marker) as usize;
        // SAFETY: these pthread APIs fill a local attribute object for the
        // calling thread and destroy it before returning.
        unsafe {
            let mut attr: libc::pthread_attr_t = core::mem::zeroed();
            assert_eq!(libc::pthread_getattr_np(libc::pthread_self(), &mut attr), 0);
            let mut base: *mut c_void = ptr::null_mut();
            let mut size = 0;
            assert_eq!(libc::pthread_attr_getstack(&attr, &mut base, &mut size), 0);
            libc::pthread_attr_destroy(&mut attr);
            assert!(sp > base as usize);
            assert!(sp < base as usize + size);
            (base as usize, sp)
        }
    }

    #[inline(never)]
    fn measure_here<R>(base: usize, f: impl FnOnce() -> R) -> (R, usize) {
        const MARGIN_BOTTOM: usize = 32 * 1024;
        const MARGIN_TOP: usize = 512;
        let low = base + MARGIN_BOTTOM;
        let mut marker = 0u8;
        let high = (&raw mut marker) as usize - MARGIN_TOP;
        assert!(high > low);
        // SAFETY: `[low, high)` is the unused lower part of the current
        // thread stack, below this frame and above the guard/margin.
        unsafe {
            let mut p = high as *mut u8;
            while p as usize > low {
                p = p.sub(1);
                ptr::write_volatile(p, 0xa5);
            }
        }
        let result = std::hint::black_box(f());
        let mut lowest = high;
        // SAFETY: the painted region remains mapped for the readback pass.
        unsafe {
            let mut p = low as *const u8;
            while (p as usize) < high {
                if ptr::read_volatile(p) != 0xa5 {
                    lowest = p as usize;
                    break;
                }
                p = p.add(1);
            }
        }
        (result, high.saturating_sub(lowest))
    }

    fn lookup(fs: *mut NxfsK, dir: u64, name: &[u8]) -> NxfsKAttr {
        let mut attr = NxfsKAttr::default();
        assert_eq!(
            unsafe { nxfs_k_lookup(fs, dir, name.as_ptr(), name.len(), &mut attr,) },
            0
        );
        attr
    }

    struct DirContext {
        names: Vec<(u64, Vec<u8>, u8)>,
        next: u64,
    }

    unsafe extern "C" fn collect_dir(
        ctx: *mut c_void,
        ino: u64,
        name: *const u8,
        name_len: usize,
        file_type: u8,
        next: u64,
    ) -> i32 {
        // SAFETY: the callback receives a live `DirContext` for one readdir
        // call and a name pointer valid until it returns.
        let ctx = unsafe { &mut *(ctx as *mut DirContext) };
        let name = unsafe { slice::from_raw_parts(name, name_len) }.to_vec();
        ctx.names.push((ino, name, file_type));
        ctx.next = next;
        1
    }

    #[test]
    fn a_bad_block_is_named_once() {
        let (mut image, nblocks) = image();
        let fs = unsafe { mount(&mut image, nblocks) };
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
        let extent = lookup(fs, root.ino, b"extents");
        let mut fault = NxfsKFault::default();
        assert_eq!(unsafe { nxfs_k_take_fault(fs, &mut fault) }, 0);
        assert_eq!(unsafe { nxfs_k_take_fault(ptr::null_mut(), &mut fault) }, 0);
        assert_eq!(unsafe { nxfs_k_take_fault(fs, ptr::null_mut()) }, 0);

        let first: Vec<u8> = (0..nxfs::BLOCK_SIZE)
            .map(|i| (i as u8).wrapping_mul(3))
            .collect();
        let mut b = [0; nxfs::BLOCK_SIZE];
        let bad = {
            let mut disk = image.disk.lock().unwrap();
            let mut is_first = |&at: &u64| disk.read_block(at, &mut b).is_ok() && b[..] == first;
            let bad = (0..nblocks).find(&mut is_first).unwrap();
            b[9] ^= 1;
            disk.write_block(bad, &b).unwrap();
            bad
        };
        let mut got = [0; 10];
        for told in [1, 0] {
            let n = unsafe { nxfs_k_read(fs, extent.ino, 0, got.as_mut_ptr(), got.len()) };
            assert_eq!(n, -117);
            assert_eq!(unsafe { nxfs_k_take_fault(fs, &mut fault) }, told);
        }
        let want = NxfsKFault {
            block: bad,
            tree: 0,
            error: -117,
        };
        assert_eq!(fault, want);
        unsafe { nxfs_k_umount(fs) };
    }

    #[test]
    fn extern_api_read_only_operations() {
        assert_eq!(core::mem::size_of::<NxfsKAttr>(), 120);
        assert_eq!(core::mem::size_of::<NxfsKStatfs>(), 48);
        assert_eq!(core::mem::size_of::<NxfsKFault>(), 24);
        let (mut image, nblocks) = image();
        let fs = unsafe { mount(&mut image, nblocks) };
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
        assert_ne!(root.mode & 0o170000, 0);

        let mut stat = NxfsKStatfs::default();
        assert_eq!(unsafe { nxfs_k_statfs(fs, &mut stat) }, 0);
        let mut uuid = [0; 16];
        assert_eq!(unsafe { nxfs_k_public_uuid(fs, &mut uuid) }, 0);
        // SAFETY: `fs` is the handle of the mount above.
        assert_eq!(uuid, unsafe { &*fs }.volume.public_uuid());
        assert_ne!(uuid, [0; 16]);
        assert!(stat.total_blocks < nblocks);
        assert_eq!(stat.block_size, nxfs::BLOCK_SIZE as u32);
        assert!(stat.free_blocks <= stat.total_blocks);

        let inline = lookup(fs, root.ino, b"inline");
        assert_eq!(inline.size, 20);
        assert_eq!(inline.blocks, 1);
        assert_eq!(inline.btime_sec, 1000);
        assert_eq!(inline.btime_nsec, 0);
        assert_eq!(inline.flags & INODE_COMPRESS, 0);
        // Empty regular file still reports 0 blocks; only non-empty 0-block regular files report 1.
        let empty = lookup(fs, root.ino, b"f0000");
        assert_eq!(empty.size, 0);
        assert_eq!(empty.blocks, 0);
        let mut empty_ga = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_getattr(fs, inline.ino, &mut empty_ga) }, 0);
        assert_eq!(empty_ga.blocks, 1);
        let extent = lookup(fs, root.ino, b"extents");
        assert_eq!(extent.size, 4 * nxfs::BLOCK_SIZE as u64);
        assert_eq!(extent.blocks, 32);
        let compressed = lookup(fs, root.ino, b"compressed");
        assert_eq!(compressed.size, 3 * nxfs::BLOCK_SIZE as u64);
        assert_eq!(compressed.flags & INODE_COMPRESS, INODE_COMPRESS);
        let link = lookup(fs, root.ino, b"link");

        let mut got_attr = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_getattr(fs, extent.ino, &mut got_attr) }, 0);
        assert_eq!(got_attr, extent);

        let mut got = alloc::vec![0; 4 * nxfs::BLOCK_SIZE];
        BULK_BLOCKS.store(0, Ordering::Relaxed);
        assert_eq!(
            unsafe { nxfs_k_read(fs, extent.ino, 0, got.as_mut_ptr(), got.len()) },
            got.len() as isize
        );
        let first: Vec<u8> = (0..2 * nxfs::BLOCK_SIZE)
            .map(|i| (i as u8).wrapping_mul(3))
            .collect();
        let second: Vec<u8> = (0..2 * nxfs::BLOCK_SIZE)
            .map(|i| 0xff - (i % 251) as u8)
            .collect();
        assert_eq!(got[..first.len()], first);
        assert_eq!(got[first.len()..], second);
        assert!(
            BULK_BLOCKS.load(Ordering::Relaxed) >= 4,
            "read API did not use BlockDevice::read_blocks"
        );

        let mut inline_data = [0u8; 64];
        assert_eq!(
            unsafe {
                nxfs_k_read(
                    fs,
                    inline.ino,
                    0,
                    inline_data.as_mut_ptr(),
                    inline_data.len(),
                )
            },
            20
        );
        assert_eq!(&inline_data[..20], b"small inline payload");

        let mut compressed_data = alloc::vec![0; 3 * nxfs::BLOCK_SIZE];
        assert_eq!(
            unsafe {
                nxfs_k_read(
                    fs,
                    compressed.ino,
                    0,
                    compressed_data.as_mut_ptr(),
                    compressed_data.len(),
                )
            },
            compressed_data.len() as isize
        );
        assert!(compressed_data.iter().all(|&byte| byte == 0x5a));

        let mut target = [0u8; 32];
        assert_eq!(
            unsafe { nxfs_k_readlink(fs, link.ino, target.as_mut_ptr(), target.len()) },
            7
        );
        assert_eq!(&target[..7], b"extents");

        let mut dir = DirContext {
            names: Vec::new(),
            next: 0,
        };
        let mut cookie = 0;
        loop {
            let before = dir.names.len();
            let emitted = unsafe {
                nxfs_k_readdir(
                    fs,
                    root.ino,
                    cookie,
                    Some(collect_dir),
                    (&mut dir as *mut DirContext).cast(),
                )
            };
            assert!(emitted >= 0);
            if emitted == 0 {
                break;
            }
            assert_eq!(dir.names.len() - before, emitted as usize);
            cookie = dir.next;
        }
        let names: BTreeSet<Vec<u8>> = dir.names.iter().map(|(_, name, _)| name.clone()).collect();
        for i in 0..1000u32 {
            assert!(names.contains(alloc::format!("f{i:04}").as_bytes()));
        }
        assert!(names.contains(b"inline".as_slice()));
        assert!(names.contains(b"extents".as_slice()));
        assert!(names.contains(b"compressed".as_slice()));
        assert!(names.contains(b"link".as_slice()));

        let mut missing = NxfsKAttr::default();
        assert_eq!(
            unsafe { nxfs_k_lookup(fs, root.ino, b"missing".as_ptr(), 7, &mut missing) },
            -2
        );
        assert_eq!(
            unsafe {
                nxfs_k_write(
                    fs,
                    inline.ino,
                    0,
                    inline_data.as_ptr(),
                    1,
                    ptr::null(),
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                )
            },
            -EROFS
        );

        unsafe { nxfs_k_umount(fs) };
    }

    #[test]
    fn exported_calls_fit_kernel_stack_budgets() {
        let stack_size = if cfg!(debug_assertions) {
            2 * 1024 * 1024
        } else {
            512 * 1024
        };
        let (rows, limits) = std::thread::Builder::new()
            .name("nxfs-k-stack".into())
            .stack_size(stack_size)
            .spawn(|| {
                let (mut image, nblocks) = image();
                let (base, _) = unsafe { stack_region() };
                let mut rows = Vec::new();

                let (fs, peak) = measure_here(base, || {
                    let dev = (&mut *image as *mut TestImage).cast();
                    let mut fs = ptr::null_mut();
                    assert_eq!(unsafe { nxfs_k_mount(dev, nblocks, &mut fs) }, 0);
                    fs
                });
                rows.push(("mount", peak));

                let mut root = NxfsKAttr::default();
                let (_, peak) = measure_here(base, || unsafe { nxfs_k_root(fs, &mut root) });
                rows.push(("root", peak));

                let mut stat = NxfsKStatfs::default();
                let (_, peak) = measure_here(base, || unsafe { nxfs_k_statfs(fs, &mut stat) });
                rows.push(("statfs", peak));

                let mut attr = NxfsKAttr::default();
                let (_, peak) = measure_here(base, || unsafe {
                    nxfs_k_lookup(fs, root.ino, b"extents".as_ptr(), 7, &mut attr)
                });
                rows.push(("lookup", peak));
                let mut got_attr = NxfsKAttr::default();
                let (_, peak) = measure_here(base, || unsafe {
                    nxfs_k_getattr(fs, attr.ino, &mut got_attr)
                });
                rows.push(("getattr", peak));

                let mut dir = DirContext {
                    names: Vec::new(),
                    next: 0,
                };
                let (_, peak) = measure_here(base, || unsafe {
                    nxfs_k_readdir(
                        fs,
                        root.ino,
                        0,
                        Some(collect_dir),
                        (&mut dir as *mut DirContext).cast(),
                    )
                });
                rows.push(("readdir", peak));

                let mut data = alloc::vec![0; 3000];
                let (_, peak) = measure_here(base, || unsafe {
                    nxfs_k_read(fs, attr.ino, 0, data.as_mut_ptr(), data.len())
                });
                rows.push(("read", peak));

                let link = unsafe {
                    let mut out = NxfsKAttr::default();
                    assert_eq!(
                        nxfs_k_lookup(fs, root.ino, b"link".as_ptr(), 4, &mut out),
                        0
                    );
                    out
                };
                let mut target = [0u8; 32];
                let (_, peak) = measure_here(base, || unsafe {
                    nxfs_k_readlink(fs, link.ino, target.as_mut_ptr(), target.len())
                });
                rows.push(("readlink", peak));

                unsafe { nxfs_k_umount(fs) };

                let (mut ximg, xnblocks) = xattr_image();
                let xfs = unsafe { mount(&mut ximg, xnblocks) };
                let mut xroot = NxfsKAttr::default();
                assert_eq!(unsafe { nxfs_k_root(xfs, &mut xroot) }, 0);
                let xfile = lookup(xfs, xroot.ino, b"file");
                let mut xbuf = alloc::vec![0u8; 65_536];
                let (gn, peak) = measure_here(base, || unsafe {
                    nxfs_k_getxattr(
                        xfs,
                        xfile.ino,
                        b"user.large_64k".as_ptr(),
                        b"user.large_64k".len(),
                        xbuf.as_mut_ptr(),
                        xbuf.len(),
                    )
                });
                assert_eq!(gn, 65_536);
                rows.push(("getxattr", peak));
                let (ln, peak) = measure_here(base, || unsafe {
                    nxfs_k_listxattr(xfs, xfile.ino, xbuf.as_mut_ptr(), xbuf.len(), 1)
                });
                assert!(ln > 0);
                rows.push(("listxattr", peak));
                unsafe { nxfs_k_umount(xfs) };
                (
                    rows,
                    if cfg!(debug_assertions) {
                        128 * 1024
                    } else {
                        8 * 1024
                    },
                )
            })
            .unwrap()
            .join()
            .unwrap();
        for (operation, peak) in rows {
            std::println!("NXFS_K_STACK {operation:<10} peak={peak:>5} B");
            let limit = if operation == "mount" && !cfg!(debug_assertions) {
                12 * 1024
            } else {
                limits
            };
            assert!(peak <= limit, "{operation}: {peak} B > {limit} B");
        }
    }

    fn xattr_image() -> (Box<TestImage>, u64) {
        let mut volume = Volume::format_features(
            MemoryDisk::new(32_768),
            UUID,
            HKEY,
            (2000, 0),
            32_768,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        let root = volume.root().unwrap();
        volume
            .set_xattr(root, b"user.root_attr", b"root-val", 0)
            .unwrap();
        volume
            .set_xattr(root, b"nex.sys.root", b"nex-root", 0)
            .unwrap();

        let file = volume.create(root, b"file", 0o644).unwrap();
        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let inline_max = alloc::vec![0x3c; 1024];
        let extent_min = alloc::vec![0x7e; 1025];
        let large_4k: Vec<u8> = (0..4096usize)
            .map(|i| (i.wrapping_mul(29) ^ 0x55) as u8)
            .collect();
        let large_64k: Vec<u8> = (0..65_536usize)
            .map(|i| (i.wrapping_mul(131).wrapping_add(i >> 8)) as u8)
            .collect();
        let nex_large: Vec<u8> = (0..5000usize).map(|i| (i % 251) as u8).collect();
        let raw_acl: [u8; 28] = [
            2, 0, 0, 0, 1, 0, 6, 0, 0xff, 0xff, 0xff, 0xff, 4, 0, 4, 0, 0xff, 0xff, 0xff, 0xff, 32,
            0, 4, 0, 0xff, 0xff, 0xff, 0xff,
        ];

        volume.set_xattr(file, b"user.empty", b"", 0).unwrap();
        volume
            .set_xattr(file, b"user.inline", b"inline-value", 0)
            .unwrap();
        volume
            .set_xattr(file, b"user.binary", &all_bytes, 0)
            .unwrap();
        volume
            .set_xattr(file, b"user.inline_max", &inline_max, 0)
            .unwrap();
        volume
            .set_xattr(file, b"user.extent_min", &extent_min, 0)
            .unwrap();
        volume
            .set_xattr(file, b"user.large_4k", &large_4k, 0)
            .unwrap();
        volume
            .set_xattr(file, b"user.large_64k", &large_64k, 0)
            .unwrap();
        volume
            .set_xattr(file, b"trusted.secret", b"trusted-payload", 0)
            .unwrap();
        volume
            .set_xattr(file, b"security.nxfs_label", b"sec-payload", 0)
            .unwrap();
        volume
            .set_xattr(file, b"system.posix_acl_access", &raw_acl, 0)
            .unwrap();
        volume
            .set_xattr(file, b"system.other", b"nobody checks it", 0)
            .unwrap();
        volume
            .set_xattr(file, b"nex.sys.tag", b"nex-sys-val", 0)
            .unwrap();
        volume
            .set_xattr(file, b"nex.prov.digest", &[0xab; 32], 0)
            .unwrap();
        volume
            .set_xattr(file, b"nex.idx.blob", &nex_large, 0)
            .unwrap();

        let dir = volume.mkdir(root, b"dir", 0o755).unwrap();
        volume
            .set_xattr(dir, b"user.dir_attr", b"dir-user", 0)
            .unwrap();
        volume
            .set_xattr(dir, b"trusted.dir_t", b"dir-trusted", 0)
            .unwrap();
        volume
            .set_xattr(dir, b"security.dir_s", b"dir-security", 0)
            .unwrap();
        volume
            .set_xattr(dir, b"nex.sys.dir", b"dir-nex", 0)
            .unwrap();

        let link = volume.symlink(root, b"sym", b"file").unwrap();
        volume
            .set_xattr(link, b"trusted.link_t", b"link-trusted", 0)
            .unwrap();
        volume
            .set_xattr(link, b"security.link_s", b"link-security", 0)
            .unwrap();
        volume
            .set_xattr(link, b"nex.prov.link", b"link-nex", 0)
            .unwrap();

        let _empty = volume.create(root, b"no_xattrs", 0o644).unwrap();

        let many = volume.create(root, b"many", 0o644).unwrap();
        for i in 0..80u32 {
            let prefix = match i % 4 {
                0 => "user",
                1 => "trusted",
                2 => "security",
                _ => "nex.sys",
            };
            let name = alloc::format!("{prefix}.k{i:03}");
            let val = alloc::format!("val-{i:03}");
            volume
                .set_xattr(many, name.as_bytes(), val.as_bytes(), 0)
                .unwrap();
        }

        let disk = volume.unmount().unwrap();
        let nblocks = disk.total_blocks();
        (
            Box::new(TestImage {
                disk: Mutex::new(disk),
            }),
            nblocks,
        )
    }

    fn parse_nul_list(buf: &[u8]) -> BTreeSet<Vec<u8>> {
        if buf.is_empty() {
            return BTreeSet::new();
        }
        assert_eq!(buf.last(), Some(&0), "listxattr output must end with NUL");
        buf[..buf.len() - 1]
            .split(|&b| b == 0)
            .map(|s| s.to_vec())
            .collect()
    }

    #[test]
    fn xattr_read_only_operations() {
        const ENODATA: isize = 61;
        const E2BIG: isize = 7;

        let (mut image, nblocks) = xattr_image();
        let fs = unsafe { mount(&mut image, nblocks) };
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);

        let file = lookup(fs, root.ino, b"file");
        let dir = lookup(fs, root.ino, b"dir");
        let sym = lookup(fs, root.ino, b"sym");
        let no_xattrs = lookup(fs, root.ino, b"no_xattrs");
        let many = lookup(fs, root.ino, b"many");

        // File with no xattrs: size query and buffer read return 0, getxattr returns -ENODATA.
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, no_xattrs.ino, ptr::null_mut(), 0, 1) },
            0
        );
        let mut small = [0u8; 32];
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, no_xattrs.ino, small.as_mut_ptr(), small.len(), 1) },
            0
        );
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    no_xattrs.ino,
                    b"user.missing".as_ptr(),
                    b"user.missing".len(),
                    ptr::null_mut(),
                    0,
                )
            },
            -ENODATA
        );

        // Verify all namespaces and value sizes on `file`.
        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let inline_max = alloc::vec![0x3c; 1024];
        let extent_min = alloc::vec![0x7e; 1025];
        let large_4k: Vec<u8> = (0..4096usize)
            .map(|i| (i.wrapping_mul(29) ^ 0x55) as u8)
            .collect();
        let large_64k: Vec<u8> = (0..65_536usize)
            .map(|i| (i.wrapping_mul(131).wrapping_add(i >> 8)) as u8)
            .collect();
        let nex_large: Vec<u8> = (0..5000usize).map(|i| (i % 251) as u8).collect();
        let raw_acl: [u8; 28] = [
            2, 0, 0, 0, 1, 0, 6, 0, 0xff, 0xff, 0xff, 0xff, 4, 0, 4, 0, 0xff, 0xff, 0xff, 0xff, 32,
            0, 4, 0, 0xff, 0xff, 0xff, 0xff,
        ];

        let expected: [(&[u8], &[u8]); 13] = [
            (b"user.empty", b""),
            (b"user.inline", b"inline-value"),
            (b"user.binary", &all_bytes),
            (b"user.inline_max", &inline_max),
            (b"user.extent_min", &extent_min),
            (b"user.large_4k", &large_4k),
            (b"user.large_64k", &large_64k),
            (b"trusted.secret", b"trusted-payload"),
            (b"security.nxfs_label", b"sec-payload"),
            (b"system.posix_acl_access", &raw_acl),
            (b"nex.sys.tag", b"nex-sys-val"),
            (b"nex.prov.digest", &[0xab; 32]),
            (b"nex.idx.blob", &nex_large),
        ];

        // listxattr on `file`: size query, ERANGE, exact buffer.
        let need = unsafe { nxfs_k_listxattr(fs, file.ino, ptr::null_mut(), 0, 1) };
        assert!(need > 0);
        let mut short_list = alloc::vec![0u8; need as usize - 1];
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, file.ino, short_list.as_mut_ptr(), short_list.len(), 1) },
            -ERANGE as isize
        );
        let mut list_buf = alloc::vec![0u8; need as usize];
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, file.ino, list_buf.as_mut_ptr(), list_buf.len(), 1) },
            need
        );
        let got_names = parse_nul_list(&list_buf);
        let want_names: BTreeSet<Vec<u8>> = expected.iter().map(|(k, _)| k.to_vec()).collect();
        assert_eq!(got_names, want_names);

        // Without the right to them, the names of the administrator stay hidden. An
        // unknown `system.*` name is hidden from all, and cannot be read.
        let need = unsafe { nxfs_k_listxattr(fs, file.ino, ptr::null_mut(), 0, 0) };
        let mut list_buf = alloc::vec![0u8; need as usize];
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, file.ino, list_buf.as_mut_ptr(), list_buf.len(), 0) },
            need
        );
        let mut user_names = want_names;
        assert!(user_names.remove(b"trusted.secret".as_slice()));
        assert_eq!(parse_nul_list(&list_buf), user_names);
        let other = b"system.other";
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    other.as_ptr(),
                    other.len(),
                    ptr::null_mut(),
                    0,
                )
            },
            -EOPNOTSUPP as isize
        );

        // getxattr on every attribute of `file`: size 0, ERANGE, exact read.
        for (name, want) in expected {
            let sz = unsafe {
                nxfs_k_getxattr(fs, file.ino, name.as_ptr(), name.len(), ptr::null_mut(), 0)
            };
            assert_eq!(sz, want.len() as isize, "size query for {name:?}");
            if want.len() > 1 {
                let mut too_small = alloc::vec![0u8; want.len() - 1];
                assert_eq!(
                    unsafe {
                        nxfs_k_getxattr(
                            fs,
                            file.ino,
                            name.as_ptr(),
                            name.len(),
                            too_small.as_mut_ptr(),
                            too_small.len(),
                        )
                    },
                    -ERANGE as isize,
                    "ERANGE for {name:?}"
                );
            }
            let mut buf = alloc::vec![0u8; want.len().max(1)];
            let got = unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    name.as_ptr(),
                    name.len(),
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            };
            assert_eq!(got, want.len() as isize, "read for {name:?}");
            assert_eq!(&buf[..want.len()], want, "value mismatch for {name:?}");
        }

        // Directory and symlink xattrs (including trusted.*, security.*, nex.*).
        for (ino, name, want) in [
            (
                root.ino,
                b"user.root_attr".as_slice(),
                b"root-val".as_slice(),
            ),
            (root.ino, b"nex.sys.root", b"nex-root"),
            (dir.ino, b"user.dir_attr", b"dir-user"),
            (dir.ino, b"trusted.dir_t", b"dir-trusted"),
            (dir.ino, b"security.dir_s", b"dir-security"),
            (dir.ino, b"nex.sys.dir", b"dir-nex"),
            (sym.ino, b"trusted.link_t", b"link-trusted"),
            (sym.ino, b"security.link_s", b"link-security"),
            (sym.ino, b"nex.prov.link", b"link-nex"),
        ] {
            let mut buf = [0u8; 64];
            let got = unsafe {
                nxfs_k_getxattr(
                    fs,
                    ino,
                    name.as_ptr(),
                    name.len(),
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            };
            assert_eq!(got, want.len() as isize);
            assert_eq!(&buf[..want.len()], want);
        }

        // Many xattrs (80 names across 4 namespaces).
        let many_need = unsafe { nxfs_k_listxattr(fs, many.ino, ptr::null_mut(), 0, 1) };
        assert!(many_need > 0);
        let mut many_short = alloc::vec![0u8; many_need as usize - 1];
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, many.ino, many_short.as_mut_ptr(), many_short.len(), 1) },
            -ERANGE as isize
        );
        let mut many_buf = alloc::vec![0u8; many_need as usize];
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, many.ino, many_buf.as_mut_ptr(), many_buf.len(), 1) },
            many_need
        );
        let many_names = parse_nul_list(&many_buf);
        assert_eq!(many_names.len(), 80);
        for i in 0..80u32 {
            let prefix = match i % 4 {
                0 => "user",
                1 => "trusted",
                2 => "security",
                _ => "nex.sys",
            };
            let name = alloc::format!("{prefix}.k{i:03}");
            let want = alloc::format!("val-{i:03}");
            assert!(many_names.contains(name.as_bytes()));
            let mut buf = [0u8; 32];
            let got = unsafe {
                nxfs_k_getxattr(
                    fs,
                    many.ino,
                    name.as_ptr(),
                    name.len(),
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            };
            assert_eq!(got, want.len() as isize);
            assert_eq!(&buf[..want.len()], want.as_bytes());
        }

        // Error cases: missing attr, invalid pointers/sizes, empty/NUL/oversize name, bad ino.
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    b"user.nope".as_ptr(),
                    b"user.nope".len(),
                    small.as_mut_ptr(),
                    small.len(),
                )
            },
            -ENODATA
        );
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    ptr::null_mut(),
                    file.ino,
                    b"user.inline".as_ptr(),
                    b"user.inline".len(),
                    small.as_mut_ptr(),
                    small.len(),
                )
            },
            -EINVAL as isize
        );
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    ptr::null(),
                    4,
                    small.as_mut_ptr(),
                    small.len(),
                )
            },
            -EINVAL as isize
        );
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    b"user.inline".as_ptr(),
                    b"user.inline".len(),
                    ptr::null_mut(),
                    16,
                )
            },
            -EINVAL as isize
        );
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, file.ino, ptr::null_mut(), 16, 1) },
            -EINVAL as isize
        );
        assert_eq!(
            unsafe { nxfs_k_listxattr(ptr::null_mut(), file.ino, ptr::null_mut(), 0, 1) },
            -EINVAL as isize
        );
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    b"".as_ptr(),
                    0,
                    small.as_mut_ptr(),
                    small.len(),
                )
            },
            -EINVAL as isize
        );
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    b"user.a\0b".as_ptr(),
                    8,
                    small.as_mut_ptr(),
                    small.len(),
                )
            },
            -EINVAL as isize
        );
        let long_name = alloc::vec![b'a'; 256];
        assert_eq!(
            unsafe {
                nxfs_k_getxattr(
                    fs,
                    file.ino,
                    long_name.as_ptr(),
                    long_name.len(),
                    small.as_mut_ptr(),
                    small.len(),
                )
            },
            -E2BIG
        );
        assert_eq!(
            unsafe { nxfs_k_listxattr(fs, 999_999, ptr::null_mut(), 0, 1) },
            -2
        );

        unsafe { nxfs_k_umount(fs) };
    }

    #[test]
    #[ignore = "reads fixtures from NXFS_UNCLEAN_MANIFEST; invoked by run-unclean.sh"]
    fn unclean_fixtures_match_generation() {
        let manifest_path =
            std::env::var("NXFS_UNCLEAN_MANIFEST").expect("set NXFS_UNCLEAN_MANIFEST to plan.tsv");
        let content = std::fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("read {manifest_path}: {e}"));
        let mut checked = 0usize;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            assert!(
                cols.len() >= 2,
                "malformed manifest row (need id and image path): {line}"
            );
            let id = cols[0];
            let img_path = cols[1];
            let bytes = std::fs::read(img_path).unwrap_or_else(|e| panic!("read {img_path}: {e}"));
            assert!(
                !bytes.is_empty() && bytes.len().is_multiple_of(nxfs::BLOCK_SIZE),
                "{id}: invalid image length {}",
                bytes.len()
            );
            let nblocks = bytes.len() / nxfs::BLOCK_SIZE;
            let mut disk = MemoryDisk::new(nblocks);
            for (i, blk) in bytes
                .as_chunks::<{ nxfs::BLOCK_SIZE }>()
                .0
                .iter()
                .enumerate()
            {
                disk.write_block(i as u64, blk).unwrap();
            }
            let mut image = Box::new(TestImage {
                disk: Mutex::new(disk),
            });
            let dev = (&mut *image as *mut TestImage).cast();
            let mut fs = ptr::null_mut();
            // SAFETY: `image` outlives the mount handle and `fs` is a valid out-pointer.
            let rc = unsafe { nxfs_k_mount(dev, nblocks as u64, &mut fs) };
            if rc == 0 {
                assert!(!fs.is_null(), "{id}: mount returned 0 with null handle");
                let mut stat = NxfsKStatfs::default();
                // SAFETY: `fs` is a live handle returned by `nxfs_k_mount`.
                let src = unsafe { nxfs_k_statfs(fs, &mut stat) };
                assert_eq!(src, 0, "{id}: nxfs_k_statfs failed with {src}");
                // SAFETY: `fs` is released exactly once here.
                unsafe { nxfs_k_umount(fs) };
                std::println!(
                    "KMOD-ABI id={id} mount=ok gen={} total={} free={} avail={}",
                    stat.generation,
                    stat.total_blocks,
                    stat.free_blocks,
                    stat.available_blocks,
                );
            } else {
                assert!(rc < 0, "{id}: expected negative errno, got {rc}");
                assert!(fs.is_null(), "{id}: non-null handle on mount error {rc}");
                std::println!(
                    "KMOD-ABI id={id} mount=refuse errno={}",
                    rc.saturating_neg()
                );
            }
            checked += 1;
        }
        assert!(checked > 0, "manifest {manifest_path} had no cases");
    }

    struct NoAllocDirCtx {
        count: usize,
        next: u64,
    }

    unsafe extern "C" fn count_dir(
        ctx: *mut c_void,
        _ino: u64,
        _name: *const u8,
        _name_len: usize,
        _file_type: u8,
        next: u64,
    ) -> i32 {
        // SAFETY: `ctx` points to a live `NoAllocDirCtx` for the duration of
        // the readdir call.
        let ctx = unsafe { &mut *(ctx as *mut NoAllocDirCtx) };
        ctx.count += 1;
        ctx.next = next;
        1
    }

    struct OomFixture {
        image: Box<TestImage>,
        nblocks: u64,
        extents: Vec<u8>,
        comp: Vec<u8>,
        long_link: Vec<u8>,
        xattr: Vec<u8>,
    }

    fn oom_test_image() -> OomFixture {
        let mut volume = Volume::format_features(
            MemoryDisk::new(32_768),
            UUID,
            HKEY,
            (3000, 0),
            32_768,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        let root = volume.root().unwrap();
        for i in 0..300u32 {
            let name = alloc::format!("d{i:03}");
            volume.create(root, name.as_bytes(), 0o644).unwrap();
        }
        let inline = volume.create(root, b"inline", 0o644).unwrap();
        volume.write_at(inline, 0, b"inline-oom-data").unwrap();

        let extents = volume.create(root, b"extents", 0o644).unwrap();
        let want_extents: Vec<u8> = (0..4 * nxfs::BLOCK_SIZE)
            .map(|i| (i.wrapping_mul(37) ^ (i >> 5)) as u8)
            .collect();
        volume.write_at(extents, 0, &want_extents).unwrap();

        let compressed = volume.create(root, b"compressed", 0o644).unwrap();
        volume.set_compression(compressed, true).unwrap();
        let want_comp = alloc::vec![0x6b; 3 * nxfs::BLOCK_SIZE];
        volume.write_at(compressed, 0, &want_comp).unwrap();

        let sparse = volume.create(root, b"sparse", 0o644).unwrap();
        volume.write_at(sparse, 0, b"head").unwrap();
        volume
            .write_at(sparse, 8 * nxfs::BLOCK_SIZE as u64, b"tail")
            .unwrap();

        volume.symlink(root, b"link_inline", b"extents").unwrap();
        let want_long_link = alloc::vec![b'L'; 2500];
        volume.symlink(root, b"link_long", &want_long_link).unwrap();

        let xfile = volume.create(root, b"xfile", 0o644).unwrap();
        volume
            .set_xattr(xfile, b"user.small", b"tiny-val", 0)
            .unwrap();
        let want_xattr: Vec<u8> = (0..32_768usize)
            .map(|i| (i.wrapping_mul(17) ^ 0xa5) as u8)
            .collect();
        volume
            .set_xattr(xfile, b"user.big", &want_xattr, 0)
            .unwrap();
        volume
            .set_xattr(xfile, b"nex.sys.mark", b"mark-val", 0)
            .unwrap();

        let disk = volume.unmount().unwrap();
        let nblocks = disk.total_blocks();
        OomFixture {
            image: Box::new(TestImage {
                disk: Mutex::new(disk),
            }),
            nblocks,
            extents: want_extents,
            comp: want_comp,
            long_link: want_long_link,
            xattr: want_xattr,
        }
    }

    #[test]
    fn oom_mount_every_allocation_returns_enomem_without_leak() {
        let mut fix = oom_test_image();
        let dev = (&mut *fix.image as *mut TestImage).cast();
        let mut fail_at = 0usize;
        let mut enomem_seen = 0usize;
        loop {
            let session = fault_alloc::FaultSession::begin();
            session.arm_once(fail_at);
            let mut fs = ptr::null_mut();
            let rc = unsafe { nxfs_k_mount(dev, fix.nblocks, &mut fs) };
            let failed = session.disarm();
            if rc == 0 {
                unsafe { nxfs_k_umount(fs) };
            }
            let live = session.finish();
            assert_eq!(
                live, 0,
                "mount leaked {live} allocations at fail_at={fail_at} (rc={rc})"
            );
            if rc != 0 {
                assert_eq!(
                    rc, -ENOMEM,
                    "mount returned {rc} instead of -ENOMEM at fail_at={fail_at}"
                );
                assert!(fs.is_null(), "non-null handle on mount OOM");
                enomem_seen += 1;
            }
            if failed == 0 {
                break;
            }
            fail_at += 1;
            assert!(fail_at < 512, "mount made unexpectedly many allocations");
        }
        assert!(
            enomem_seen >= 4,
            "expected >= 4 mount OOM sites, got {enomem_seen}"
        );
    }

    #[test]
    fn oom_operations_return_enomem_and_stay_healthy() {
        const ENOENT: isize = 2;
        const ENODATA: isize = 61;

        let mut fix = oom_test_image();
        let nblocks = fix.nblocks;
        let want_extents = fix.extents;
        let want_comp = fix.comp;
        let want_long_link = fix.long_link;
        let want_xattr = fix.xattr;

        // Discover inode numbers up front before entering fault sessions.
        let fs_init = unsafe { mount(&mut fix.image, nblocks) };
        let mut root_attr = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs_init, &mut root_attr) }, 0);
        let inline_ino = lookup(fs_init, root_attr.ino, b"inline").ino;
        let extents_ino = lookup(fs_init, root_attr.ino, b"extents").ino;
        let comp_ino = lookup(fs_init, root_attr.ino, b"compressed").ino;
        let sparse_ino = lookup(fs_init, root_attr.ino, b"sparse").ino;
        let link_inline_ino = lookup(fs_init, root_attr.ino, b"link_inline").ino;
        let link_long_ino = lookup(fs_init, root_attr.ino, b"link_long").ino;
        let xfile_ino = lookup(fs_init, root_attr.ino, b"xfile").ino;
        unsafe { nxfs_k_umount(fs_init) };

        let dev = (&mut *fix.image as *mut TestImage).cast();

        let mut verify_buf = alloc::vec![0u8; want_extents.len()];
        let mut read_buf = alloc::vec![0u8; 9 * nxfs::BLOCK_SIZE];
        let mut xbuf = alloc::vec![0u8; want_xattr.len() + 64];
        let mut link_buf = alloc::vec![0u8; 4096];

        // Sweep every allocation site (fail_at = 0..N) plus sustained OOM
        // (`None`) on a freshly mounted handle for each operation.
        let sweep =
            |name: &str, verify_buf: &mut [u8], op: &mut dyn FnMut(*mut NxfsK) -> (isize, bool)| {
                let mut fail_at = 0usize;
                let mut total_enomem = 0usize;
                loop {
                    let session = fault_alloc::FaultSession::begin();
                    let mut fs = ptr::null_mut();
                    let mrc = unsafe { nxfs_k_mount(dev, nblocks, &mut fs) };
                    if mrc != 0 {
                        let _ = session.finish();
                        panic!("{name}: baseline mount failed with {mrc}");
                    }
                    session.arm_once(fail_at);
                    let (rc, ok_value) = op(fs);
                    let failed = session.disarm();
                    // Verify the handle is still completely healthy after OOM.
                    verify_buf.fill(0);
                    let vrc = unsafe {
                        nxfs_k_read(
                            fs,
                            extents_ino,
                            0,
                            verify_buf.as_mut_ptr(),
                            verify_buf.len(),
                        )
                    };
                    unsafe { nxfs_k_umount(fs) };
                    let live = session.finish();

                    assert_eq!(
                        live, 0,
                        "{name}: leaked {live} allocations at fail_at={fail_at} (rc={rc})"
                    );
                    assert_eq!(
                        vrc,
                        want_extents.len() as isize,
                        "{name}: handle unhealthy after fail_at={fail_at}"
                    );
                    assert_eq!(
                        verify_buf,
                        want_extents.as_slice(),
                        "{name}: data mismatch on follow-up read after fail_at={fail_at}"
                    );
                    if rc == -ENOMEM as isize {
                        total_enomem += 1;
                    } else {
                        assert!(
                            ok_value,
                            "{name}: unexpected result rc={rc} at fail_at={fail_at}"
                        );
                    }
                    if failed == 0 {
                        break;
                    }
                    fail_at += 1;
                    assert!(fail_at < 512, "{name}: unexpectedly many allocations");
                }

                // Sustained OOM: every allocation fails.
                let session = fault_alloc::FaultSession::begin();
                let mut fs = ptr::null_mut();
                assert_eq!(unsafe { nxfs_k_mount(dev, nblocks, &mut fs) }, 0);
                session.arm_all();
                let (rc, ok_value) = op(fs);
                let _ = session.disarm();
                verify_buf.fill(0);
                let vrc = unsafe {
                    nxfs_k_read(
                        fs,
                        extents_ino,
                        0,
                        verify_buf.as_mut_ptr(),
                        verify_buf.len(),
                    )
                };
                unsafe { nxfs_k_umount(fs) };
                let live = session.finish();
                assert_eq!(live, 0, "{name}: sustained OOM leaked {live} allocations");
                assert!(
                    rc == -ENOMEM as isize || ok_value,
                    "{name}: unexpected result rc={rc} under sustained OOM"
                );
                assert_eq!(vrc, want_extents.len() as isize);
                assert_eq!(verify_buf, want_extents.as_slice());
                total_enomem
            };

        let _ = sweep("root", &mut verify_buf, &mut |fs| {
            let mut a = NxfsKAttr::default();
            let rc = unsafe { nxfs_k_root(fs, &mut a) } as isize;
            (rc, rc == 0 && a.ino == root_attr.ino)
        });
        let _ = sweep("statfs", &mut verify_buf, &mut |fs| {
            let mut s = NxfsKStatfs::default();
            let rc = unsafe { nxfs_k_statfs(fs, &mut s) } as isize;
            (rc, rc == 0 && s.block_size == nxfs::BLOCK_SIZE as u32)
        });
        let _ = sweep("lookup_hit", &mut verify_buf, &mut |fs| {
            let mut a = NxfsKAttr::default();
            let rc = unsafe { nxfs_k_lookup(fs, root_attr.ino, b"extents".as_ptr(), 7, &mut a) }
                as isize;
            (rc, rc == 0 && a.ino == extents_ino)
        });
        let _ = sweep("lookup_miss", &mut verify_buf, &mut |fs| {
            let mut a = NxfsKAttr::default();
            let rc =
                unsafe { nxfs_k_lookup(fs, root_attr.ino, b"nope".as_ptr(), 4, &mut a) } as isize;
            (rc, rc == -ENOENT)
        });
        let _ = sweep("getattr", &mut verify_buf, &mut |fs| {
            let mut a = NxfsKAttr::default();
            let rc = unsafe { nxfs_k_getattr(fs, extents_ino, &mut a) } as isize;
            (rc, rc == 0 && a.size == want_extents.len() as u64)
        });
        let _ = sweep("readdir", &mut verify_buf, &mut |fs| {
            let mut ctx = NoAllocDirCtx { count: 0, next: 0 };
            let rc = unsafe {
                nxfs_k_readdir(
                    fs,
                    root_attr.ino,
                    0,
                    Some(count_dir),
                    (&mut ctx as *mut NoAllocDirCtx).cast(),
                )
            };
            (rc, rc > 0 && ctx.count == rc as usize && ctx.next > 0)
        });
        let _ = sweep("read_inline", &mut verify_buf, &mut |fs| {
            let buf = &mut read_buf[..15];
            buf.fill(0);
            let rc = unsafe { nxfs_k_read(fs, inline_ino, 0, buf.as_mut_ptr(), buf.len()) };
            (rc, rc == 15 && buf == b"inline-oom-data")
        });
        let ext_ooms = sweep("read_extents", &mut verify_buf, &mut |fs| {
            let buf = &mut read_buf[..want_extents.len()];
            buf.fill(0);
            let rc = unsafe { nxfs_k_read(fs, extents_ino, 0, buf.as_mut_ptr(), buf.len()) };
            (
                rc,
                rc == want_extents.len() as isize && buf == want_extents.as_slice(),
            )
        });
        assert!(ext_ooms >= 1, "expected OOM site in read_extents");
        let comp_ooms = sweep("read_compressed", &mut verify_buf, &mut |fs| {
            let buf = &mut read_buf[..want_comp.len()];
            buf.fill(0);
            let rc = unsafe { nxfs_k_read(fs, comp_ino, 0, buf.as_mut_ptr(), buf.len()) };
            (
                rc,
                rc == want_comp.len() as isize && buf == want_comp.as_slice(),
            )
        });
        assert!(comp_ooms >= 1, "expected OOM site in read_compressed");
        let _ = sweep("read_sparse", &mut verify_buf, &mut |fs| {
            let len = 8 * nxfs::BLOCK_SIZE + 4;
            let buf = &mut read_buf[..len];
            buf.fill(0xff);
            let rc = unsafe { nxfs_k_read(fs, sparse_ino, 0, buf.as_mut_ptr(), buf.len()) };
            let ok = rc == len as isize
                && &buf[..4] == b"head"
                && buf[4..8 * nxfs::BLOCK_SIZE].iter().all(|&b| b == 0)
                && &buf[8 * nxfs::BLOCK_SIZE..len] == b"tail";
            (rc, ok)
        });
        let _ = sweep("readlink_inline", &mut verify_buf, &mut |fs| {
            link_buf.fill(0);
            let rc = unsafe {
                nxfs_k_readlink(fs, link_inline_ino, link_buf.as_mut_ptr(), link_buf.len())
            };
            (rc, rc == 7 && &link_buf[..7] == b"extents")
        });
        let _ = sweep("readlink_long", &mut verify_buf, &mut |fs| {
            link_buf.fill(0);
            let rc = unsafe {
                nxfs_k_readlink(fs, link_long_ino, link_buf.as_mut_ptr(), link_buf.len())
            };
            (
                rc,
                rc == want_long_link.len() as isize
                    && &link_buf[..want_long_link.len()] == want_long_link.as_slice(),
            )
        });
        let _ = sweep("getxattr_inline", &mut verify_buf, &mut |fs| {
            xbuf.fill(0);
            let rc = unsafe {
                nxfs_k_getxattr(
                    fs,
                    xfile_ino,
                    b"user.small".as_ptr(),
                    b"user.small".len(),
                    xbuf.as_mut_ptr(),
                    xbuf.len(),
                )
            };
            (rc, rc == 8 && &xbuf[..8] == b"tiny-val")
        });
        let xattr_ooms = sweep("getxattr_extent", &mut verify_buf, &mut |fs| {
            xbuf.fill(0);
            let rc = unsafe {
                nxfs_k_getxattr(
                    fs,
                    xfile_ino,
                    b"user.big".as_ptr(),
                    b"user.big".len(),
                    xbuf.as_mut_ptr(),
                    xbuf.len(),
                )
            };
            (
                rc,
                rc == want_xattr.len() as isize
                    && &xbuf[..want_xattr.len()] == want_xattr.as_slice(),
            )
        });
        assert!(xattr_ooms >= 1, "expected OOM site in getxattr_extent");
        let _ = sweep("getxattr_miss", &mut verify_buf, &mut |fs| {
            let rc = unsafe {
                nxfs_k_getxattr(
                    fs,
                    xfile_ino,
                    b"user.absent".as_ptr(),
                    b"user.absent".len(),
                    xbuf.as_mut_ptr(),
                    xbuf.len(),
                )
            };
            (rc, rc == -ENODATA)
        });
        let list_ooms = sweep("listxattr", &mut verify_buf, &mut |fs| {
            xbuf.fill(0);
            let rc = unsafe { nxfs_k_listxattr(fs, xfile_ino, xbuf.as_mut_ptr(), xbuf.len(), 1) };
            (rc, rc > 0)
        });
        assert!(list_ooms >= 1, "expected OOM site in listxattr");
    }

    #[test]
    fn encrypted_default_subvol_refused_with_enokey_and_plain_default_mounts() {
        use nxfs::engine::crypt::{
            KEY_LEN, KdfParams, MasterKey, NONCE_LEN, NewSlot, derive_keyfile_slot_key,
            derive_recovery_slot_key,
        };
        use nxfs::engine::format::{FIRST_SUBVOL, Key, ROOT_TREE, T_DEFAULT_SUBVOL};

        let mut volume = Volume::format_features(
            MemoryDisk::new(32_768),
            UUID,
            HKEY,
            (4000, 0),
            32_768,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        let root = volume.root().unwrap();
        let plain = volume.create(root, b"plain.txt", 0o644).unwrap();
        volume.write_at(plain, 0, b"visible-plain-data").unwrap();

        let master = MasterKey::from_bytes(&[0x33u8; KEY_LEN]).unwrap();
        let kf_bytes = [0x44u8; 64];
        let kf_spec = NewSlot {
            slot_key: derive_keyfile_slot_key(&kf_bytes).unwrap(),
            kdf: KdfParams::None,
            nonce: [0x11u8; NONCE_LEN],
        };
        let kf_key = derive_keyfile_slot_key(&kf_bytes).unwrap();
        let rec_spec = NewSlot {
            slot_key: derive_recovery_slot_key(&[0x55u8; KEY_LEN]).unwrap(),
            kdf: KdfParams::None,
            nonce: [0x22u8; NONCE_LEN],
        };
        let enc_id = volume
            .crypt_create_with(b"vault", &master, &[kf_spec, rec_spec], 0, (0, 0))
            .unwrap();
        volume.crypt_unlock(enc_id, &kf_key).unwrap();
        volume.select_subvol(enc_id).unwrap();
        let enc_root = volume.root().unwrap();
        let secret = volume.create(enc_root, b"secret.txt", 0o600).unwrap();
        volume.write_at(secret, 0, b"hidden-secret").unwrap();
        volume.select_subvol(FIRST_SUBVOL).unwrap();
        volume.crypt_lock(enc_id).unwrap();

        // 1. Plain default subvolume alongside an encrypted subvolume mounts and
        //    reads cleanly through nxfs_k_*.
        let disk_plain = volume.unmount().unwrap();
        let nblocks = disk_plain.total_blocks();
        let mut img_plain = Box::new(TestImage {
            disk: Mutex::new(disk_plain.clone()),
        });
        let fs = unsafe { mount(&mut img_plain, nblocks) };
        let mut root_attr = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root_attr) }, 0);
        let p_attr = lookup(fs, root_attr.ino, b"plain.txt");
        let mut buf = [0u8; 32];
        assert_eq!(
            unsafe { nxfs_k_read(fs, p_attr.ino, 0, buf.as_mut_ptr(), buf.len()) },
            18
        );
        assert_eq!(&buf[..18], b"visible-plain-data");
        unsafe { nxfs_k_umount(fs) };

        // 2. Point T_DEFAULT_SUBVOL at the encrypted subvolume: nxfs_k_mount
        //    must refuse with -ENOKEY (-126) and leak zero allocations, including
        //    under OOM on every allocation site (e.g. check_locked_nxe1_block).
        let mut vol_enc_def = Volume::mount(disk_plain, false, (4100, 0)).unwrap();
        vol_enc_def.store.begin().unwrap();
        vol_enc_def
            .store
            .insert(
                ROOT_TREE,
                Key::new(0, T_DEFAULT_SUBVOL, 0),
                &enc_id.to_le_bytes(),
            )
            .unwrap();
        vol_enc_def.store.commit((4100, 0)).unwrap();
        let disk_enc = vol_enc_def.unmount().unwrap();
        let mut img_enc = Box::new(TestImage {
            disk: Mutex::new(disk_enc),
        });
        let dev = (&mut *img_enc as *mut TestImage).cast();

        let mut fail_at = 0usize;
        loop {
            let session = fault_alloc::FaultSession::begin();
            session.arm_once(fail_at);
            let mut fs_out = ptr::null_mut();
            let rc = unsafe { nxfs_k_mount(dev, nblocks, &mut fs_out) };
            let failed = session.disarm();
            let live = session.finish();
            assert_eq!(
                live, 0,
                "encrypted default mount leaked {live} allocations at fail_at={fail_at} (rc={rc})"
            );
            assert!(fs_out.is_null(), "non-null handle on enc mount (rc={rc})");
            if failed == 0 {
                assert_eq!(rc, -ENOKEY, "encrypted default subvol must return -ENOKEY");
                break;
            }
            assert!(
                rc == -ENOMEM || rc == -ENOKEY,
                "unexpected errno {rc} at fail_at={fail_at}"
            );
            fail_at += 1;
            assert!(fail_at < 512, "unexpectedly many allocations");
        }

        // 3. Read-write, too: the reason, not "read-only file system".
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 2000, 0);
        let mut fs = ptr::null_mut();
        let rc = unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) };
        assert!(rc == -ENOKEY && fs.is_null(), "{rc}");

        // 4. By name the same, and the others can be mounted all the same.
        for (which, want) in [
            ((b"vault".as_ptr(), 5, 0), -ENOKEY),
            ((ptr::null(), 0, enc_id), -ENOKEY),
            ((ptr::null(), 0, FIRST_SUBVOL), 0),
        ] {
            let (name, name_len, id) = which;
            let which = NxfsKSubvol { name, name_len, id };
            let mut opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 2001, 0);
            opts.subvol = &which;
            let rc = unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) };
            assert_eq!(rc, want);
        }
        let mut root_attr = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root_attr) }, 0);
        lookup(fs, root_attr.ino, b"plain.txt");
        assert_eq!(unsafe { nxfs_k_umount_clean(fs, 2002, 0) }, 0);
    }

    /// A call that panics ends with an error, and every later one on the handle too,
    /// without a look at the volume. Another mount of the same device works.
    #[test]
    fn a_panic_ends_the_mount_and_nothing_else() {
        reset_write_hook();
        let (mut img, nblocks) = image();
        let dev = (&mut *img as *mut TestImage).cast();
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 6000, 0);
        let mut fs = ptr::null_mut();
        assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);
        assert!(!unsafe { nxfs_k_is_dead(fs) });
        assert_eq!(unsafe { nxfs_k_is_aborted(fs) }, 0);

        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let rc = guarded(fs, -EIO, || -> i32 { panic!("a test") });
        std::panic::set_hook(hook);
        assert_eq!(rc, -EIO);

        assert!(unsafe { nxfs_k_is_dead(fs) });
        assert_eq!(unsafe { nxfs_k_is_aborted(fs) }, 1);
        let calls = WRITE_HOOK.with(|s| s.borrow().write_block_calls);
        let mut a = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut a) }, -EIO);
        assert_eq!(unsafe { nxfs_k_commit_batch(fs, 6001, 0) }, -EIO);
        assert_eq!(guarded(fs, 7, || unreachable!()), 7);
        // Not freed: the memory of a broken handle is given up.
        assert_eq!(unsafe { nxfs_k_umount_clean(fs, 6002, 0) }, -EIO);
        unsafe { nxfs_k_umount(fs) };
        assert!(unsafe { nxfs_k_is_dead(fs) });
        assert_eq!(
            WRITE_HOOK.with(|s| s.borrow().write_block_calls),
            calls,
            "a dead mount has written"
        );

        let again = unsafe { mount(&mut img, nblocks) };
        assert_eq!(unsafe { nxfs_k_root(again, &mut a) }, 0);
        unsafe { nxfs_k_umount(again) };
        // (For the leak checker: this handle is whole, only its flag is set.)
        drop(unsafe { Box::from_raw(fs) });
    }

    #[test]
    fn kernel_device_read_only_refuses_writes_flush_and_discard() {
        reset_write_hook();
        let (mut img, nblocks) = image();
        let dev = (&mut *img as *mut TestImage).cast();
        let mut kd = KernelDevice {
            dev,
            nblocks,
            writable: false,
        };
        let blk = [0xabu8; nxfs::BLOCK_SIZE];
        let run = [0xcdu8; 2 * nxfs::BLOCK_SIZE];
        assert_eq!(kd.write_block(10, &blk), Err(EROFS));
        assert_eq!(kd.write_blocks(10, &run), Err(EROFS));
        assert_eq!(kd.flush(), Err(EROFS));
        assert_eq!(kd.discard(10, 2), Err(EROFS));
        WRITE_HOOK.with(|s| {
            let st = s.borrow();
            assert_eq!(st.write_block_calls, 0);
            assert_eq!(st.write_blocks_calls, 0);
            assert_eq!(st.flush_calls, 0);
            assert_eq!(st.discard_calls, 0);
        });

        // Public mount stays read-only and nxfs_k_write refuses with -EROFS.
        let fs = unsafe { mount(&mut img, nblocks) };
        assert_eq!(
            unsafe {
                nxfs_k_write(
                    fs,
                    1,
                    0,
                    blk.as_ptr(),
                    blk.len(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                )
            },
            -EROFS
        );
        unsafe { nxfs_k_umount(fs) };
    }

    #[test]
    fn kernel_device_writable_io_and_volume_roundtrip() {
        reset_write_hook();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(MemoryDisk::new(32_768)),
        });
        let nblocks = 32_768u64;
        let payload: Vec<u8> = (0..10 * nxfs::BLOCK_SIZE)
            .map(|i| (i.wrapping_mul(17) ^ 0x55) as u8)
            .collect();
        {
            let _ctx = AllocCtxGuard::try_changing().unwrap();
            let dev = (&mut *img as *mut TestImage).cast();
            let mut kd = KernelDevice {
                dev,
                nblocks,
                writable: true,
            };

            // Direct block, multi-block, zero-length, unaligned, flush, discard.
            let one = [0x42u8; nxfs::BLOCK_SIZE];
            assert_eq!(kd.write_block(5, &one), Ok(()));
            let mut back = [0u8; nxfs::BLOCK_SIZE];
            assert_eq!(kd.read_block(5, &mut back), Ok(()));
            assert_eq!(back, one);

            let two: Vec<u8> = (0..2 * nxfs::BLOCK_SIZE).map(|i| (i % 251) as u8).collect();
            assert_eq!(kd.write_blocks(6, &two), Ok(()));
            assert_eq!(kd.write_blocks(6, &[]), Ok(()));
            assert_eq!(kd.write_blocks(6, &[1, 2, 3]), Err(EINVAL));
            let mut back_two = alloc::vec![0u8; 2 * nxfs::BLOCK_SIZE];
            assert_eq!(kd.read_blocks(6, &mut back_two), Ok(()));
            assert_eq!(back_two, two);

            assert_eq!(kd.flush(), Ok(()));
            assert_eq!(kd.discard(6, 0), Ok(()));
            assert_eq!(kd.discard(6, 2), Ok(()));
            WRITE_HOOK.with(|s| {
                let st = s.borrow();
                assert_eq!(st.discard_calls, 1);
                assert_eq!(st.discard_blocks_total, 2);
            });

            // Full RW Volume format -> write -> sync -> unlink -> unmount -> RO kmod readback.
            reset_write_hook();
            let mut vol =
                Volume::format_features(kd, UUID, HKEY, (5000, 0), 32_768, WITH_LZ4 | WITH_INLINE)
                    .unwrap();
            let root = vol.root().unwrap();
            let f = vol.create(root, b"rw-file.bin", 0o644).unwrap();
            assert_eq!(vol.write_at(f, 0, &payload).unwrap(), payload.len());
            let tmp = vol.create(root, b"drop-me", 0o644).unwrap();
            vol.write_at(tmp, 0, &alloc::vec![0x99u8; 4 * nxfs::BLOCK_SIZE])
                .unwrap();
            vol.unlink(root, b"drop-me").unwrap();
            assert!(vol.check().ok());
            let _dev = vol.unmount().unwrap();
        }

        WRITE_HOOK.with(|s| {
            let st = s.borrow();
            assert!(st.write_block_calls > 0, "expected single-block writes");
            assert!(st.write_blocks_calls > 0, "expected multi-block writes");
            assert!(
                st.write_blocks_total >= 14,
                "expected bulk write blocks >= 14, got {}",
                st.write_blocks_total
            );
            assert!(st.flush_calls > 0, "expected flushes");
        });

        let fs = unsafe { mount(&mut img, nblocks) };
        let mut root_attr = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root_attr) }, 0);
        let fa = lookup(fs, root_attr.ino, b"rw-file.bin");
        assert_eq!(fa.size, payload.len() as u64);
        let mut got = alloc::vec![0u8; payload.len()];
        assert_eq!(
            unsafe { nxfs_k_read(fs, fa.ino, 0, got.as_mut_ptr(), got.len()) },
            payload.len() as isize
        );
        assert_eq!(got, payload);
        unsafe { nxfs_k_umount(fs) };
    }

    #[test]
    fn kernel_device_failing_writes_flushes_and_discards() {
        // 1. Direct error propagation on write_block, write_blocks, flush, discard.
        reset_write_hook();
        let _ctx = AllocCtxGuard::try_changing().unwrap();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(MemoryDisk::new(32_768)),
        });
        let nblocks = 32_768u64;
        let dev = (&mut *img as *mut TestImage).cast();
        let mut kd = KernelDevice {
            dev,
            nblocks,
            writable: true,
        };
        let blk = [0x11u8; nxfs::BLOCK_SIZE];
        let run = [0x22u8; 2 * nxfs::BLOCK_SIZE];

        WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.fail_write_after = Some(0);
            st.fail_write_err = -5; // -EIO
        });
        assert_eq!(kd.write_block(10, &blk), Err(5));
        assert_eq!(kd.write_blocks(10, &run), Err(5));

        WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.fail_write_after = Some(0);
            st.fail_write_err = 28; // positive ENOSPC normalized cleanly
        });
        assert_eq!(kd.write_block(10, &blk), Err(28));

        WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.fail_write_after = None;
            st.fail_flush_after = Some(0);
            st.fail_flush_err = -5;
        });
        assert_eq!(kd.flush(), Err(5));

        WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.fail_flush_after = None;
            st.fail_discard_err = Some(-95); // -EOPNOTSUPP
        });
        assert_eq!(kd.discard(10, 2), Err(95));

        // 2. Failing write during batched commit sets lost_batch while keeping
        //    previously committed data readable.
        reset_write_hook();
        let mut vol = Volume::format(kd, UUID, HKEY, (6000, 0)).unwrap();
        let root = vol.root().unwrap();
        let base = vol.create(root, b"base", 0o644).unwrap();
        vol.write_at(base, 0, b"committed-v1").unwrap();
        vol.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let next = vol.create(root, b"lost", 0o644).unwrap();
        vol.write_at(next, 0, b"uncommitted").unwrap();

        WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.fail_write_after = Some(0);
            st.fail_write_err = -5;
        });
        assert_eq!(vol.commit_batch(), Err(NxfsError::Io));
        WRITE_HOOK.with(|s| s.borrow_mut().fail_write_after = None);
        // Once lost_batch is set, fsync and further mutations return Io.
        assert_eq!(vol.fsync(base), Err(NxfsError::Io));
        assert_eq!(vol.create(root, b"after", 0o644), Err(NxfsError::Io));
        // Previously committed state remains readable.
        let mut buf = [0u8; 32];
        assert_eq!(vol.read_at(base, 0, &mut buf).unwrap(), 12);
        assert_eq!(&buf[..12], b"committed-v1");
        let _ = vol.into_dev();

        // 3. Failing flush during commit sets needs_remount + lost_batch.
        reset_write_hook();
        let mut img_f = Box::new(TestImage {
            disk: Mutex::new(MemoryDisk::new(32_768)),
        });
        let kd_f = KernelDevice {
            dev: (&mut *img_f as *mut TestImage).cast(),
            nblocks,
            writable: true,
        };
        let mut vol_f = Volume::format(kd_f, UUID, HKEY, (6100, 0)).unwrap();
        let root_f = vol_f.root().unwrap();
        let keep = vol_f.create(root_f, b"keep", 0o644).unwrap();
        vol_f.write_at(keep, 0, b"still-here").unwrap();
        vol_f
            .set_durability(Durability::Batched {
                max_dirty_nodes: 2048,
            })
            .unwrap();
        vol_f.create(root_f, b"flush-fail", 0o644).unwrap();

        WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.fail_flush_after = Some(0);
            st.fail_flush_err = -5;
        });
        assert_eq!(vol_f.commit_batch(), Err(NxfsError::Io));
        assert!(vol_f.needs_remount());
        WRITE_HOOK.with(|s| s.borrow_mut().fail_flush_after = None);
        assert_eq!(vol_f.fsync(keep), Err(NxfsError::Io));
        assert_eq!(vol_f.read_at(keep, 0, &mut buf).unwrap(), 10);
        assert_eq!(&buf[..10], b"still-here");
        let _ = vol_f.into_dev();

        // 4. Failing discard is advisory and never fails commits or corrupts the volume.
        reset_write_hook();
        let mut img_d = Box::new(TestImage {
            disk: Mutex::new(MemoryDisk::new(32_768)),
        });
        let kd_d = KernelDevice {
            dev: (&mut *img_d as *mut TestImage).cast(),
            nblocks,
            writable: true,
        };
        let mut vol_d = Volume::format(kd_d, UUID, HKEY, (6200, 0)).unwrap();
        WRITE_HOOK.with(|s| s.borrow_mut().fail_discard_err = Some(-5));
        let root_d = vol_d.root().unwrap();
        for round in 0..6u8 {
            let name = alloc::format!("d{round}");
            let f = vol_d.create(root_d, name.as_bytes(), 0o644).unwrap();
            vol_d
                .write_at(f, 0, &alloc::vec![round; 4 * nxfs::BLOCK_SIZE])
                .unwrap();
            vol_d.unlink(root_d, name.as_bytes()).unwrap();
        }
        assert!(vol_d.check().ok());
        let _ = vol_d.unmount().unwrap();
        WRITE_HOOK.with(|s| {
            assert!(
                s.borrow().discard_calls > 0,
                "expected discard attempts across > RING_SLOTS commits"
            );
        });
    }

    fn formatted_disk(nblocks: usize) -> MemoryDisk {
        let vol = Volume::format_features(
            MemoryDisk::new(nblocks),
            UUID,
            HKEY,
            (1000, 0),
            32_768,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        vol.unmount().unwrap()
    }

    fn rw_opts(flags: u32, sec: i64, nsec: u32) -> NxfsKMountOpts {
        NxfsKMountOpts {
            flags,
            max_dirty_nodes: 2048,
            now_sec: sec,
            now_nsec: nsec,
            cache_mib: 0,
            subvol: ptr::null(),
        }
    }

    /// A mapped file: the right checksums, and the checksum leaves behind
    /// each run are announced before they are read, each once.
    #[test]
    fn map_announces_the_checksum_leaves() {
        const BLOCKS: usize = 6144;
        let disk = formatted_disk(16_384);
        let data: Vec<u8> = (0..BLOCKS * nxfs::BLOCK_SIZE)
            .map(|i| (i / nxfs::BLOCK_SIZE * 31 + i % 251) as u8)
            .collect();
        let disk = {
            let mut v = Volume::mount(disk, false, (1, 0)).unwrap();
            let root = v.root();
            let f = v.create(root.unwrap(), b"f", 0o644).unwrap();
            for (i, part) in data.chunks(1 << 20).enumerate() {
                assert_eq!(v.write_at(f, (i as u64) << 20, part).unwrap(), part.len());
            }
            v.unmount().unwrap()
        };
        let nblocks = disk.total_blocks();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(disk),
        });
        let fs = unsafe { mount(&mut img, nblocks) };
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
        let ino = lookup(fs, root.ino, b"f").ino;
        EARLY.set(Some((Vec::new(), Vec::new())));
        let (mut at, mut crcs) = (0usize, vec![0u32; 256]);
        while at < BLOCKS {
            let mut phys = 0u64;
            let n = unsafe { nxfs_k_map(fs, ino, at as u64, 256, &mut phys, crcs.as_mut_ptr()) };
            assert!(n > 0, "map at {at}: {n}");
            let mut block = [0u8; nxfs::BLOCK_SIZE];
            for i in 0..n as usize {
                let want = &data[(at + i) * nxfs::BLOCK_SIZE..][..nxfs::BLOCK_SIZE];
                img.disk
                    .lock()
                    .unwrap()
                    .read_block(phys + i as u64, &mut block)
                    .unwrap();
                assert!(block == want, "block {}", at + i);
                assert_eq!(crcs[i], nxfs::storage::crc32c(want), "block {}", at + i);
            }
            at += n as usize;
        }
        let (early, read) = EARLY.take().unwrap();
        // The first run needs its own nodes at once; the rest is announced.
        let late = read.iter().filter(|b| !early.contains(b)).count();
        assert!(early.len() >= 4, "announced {early:?}");
        assert!(late <= 6, "read {read:?}, announced {early:?}");
        let mut once = read.clone();
        once.sort_unstable();
        once.dedup();
        assert_eq!(once.len(), read.len(), "a node was read twice: {read:?}");
        unsafe { nxfs_k_umount(fs) };
    }

    #[test]
    fn phase0b_alloc_ctx_nofail_and_debug_refusal() {
        reset_write_hook();
        let disk = formatted_disk(4096);
        let nblocks = disk.total_blocks();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(disk),
        });

        // 1. FaultSession: bounded allocations in Changing context never fail,
        //    oversized (> NXFS_NOFAIL_MAX_ALLOC) and ReadOnly allocations still fail.
        {
            let session = fault_alloc::FaultSession::begin();
            session.arm_all();

            // `black_box`: the compiler may drop an allocation nobody uses.
            // ReadOnly context sees injected failure even on tiny allocations.
            {
                let _ro = AllocCtxGuard::read_only();
                let layout = core::alloc::Layout::from_size_align(64, 8).unwrap();
                // SAFETY: non-zero size layout checked against global FaultAllocator.
                let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
                assert!(p.is_null(), "ReadOnly alloc must remain fallible");
            }
            assert!(session.disarm() > 0);

            // Changing context bypasses OOM for sizes <= NXFS_NOFAIL_MAX_ALLOC.
            session.arm_all();
            {
                let _rw = AllocCtxGuard::try_changing().unwrap();
                for &sz in &[64usize, 4096, 65536, NXFS_NOFAIL_MAX_ALLOC] {
                    let layout = core::alloc::Layout::from_size_align(sz, 8).unwrap();
                    // SAFETY: bounded layout freed immediately when non-null.
                    let p = core::hint::black_box(unsafe { alloc::alloc::alloc(layout) });
                    assert!(!p.is_null(), "Changing alloc of {sz} B must not fail");
                    unsafe { alloc::alloc::dealloc(p, layout) };
                }
                assert_eq!(session.disarm(), 0);

                // Oversized (> NXFS_NOFAIL_MAX_ALLOC) remains fallible even in Changing.
                session.arm_all();
                let big =
                    core::alloc::Layout::from_size_align(NXFS_NOFAIL_MAX_ALLOC + 1, 8).unwrap();
                // SAFETY: non-zero layout tested for null return.
                let p = core::hint::black_box(unsafe { alloc::alloc::alloc(big) });
                assert!(p.is_null(), "Oversized Changing alloc must stay fallible");
            }
            assert_eq!(session.disarm(), 1);

            // Full RW metadata lifecycle succeeds even with arm_all() armed!
            session.arm_all();
            let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 2000, 0);
            let mut fs = ptr::null_mut();
            let dev = (&mut *img as *mut TestImage).cast();
            assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);
            let mut root = NxfsKAttr::default();
            assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
            let mut f = NxfsKAttr::default();
            assert_eq!(
                unsafe {
                    nxfs_k_create(
                        fs,
                        root.ino,
                        b"nofail.txt".as_ptr(),
                        10,
                        0o644,
                        1000,
                        1000,
                        2001,
                        0,
                        &mut f,
                    )
                },
                0
            );
            assert_eq!(unsafe { nxfs_k_commit_batch(fs, 2002, 0) }, 0);
            assert_eq!(unsafe { nxfs_k_umount_clean(fs, 2003, 0) }, 0);
            assert_eq!(session.disarm(), 0);
            let _ = session.finish();
        }

        // 2. Debug builds refuse changing ABI calls from ReadOnly context and
        //    device writes outside Changing context.
        if cfg!(debug_assertions) {
            let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 2100, 0);
            let mut fs = ptr::null_mut();
            let dev = (&mut *img as *mut TestImage).cast();
            assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);
            let mut root = NxfsKAttr::default();
            assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
            {
                let _ro = AllocCtxGuard::read_only();
                let mut out = NxfsKAttr::default();
                assert_eq!(
                    unsafe {
                        nxfs_k_create(
                            fs,
                            root.ino,
                            b"bad".as_ptr(),
                            3,
                            0o644,
                            0,
                            0,
                            2101,
                            0,
                            &mut out,
                        )
                    },
                    -EINVAL
                );
                assert_eq!(unsafe { nxfs_k_commit_batch(fs, 2101, 0) }, -EINVAL);
                let mut bad_fs = ptr::null_mut();
                assert_eq!(
                    unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut bad_fs) },
                    -EINVAL
                );
                assert!(bad_fs.is_null());
            }
            assert_eq!(unsafe { nxfs_k_umount_clean(fs, 2102, 0) }, 0);

            let mut kd = KernelDevice {
                dev,
                nblocks,
                writable: true,
            };
            let blk = [0u8; nxfs::BLOCK_SIZE];
            assert_eq!(kd.write_block(10, &blk), Err(EINVAL));
            assert_eq!(kd.write_blocks(10, &blk), Err(EINVAL));
            assert_eq!(kd.flush(), Err(EINVAL));
            assert_eq!(kd.discard(10, 1), Err(EINVAL));
            {
                let _ro = AllocCtxGuard::read_only();
                assert_eq!(kd.write_block(10, &blk), Err(EINVAL));
                assert_eq!(kd.flush(), Err(EINVAL));
            }
        }
    }

    #[test]
    fn phase1_differential_against_volume_and_fsck() {
        use nxfs::engine::fs::{S_IFBLK, S_IFCHR, S_IFIFO, S_IFSOCK, S_ISGID};

        reset_write_hook();
        let base = formatted_disk(8192);
        let nblocks = base.total_blocks();

        // Mount A via nxfs_k_mount_ex (RW batched), Mount B directly via Volume.
        let mut img_a = Box::new(TestImage {
            disk: Mutex::new(base.clone()),
        });
        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 2000, 123);
        let mut fs = ptr::null_mut();
        let dev_a = (&mut *img_a as *mut TestImage).cast();
        assert_eq!(
            unsafe { nxfs_k_mount_ex(dev_a, nblocks, &opts, &mut fs) },
            0
        );
        assert_eq!(unsafe { nxfs_k_is_aborted(fs) }, 0);

        let mut mopts = MountOptions::default();
        mopts.cache_limit = KERNEL_CACHE_LIMIT;
        mopts.cache_bytes = Some(KERNEL_CACHE_BYTES);
        mopts.defer_reclaim = true;
        mopts.reclaim_on_request = true;
        mopts.atime = AtimeMode::NoAtime;
        let mut vol = Volume::mount_with(base, false, (2000, 123), &mopts).unwrap();
        vol.set_client_keeps_times(true);
        vol.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();

        fn vol_err(r: Result<(), NxfsError>) -> i32 {
            match r {
                Ok(()) => 0,
                Err(e) => linux_errno(e),
            }
        }
        fn vol_attr(
            v: &mut Volume<MemoryDisk>,
            r: Result<InodeRef, NxfsError>,
        ) -> (i32, NxfsKAttr) {
            match r.and_then(|ir| v.getattr(ir).map(|item| attr(ir.ino, &item))) {
                Ok(a) => (0, a),
                Err(e) => (linux_errno(e), NxfsKAttr::default()),
            }
        }

        let mut root_a = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root_a) }, 0);
        let root_b = vol.root().unwrap();
        assert_eq!(root_a, attr(root_b.ino, &vol.getattr(root_b).unwrap()));

        let mut avail_a = 0u64;
        assert_eq!(unsafe { nxfs_k_avail_blocks(fs, &mut avail_a) }, 0);
        assert_eq!(avail_a, vol.store.data_available());

        // 1. create + error cases
        let mut f1_a = NxfsKAttr::default();
        let rc_a = unsafe {
            nxfs_k_create(
                fs,
                root_a.ino,
                b"f1".as_ptr(),
                2,
                S_IFREG | 0o640,
                1001,
                1002,
                2001,
                10,
                &mut f1_a,
            )
        };
        vol.set_now((2001, 10)).unwrap();
        vol.set_creator(1001, 1002);
        let (rc_b, f1_b) = {
            let made = vol.create(root_b, b"f1", 0o640);
            vol_attr(&mut vol, made)
        };
        assert_eq!(rc_a, 0);
        assert_eq!(rc_a, rc_b);
        assert_eq!(f1_a, f1_b);

        // Duplicate create -> -EEXIST (-17)
        let mut dup = NxfsKAttr::default();
        let rc_a = unsafe {
            nxfs_k_create(
                fs,
                root_a.ino,
                b"f1".as_ptr(),
                2,
                0o644,
                0,
                0,
                2002,
                0,
                &mut dup,
            )
        };
        vol.set_now((2002, 0)).unwrap();
        let (rc_b, _) = {
            let made = vol.create(root_b, b"f1", 0o644);
            vol_attr(&mut vol, made)
        };
        assert_eq!(rc_a, -17);
        assert_eq!(rc_a, rc_b);

        // Invalid name, non-dir parent, missing parent, bad mode type bits
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    root_a.ino,
                    b"a/b".as_ptr(),
                    3,
                    0o644,
                    0,
                    0,
                    2002,
                    0,
                    &mut dup,
                )
            },
            -EINVAL
        );
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    f1_a.ino,
                    b"x".as_ptr(),
                    1,
                    0o644,
                    0,
                    0,
                    2002,
                    0,
                    &mut dup,
                )
            },
            -20 // -ENOTDIR
        );
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    999_999,
                    b"x".as_ptr(),
                    1,
                    0o644,
                    0,
                    0,
                    2002,
                    0,
                    &mut dup,
                )
            },
            -2 // -ENOENT
        );
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    root_a.ino,
                    b"badmode".as_ptr(),
                    7,
                    S_IFDIR | 0o644,
                    0,
                    0,
                    2002,
                    0,
                    &mut dup,
                )
            },
            -EINVAL
        );

        // 2. mkdir + S_ISGID inheritance
        let mut sgid_a = NxfsKAttr::default();
        let rc_a = unsafe {
            nxfs_k_mkdir(
                fs,
                root_a.ino,
                b"sgid".as_ptr(),
                4,
                S_IFDIR | S_ISGID | 0o750,
                500,
                600,
                2003,
                0,
                &mut sgid_a,
            )
        };
        vol.set_now((2003, 0)).unwrap();
        vol.set_creator(500, 600);
        let (rc_b, sgid_b) = {
            let made = vol.mkdir(root_b, b"sgid", S_ISGID | 0o750);
            vol_attr(&mut vol, made)
        };
        assert_eq!(rc_a, 0);
        assert_eq!(rc_a, rc_b);
        assert_eq!(sgid_a, sgid_b);

        let mut child_a = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    sgid_a.ino,
                    b"kid".as_ptr(),
                    3,
                    0o600,
                    700,
                    800,
                    2004,
                    0,
                    &mut child_a,
                )
            },
            0
        );
        vol.set_now((2004, 0)).unwrap();
        vol.set_creator(700, 800);
        let sgid_ref = vol.inode_ref(sgid_b.ino).unwrap();
        let (_, child_b) = {
            let made = vol.create(sgid_ref, b"kid", 0o600);
            vol_attr(&mut vol, made)
        };
        assert_eq!(child_a, child_b);
        assert_eq!(child_a.gid, 600); // inherited from S_ISGID parent

        let mut sub_a = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_mkdir(
                    fs,
                    sgid_a.ino,
                    b"sub".as_ptr(),
                    3,
                    0o700,
                    700,
                    800,
                    2005,
                    0,
                    &mut sub_a,
                )
            },
            0
        );
        vol.set_now((2005, 0)).unwrap();
        vol.set_creator(700, 800);
        let (_, sub_b) = {
            let made = vol.mkdir(sgid_ref, b"sub", 0o700);
            vol_attr(&mut vol, made)
        };
        assert_eq!(sub_a, sub_b);
        assert_ne!(sub_a.mode & S_ISGID, 0);
        assert_eq!(sub_a.gid, 600);

        // Non-empty rmdir -> -ENOTEMPTY (-39); unlink on dir -> -EISDIR (-21)
        let rc = unsafe { nxfs_k_rmdir(fs, root_a.ino, b"sgid".as_ptr(), 4, 2006, 0) };
        assert_eq!(rc, -39);
        vol.set_now((2006, 0)).unwrap();
        assert_eq!(vol_err(vol.rmdir(root_b, b"sgid")), -39);
        let rc = unsafe { nxfs_k_unlink(fs, root_a.ino, b"sgid".as_ptr(), 4, 2006, 0) };
        assert_eq!(rc, -21);
        assert_eq!(vol_err(vol.unlink(root_b, b"sgid")), -21);

        // 3. mknod (chr, blk, fifo, sock, invalid type)
        for (name, mode, rdev) in [
            (b"c0".as_slice(), S_IFCHR | 0o660, 0x0103u64),
            (b"b0".as_slice(), S_IFBLK | 0o600, 0x0801u64),
            (b"p0".as_slice(), S_IFIFO | 0o644, 0x9999u64),
            (b"s0".as_slice(), S_IFSOCK | 0o755, 0x1234u64),
        ] {
            let mut ma = NxfsKAttr::default();
            let ra = unsafe {
                nxfs_k_mknod(
                    fs,
                    root_a.ino,
                    name.as_ptr(),
                    name.len(),
                    mode,
                    rdev,
                    10,
                    20,
                    2007,
                    0,
                    &mut ma,
                )
            };
            vol.set_now((2007, 0)).unwrap();
            vol.set_creator(10, 20);
            let (rb, mb) = {
                let made = vol.mknod(root_b, name, mode, rdev);
                vol_attr(&mut vol, made)
            };
            assert_eq!(ra, 0);
            assert_eq!(ra, rb);
            assert_eq!(ma, mb);
        }
        let mut bad_mk = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_mknod(
                    fs,
                    root_a.ino,
                    b"bad".as_ptr(),
                    3,
                    S_IFREG | 0o644,
                    0,
                    0,
                    0,
                    2007,
                    0,
                    &mut bad_mk,
                )
            },
            -EINVAL
        );

        // 4. symlink (short inline + 4095-byte extent-backed + invalid targets)
        let mut sl_short_a = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_symlink(
                    fs,
                    root_a.ino,
                    b"ls".as_ptr(),
                    2,
                    b"f1".as_ptr(),
                    2,
                    11,
                    22,
                    2008,
                    0,
                    &mut sl_short_a,
                )
            },
            0
        );
        vol.set_now((2008, 0)).unwrap();
        vol.set_creator(11, 22);
        let (_, sl_short_b) = {
            let made = vol.symlink(root_b, b"ls", b"f1");
            vol_attr(&mut vol, made)
        };
        assert_eq!(sl_short_a, sl_short_b);

        let long_target = alloc::vec![b'L'; 4095];
        let mut sl_long_a = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_symlink(
                    fs,
                    root_a.ino,
                    b"ll".as_ptr(),
                    2,
                    long_target.as_ptr(),
                    long_target.len(),
                    11,
                    22,
                    2009,
                    0,
                    &mut sl_long_a,
                )
            },
            0
        );
        vol.set_now((2009, 0)).unwrap();
        vol.set_creator(11, 22);
        let (_, sl_long_b) = {
            let made = vol.symlink(root_b, b"ll", &long_target);
            vol_attr(&mut vol, made)
        };
        assert_eq!(sl_long_a, sl_long_b);

        let mut rl_buf = alloc::vec![0u8; 4095];
        assert_eq!(
            unsafe { nxfs_k_readlink(fs, sl_long_a.ino, rl_buf.as_mut_ptr(), rl_buf.len()) },
            4095
        );
        assert_eq!(rl_buf, long_target);

        let mut bad_sl = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_symlink(
                    fs,
                    root_a.ino,
                    b"le".as_ptr(),
                    2,
                    b"".as_ptr(),
                    0,
                    0,
                    0,
                    2009,
                    0,
                    &mut bad_sl,
                )
            },
            -EINVAL
        );
        let too_long = alloc::vec![b'Z'; 4096];
        assert_eq!(
            unsafe {
                nxfs_k_symlink(
                    fs,
                    root_a.ino,
                    b"lt".as_ptr(),
                    2,
                    too_long.as_ptr(),
                    too_long.len(),
                    0,
                    0,
                    2009,
                    0,
                    &mut bad_sl,
                )
            },
            -EINVAL
        );

        // 5. link (regular file + dir refusal + EEXIST)
        let mut lnk_a = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_link(
                    fs,
                    f1_a.ino,
                    root_a.ino,
                    b"f1_hl".as_ptr(),
                    5,
                    false,
                    2010,
                    0,
                    &mut lnk_a,
                )
            },
            0
        );
        vol.set_now((2010, 0)).unwrap();
        let f1_ref = vol.inode_ref(f1_b.ino).unwrap();
        vol.link(f1_ref, root_b, b"f1_hl").unwrap();
        assert_eq!(lnk_a, attr(f1_ref.ino, &vol.getattr(f1_ref).unwrap()));
        assert_eq!(lnk_a.nlink, 2);

        let mut bad_lnk = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_link(
                    fs,
                    sgid_a.ino,
                    root_a.ino,
                    b"dir_hl".as_ptr(),
                    6,
                    false,
                    2010,
                    0,
                    &mut bad_lnk,
                )
            },
            -1 // -EPERM
        );
        assert_eq!(vol_err(vol.link(sgid_ref, root_b, b"dir_hl")), -1);

        // 6. setattr (mode/uid/gid/atime/mtime/ctime + ATTR_SIZE + invalid nsec)
        let req = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MODE
                | NXFS_K_ATTR_UID
                | NXFS_K_ATTR_GID
                | NXFS_K_ATTR_ATIME
                | NXFS_K_ATTR_MTIME
                | NXFS_K_ATTR_CTIME,
            mode: 0o600,
            uid: 42,
            gid: 43,
            size: 0,
            atime_sec: 1500,
            atime_nsec: 111,
            mtime_sec: 1600,
            mtime_nsec: 222,
            ctime_sec: 1700,
            ctime_nsec: 333,
        };
        let mut sa_a = NxfsKAttr::default();
        let rc = unsafe { nxfs_k_setattr(fs, f1_a.ino, &req, 2011, 0, &mut sa_a) };
        assert_eq!(rc, 0);
        vol.set_now((2011, 0)).unwrap();
        let sa_b = vol
            .setattr_with(
                f1_ref,
                &SetAttr {
                    mode: Some(0o600),
                    uid: Some(42),
                    gid: Some(43),
                    atime: Some((1500, 111)),
                    mtime: Some((1600, 222)),
                    ctime: Some((1700, 333)),
                },
            )
            .unwrap();
        assert_eq!(sa_a, attr(f1_ref.ino, &sa_b));

        let size_req = NxfsKSetAttr {
            valid: NXFS_K_ATTR_SIZE,
            size: 123,
            ..NxfsKSetAttr::default()
        };
        assert_eq!(
            unsafe { nxfs_k_setattr(fs, f1_a.ino, &size_req, 2012, 0, &mut sa_a) },
            0
        );
        vol.set_now((2012, 0)).unwrap();
        let sized = vol
            .truncate_setattr(f1_ref, 123, &SetAttr::default())
            .unwrap();
        assert_eq!(sa_a, attr(f1_ref.ino, &sized));
        assert_eq!(sa_a.size, 123);
        let bad_ns_req = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MTIME,
            mtime_sec: 100,
            mtime_nsec: 1_000_000_000,
            ..NxfsKSetAttr::default()
        };
        assert_eq!(
            unsafe { nxfs_k_setattr(fs, f1_a.ino, &bad_ns_req, 2012, 0, &mut sa_a) },
            -EINVAL
        );

        // 7. rename (plain, NOREPLACE, EXCHANGE across dirs, dir-into-self, unknown flag)
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root_a.ino,
                    b"f1_hl".as_ptr(),
                    5,
                    root_a.ino,
                    b"f1".as_ptr(),
                    2,
                    NXFS_K_RENAME_NOREPLACE,
                    0,
                    0,
                    2013,
                    0,
                )
            },
            -17 // -EEXIST
        );
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root_a.ino,
                    b"f1_hl".as_ptr(),
                    5,
                    root_a.ino,
                    b"f1_nr".as_ptr(),
                    5,
                    NXFS_K_RENAME_NOREPLACE,
                    0,
                    0,
                    2013,
                    0,
                )
            },
            0
        );
        vol.set_now((2013, 0)).unwrap();
        vol.rename(root_b, b"f1_hl", root_b, b"f1_nr", RENAME_NOREPLACE)
            .unwrap();

        // Exchange file in root with subdir `sub` inside `sgid`
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root_a.ino,
                    b"f1_nr".as_ptr(),
                    5,
                    sgid_a.ino,
                    b"sub".as_ptr(),
                    3,
                    NXFS_K_RENAME_EXCHANGE,
                    0,
                    0,
                    2014,
                    0,
                )
            },
            0
        );
        vol.set_now((2014, 0)).unwrap();
        vol.rename(root_b, b"f1_nr", sgid_ref, b"sub", RENAME_EXCHANGE)
            .unwrap();
        assert_eq!(
            lookup(fs, root_a.ino, b"f1_nr"),
            attr(
                sub_b.ino,
                &vol.getattr(vol.inode_ref(sub_b.ino).unwrap()).unwrap()
            )
        );
        // Dir-into-self -> -EINVAL; unknown flag -> -EINVAL
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root_a.ino,
                    b"sgid".as_ptr(),
                    4,
                    sgid_a.ino,
                    b"self".as_ptr(),
                    4,
                    0,
                    0,
                    0,
                    2015,
                    0,
                )
            },
            -EINVAL
        );
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root_a.ino,
                    b"f1".as_ptr(),
                    2,
                    root_a.ino,
                    b"f2".as_ptr(),
                    2,
                    1 << 3,
                    0,
                    0,
                    2015,
                    0,
                )
            },
            -EINVAL
        );

        // 8. Open-unlinked inode lifetime + bounded reclaim_step
        let mut orph_a = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    root_a.ino,
                    b"orphan".as_ptr(),
                    6,
                    0o644,
                    0,
                    0,
                    2016,
                    0,
                    &mut orph_a,
                )
            },
            0
        );
        vol.set_now((2016, 0)).unwrap();
        vol.set_creator(0, 0);
        let orph_ref = vol.create(root_b, b"orphan", 0o644).unwrap();
        assert_eq!(orph_a.ino, orph_ref.ino);

        assert_eq!(unsafe { nxfs_k_open_pin(fs, orph_a.ino) }, 0);
        vol.open(orph_ref).unwrap();

        let rc = unsafe { nxfs_k_unlink(fs, root_a.ino, b"orphan".as_ptr(), 6, 2017, 0) };
        assert_eq!(rc, 0);
        vol.set_now((2017, 0)).unwrap();
        vol.unlink(root_b, b"orphan").unwrap();

        // Still alive via getattr with nlink == 0 while pinned
        let mut alive_a = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_getattr(fs, orph_a.ino, &mut alive_a) }, 0);
        assert_eq!(alive_a.nlink, 0);
        assert_eq!(alive_a, attr(orph_ref.ino, &vol.getattr(orph_ref).unwrap()));

        // Commit batch, then reclaim_step while pinned -> more_pending == 0, still alive
        assert_eq!(unsafe { nxfs_k_commit_batch(fs, 2018, 0) }, 0);
        vol.set_now((2018, 0)).unwrap();
        vol.commit_batch().unwrap();

        let mut more = -1i32;
        assert_eq!(
            unsafe { nxfs_k_reclaim_step(fs, 16, 1, 2019, 0, &mut more) },
            0
        );
        assert_eq!(more, 0, "open-pinned orphan must not spin commit_work");
        assert_eq!(unsafe { nxfs_k_getattr(fs, orph_a.ino, &mut alive_a) }, 0);

        // Release pin (evict_inode) -> reclaim_step reclaims it -> getattr -ENOENT
        assert_eq!(unsafe { nxfs_k_release_pin(fs, orph_a.ino, 2020, 0) }, 0);
        vol.set_now((2020, 0)).unwrap();
        vol.release(orph_ref).unwrap();
        assert_eq!(
            unsafe { nxfs_k_reclaim_step(fs, 16, 1, 2021, 0, &mut more) },
            0
        );
        assert_eq!(more, 0);
        vol.set_now((2021, 0)).unwrap();
        vol.reclaim(16).unwrap();
        assert_eq!(unsafe { nxfs_k_getattr(fs, orph_a.ino, &mut alive_a) }, -2);
        assert_eq!(vol.getattr_ino(orph_ref.ino), Err(NxfsError::NotFound));

        // 9. fsync + remount RW -> RO -> RW (sync)
        assert_eq!(unsafe { nxfs_k_fsync(fs, f1_a.ino, 2022, 0) }, 0);
        assert_eq!(unsafe { nxfs_k_fsync(fs, 999_999, 2022, 0) }, -2);
        vol.set_now((2022, 0)).unwrap();
        vol.fsync(f1_ref).unwrap();

        let ro_opts = rw_opts(NXFS_K_MNT_RDONLY, 2023, 0);
        assert_eq!(unsafe { nxfs_k_remount(fs, &ro_opts) }, 0);
        vol.remount(true, (2023, 0)).unwrap();
        let mut ro_try = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    root_a.ino,
                    b"ro_fail".as_ptr(),
                    7,
                    0o644,
                    0,
                    0,
                    2024,
                    0,
                    &mut ro_try,
                )
            },
            -EROFS
        );
        assert_eq!(unsafe { nxfs_k_getattr(fs, f1_a.ino, &mut ro_try) }, 0);

        let sync_opts = rw_opts(NXFS_K_MNT_SYNC | NXFS_K_MNT_DEFER_RECLAIM, 2025, 0);
        assert_eq!(unsafe { nxfs_k_remount(fs, &sync_opts) }, 0);
        vol.remount(false, (2025, 0)).unwrap();
        vol.set_durability(Durability::PerCall).unwrap();
        let mut sync_file = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    root_a.ino,
                    b"after_remount".as_ptr(),
                    13,
                    0o644,
                    0,
                    0,
                    2026,
                    0,
                    &mut sync_file,
                )
            },
            0
        );
        vol.set_now((2026, 0)).unwrap();
        vol.set_creator(0, 0);
        let (_, sync_file_b) = {
            let made = vol.create(root_b, b"after_remount", 0o644);
            vol_attr(&mut vol, made)
        };
        assert_eq!(sync_file, sync_file_b);

        // 10. Clean unmount & fsck + tree parity check
        assert_eq!(unsafe { nxfs_k_umount_clean(fs, 2027, 0) }, 0);
        vol.set_now((2027, 0)).unwrap();
        let disk_b = vol.unmount().unwrap();
        let disk_a = img_a.disk.lock().unwrap().clone();

        let mut check_a = Volume::mount(disk_a, true, (3000, 0)).unwrap();
        let mut check_b = Volume::mount(disk_b, true, (3000, 0)).unwrap();
        assert!(check_a.was_clean());
        assert!(check_b.was_clean());
        assert!(check_a.check().ok(), "kmod image fsck failed");
        assert!(check_b.check().ok(), "reference image fsck failed");

        let ra = check_a.root().unwrap();
        let rb = check_b.root().unwrap();
        let ents_a = check_a.readdir(ra, 0, 128).unwrap();
        let ents_b = check_b.readdir(rb, 0, 128).unwrap();
        assert_eq!(ents_a, ents_b);
        for ent in &ents_a {
            assert_eq!(
                check_a.getattr_ino(ent.ino).unwrap(),
                check_b.getattr_ino(ent.ino).unwrap()
            );
        }
    }

    #[test]
    fn phase1_crash_images_at_every_device_write() {
        use nxfs::engine::fs::S_IFCHR;

        reset_write_hook();
        let base_disk = formatted_disk(4096);
        let nblocks = base_disk.total_blocks();
        let mut img = Box::new(TestImage {
            disk: Mutex::new(base_disk.clone()),
        });
        WRITE_HOOK.with(|s| s.borrow_mut().record_writes = true);

        let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 4000, 0);
        let mut fs = ptr::null_mut();
        let dev = (&mut *img as *mut TestImage).cast();
        assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);
        let mut root = NxfsKAttr::default();
        assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);

        // Phase 1 mixed workload -> Checkpoint 1 (fsync)
        let mut a = NxfsKAttr::default();
        let mut b = NxfsKAttr::default();
        let mut d1 = NxfsKAttr::default();
        let mut d2 = NxfsKAttr::default();
        let mut chr0 = NxfsKAttr::default();
        let mut s_short = NxfsKAttr::default();
        let mut s_long = NxfsKAttr::default();
        let mut a_hl = NxfsKAttr::default();
        let long_target = alloc::vec![b'S'; 4095];

        let rc =
            unsafe { nxfs_k_create(fs, root.ino, b"a".as_ptr(), 1, 0o644, 1, 2, 4001, 0, &mut a) };
        assert_eq!(rc, 0);
        let rc =
            unsafe { nxfs_k_create(fs, root.ino, b"b".as_ptr(), 1, 0o600, 1, 2, 4001, 0, &mut b) };
        assert_eq!(rc, 0);
        let rc = unsafe {
            nxfs_k_mkdir(
                fs,
                root.ino,
                b"d1".as_ptr(),
                2,
                0o755,
                1,
                2,
                4001,
                0,
                &mut d1,
            )
        };
        assert_eq!(rc, 0);
        let rc = unsafe {
            nxfs_k_mkdir(
                fs,
                root.ino,
                b"d2".as_ptr(),
                2,
                0o755,
                1,
                2,
                4001,
                0,
                &mut d2,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(
            unsafe {
                nxfs_k_mknod(
                    fs,
                    root.ino,
                    b"chr0".as_ptr(),
                    4,
                    S_IFCHR | 0o660,
                    0x0501,
                    0,
                    0,
                    4001,
                    0,
                    &mut chr0,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                nxfs_k_symlink(
                    fs,
                    root.ino,
                    b"s_short".as_ptr(),
                    7,
                    b"a".as_ptr(),
                    1,
                    0,
                    0,
                    4001,
                    0,
                    &mut s_short,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                nxfs_k_symlink(
                    fs,
                    root.ino,
                    b"s_long".as_ptr(),
                    6,
                    long_target.as_ptr(),
                    long_target.len(),
                    0,
                    0,
                    4001,
                    0,
                    &mut s_long,
                )
            },
            0
        );
        let rc = unsafe {
            nxfs_k_link(
                fs,
                a.ino,
                root.ino,
                b"a_hl".as_ptr(),
                4,
                false,
                4002,
                0,
                &mut a_hl,
            )
        };
        assert_eq!(rc, 0);
        let sa = NxfsKSetAttr {
            valid: NXFS_K_ATTR_MODE | NXFS_K_ATTR_UID,
            mode: 0o640,
            uid: 99,
            ..NxfsKSetAttr::default()
        };
        assert_eq!(
            unsafe { nxfs_k_setattr(fs, a.ino, &sa, 4003, 0, &mut a) },
            0
        );
        assert_eq!(unsafe { nxfs_k_fsync(fs, a.ino, 4004, 0) }, 0);
        let cp1_idx = WRITE_HOOK.with(|s| s.borrow().write_log.len());

        // Checkpoint 2: rename, exchange, open-unlinked orphan -> commit_batch
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root.ino,
                    b"b".as_ptr(),
                    1,
                    d1.ino,
                    b"b_moved".as_ptr(),
                    7,
                    0,
                    0,
                    0,
                    4005,
                    0,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                nxfs_k_rename(
                    fs,
                    root.ino,
                    b"a_hl".as_ptr(),
                    4,
                    root.ino,
                    b"d2".as_ptr(),
                    2,
                    NXFS_K_RENAME_EXCHANGE,
                    0,
                    0,
                    4006,
                    0,
                )
            },
            0
        );
        let mut orph = NxfsKAttr::default();
        assert_eq!(
            unsafe {
                nxfs_k_create(
                    fs,
                    root.ino,
                    b"orph".as_ptr(),
                    4,
                    0o644,
                    0,
                    0,
                    4007,
                    0,
                    &mut orph,
                )
            },
            0
        );
        assert_eq!(unsafe { nxfs_k_open_pin(fs, orph.ino) }, 0);
        let rc = unsafe { nxfs_k_unlink(fs, root.ino, b"orph".as_ptr(), 4, 4008, 0) };
        assert_eq!(rc, 0);
        assert_eq!(unsafe { nxfs_k_commit_batch(fs, 4009, 0) }, 0);
        let cp2_idx = WRITE_HOOK.with(|s| s.borrow().write_log.len());

        // Checkpoint 3: release pin, reclaim orphan, unlink long symlink, clean unmount
        assert_eq!(unsafe { nxfs_k_release_pin(fs, orph.ino, 4010, 0) }, 0);
        let mut more = 0i32;
        assert_eq!(
            unsafe { nxfs_k_reclaim_step(fs, 16, 1, 4011, 0, &mut more) },
            0
        );
        assert_eq!(more, 0);
        let rc = unsafe { nxfs_k_unlink(fs, root.ino, b"s_long".as_ptr(), 6, 4012, 0) };
        assert_eq!(rc, 0);
        assert_eq!(unsafe { nxfs_k_umount_clean(fs, 4013, 0) }, 0);

        let log = WRITE_HOOK.with(|s| {
            let mut st = s.borrow_mut();
            st.record_writes = false;
            core::mem::take(&mut st.write_log)
        });
        assert!(
            log.len() >= 20,
            "expected >= 20 device writes/flushes in workload, got {}",
            log.len()
        );
        assert!(cp1_idx > 0 && cp2_idx > cp1_idx && log.len() > cp2_idx);

        // Replay every single device write step and verify RO mount, fsck, and durability.
        let mut replay = base_disk;
        for (step, rec) in log.iter().enumerate() {
            match rec {
                WriteRecord::Block(blk, data) => replay.write_block(*blk, data).unwrap(),
                WriteRecord::Blocks(start, data) => replay.write_blocks(*start, data).unwrap(),
                WriteRecord::Flush => replay.flush().unwrap(),
            }
            let applied = step + 1;

            // 1. Mount RO via nxfs_k_mount and verify durability guarantees.
            let mut crash_img = Box::new(TestImage {
                disk: Mutex::new(replay.clone()),
            });
            let cfs = unsafe { mount(&mut crash_img, nblocks) };
            let mut croot = NxfsKAttr::default();
            assert_eq!(unsafe { nxfs_k_root(cfs, &mut croot) }, 0);
            if applied >= cp1_idx {
                let ca = lookup(cfs, croot.ino, b"a");
                assert_eq!(ca.uid, 99);
                assert_eq!(ca.mode & 0o7777, 0o640);
                let _ = lookup(cfs, croot.ino, b"d1");
                let _ = lookup(cfs, croot.ino, b"chr0");
                let _ = lookup(cfs, croot.ino, b"s_short");
                if applied <= cp2_idx {
                    let csl = lookup(cfs, croot.ino, b"s_long");
                    let mut got = alloc::vec![0u8; 4095];
                    assert_eq!(
                        unsafe { nxfs_k_readlink(cfs, csl.ino, got.as_mut_ptr(), got.len()) },
                        4095
                    );
                    assert_eq!(got, long_target);
                }
            }
            if applied >= cp2_idx {
                let cd1 = lookup(cfs, croot.ino, b"d1");
                let _ = lookup(cfs, cd1.ino, b"b_moved");
            }
            unsafe { nxfs_k_umount(cfs) };

            // 2. Mount RW via engine (including mount_reclaim) and run full fsck.
            let mut vol = Volume::mount(replay.clone(), false, (9000, 0))
                .unwrap_or_else(|e| panic!("RW mount failed at write step {step}: {e:?}"));
            let rep = vol.check();
            assert!(
                rep.ok(),
                "fsck failed at write step {step}/{}: {:?}",
                log.len(),
                rep.problems
            );
        }
    }

    #[test]
    fn phase1_lost_batch_on_write_and_flush_error() {
        for fail_flush in [false, true] {
            reset_write_hook();
            let base = formatted_disk(4096);
            let nblocks = base.total_blocks();
            let mut img = Box::new(TestImage {
                disk: Mutex::new(base),
            });
            let opts = rw_opts(NXFS_K_MNT_DEFER_RECLAIM, 5000, 0);
            let mut fs = ptr::null_mut();
            let dev = (&mut *img as *mut TestImage).cast();
            assert_eq!(unsafe { nxfs_k_mount_ex(dev, nblocks, &opts, &mut fs) }, 0);

            let mut root = NxfsKAttr::default();
            assert_eq!(unsafe { nxfs_k_root(fs, &mut root) }, 0);
            let mut keep = NxfsKAttr::default();
            assert_eq!(
                unsafe {
                    nxfs_k_create(
                        fs,
                        root.ino,
                        b"keep".as_ptr(),
                        4,
                        0o644,
                        0,
                        0,
                        5001,
                        0,
                        &mut keep,
                    )
                },
                0
            );
            assert_eq!(unsafe { nxfs_k_fsync(fs, keep.ino, 5002, 0) }, 0);
            assert_eq!(unsafe { nxfs_k_is_aborted(fs) }, 0);

            // Queue uncommitted mutations in the batch.
            let mut lost = NxfsKAttr::default();
            assert_eq!(
                unsafe {
                    nxfs_k_create(
                        fs,
                        root.ino,
                        b"lost".as_ptr(),
                        4,
                        0o644,
                        0,
                        0,
                        5003,
                        0,
                        &mut lost,
                    )
                },
                0
            );
            let mut lost_dir = NxfsKAttr::default();
            assert_eq!(
                unsafe {
                    nxfs_k_mkdir(
                        fs,
                        root.ino,
                        b"lost_dir".as_ptr(),
                        8,
                        0o755,
                        0,
                        0,
                        5003,
                        0,
                        &mut lost_dir,
                    )
                },
                0
            );

            // Inject write or flush error at commit/fsync.
            WRITE_HOOK.with(|s| {
                let mut st = s.borrow_mut();
                if fail_flush {
                    st.fail_flush_after = Some(0);
                    st.fail_flush_err = -EIO;
                } else {
                    st.fail_write_after = Some(0);
                    st.fail_write_err = -EIO;
                }
            });
            let rc = if fail_flush {
                unsafe { nxfs_k_fsync(fs, keep.ino, 5004, 0) }
            } else {
                unsafe { nxfs_k_commit_batch(fs, 5004, 0) }
            };
            assert_eq!(rc, -EIO);

            // Clear fault injection; abort must remain permanently latched.
            WRITE_HOOK.with(|s| {
                let mut st = s.borrow_mut();
                st.fail_write_after = None;
                st.fail_flush_after = None;
            });
            assert_eq!(unsafe { nxfs_k_is_aborted(fs) }, 1);

            // Sticky -EIO on every subsequent fsync (same inode, root, lost inode),
            // commit_batch, reclaim_step, mutations, and remount RW.
            assert_eq!(unsafe { nxfs_k_fsync(fs, keep.ino, 5005, 0) }, -EIO);
            assert_eq!(unsafe { nxfs_k_fsync(fs, keep.ino, 5006, 0) }, -EIO);
            assert_eq!(unsafe { nxfs_k_fsync(fs, root.ino, 5006, 0) }, -EIO);
            assert_eq!(unsafe { nxfs_k_fsync(fs, lost.ino, 5006, 0) }, -EIO);
            assert_eq!(unsafe { nxfs_k_commit_batch(fs, 5006, 0) }, -EIO);
            let mut more = 0i32;
            let rc = unsafe { nxfs_k_reclaim_step(fs, 16, 1, 5006, 0, &mut more) };
            assert_eq!(rc, -EIO);
            let mut after = NxfsKAttr::default();
            assert_eq!(
                unsafe {
                    nxfs_k_create(
                        fs,
                        root.ino,
                        b"after".as_ptr(),
                        5,
                        0o644,
                        0,
                        0,
                        5007,
                        0,
                        &mut after,
                    )
                },
                -EIO
            );
            let rc = unsafe { nxfs_k_unlink(fs, root.ino, b"keep".as_ptr(), 4, 5007, 0) };
            assert_eq!(rc, -EIO);
            let sa = NxfsKSetAttr {
                valid: NXFS_K_ATTR_MODE,
                mode: 0o600,
                ..NxfsKSetAttr::default()
            };
            let rc = unsafe { nxfs_k_setattr(fs, keep.ino, &sa, 5007, 0, &mut after) };
            assert_eq!(rc, -EIO);
            assert_eq!(unsafe { nxfs_k_remount(fs, &opts) }, -EIO);

            // Reads still serve the last cleanly committed state.
            let got_keep = lookup(fs, root.ino, b"keep");
            assert_eq!(got_keep.ino, keep.ino);
            let mut missing = NxfsKAttr::default();
            assert_eq!(
                unsafe { nxfs_k_lookup(fs, root.ino, b"lost".as_ptr(), 4, &mut missing) },
                -2
            );
            let mut dir = DirContext {
                names: Vec::new(),
                next: 0,
            };
            let emitted = unsafe {
                nxfs_k_readdir(
                    fs,
                    root.ino,
                    0,
                    Some(collect_dir),
                    (&mut dir as *mut DirContext).cast(),
                )
            };
            assert_eq!(emitted, 1);
            assert_eq!(dir.names[0].1, b"keep");

            // Remount RO succeeds without writing; abort stays latched; umount_clean -> -EIO.
            let ro_opts = rw_opts(NXFS_K_MNT_RDONLY, 5008, 0);
            assert_eq!(unsafe { nxfs_k_remount(fs, &ro_opts) }, 0);
            assert_eq!(unsafe { nxfs_k_is_aborted(fs) }, 1);
            assert_eq!(unsafe { nxfs_k_remount(fs, &opts) }, -EIO);
            assert_eq!(unsafe { nxfs_k_umount_clean(fs, 5009, 0) }, -EIO);

            // Underlying disk remains clean and passes fsck on fresh mount.
            let disk = img.disk.lock().unwrap().clone();
            let mut fresh = Volume::mount(disk, false, (6000, 0)).unwrap();
            assert!(fresh.check().ok());
            let froot = fresh.root().unwrap();
            assert!(fresh.lookup(froot, b"keep").is_ok());
            assert_eq!(fresh.lookup(froot, b"lost"), Err(NxfsError::NotFound));
        }
    }
}
