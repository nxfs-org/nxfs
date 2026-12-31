// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::ctl;
use crate::acl::{self, Acl};
use crate::shutdown::{Connection, Guard, Shutdown, Signals};
use fuser::consts::{
    FOPEN_CACHE_DIR, FOPEN_KEEP_CACHE, FUSE_ASYNC_READ, FUSE_AUTO_INVAL_DATA, FUSE_DO_READDIRPLUS,
    FUSE_DONT_MASK, FUSE_PARALLEL_DIROPS, FUSE_POSIX_ACL, FUSE_WRITE_CACHE, FUSE_WRITE_KILL_PRIV,
    FUSE_WRITEBACK_CACHE,
};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyLseek, ReplyOpen,
    ReplyStatfs, ReplyWrite, ReplyXattr, Request, TimeOrNow,
};
use libc::{EINVAL, ENOSYS, ERANGE};
use nxfs::NxfsError;
use nxfs::engine::format::{MAX_NAME, ROOT_INO};
use nxfs::engine::fs::{
    AtimeMode, Class, Cost, Discards, Durability, INODE_APPEND, INODE_COMPRESS, INODE_IMMUTABLE,
    InodeItem, InodeRef, MountOptions, RECLAIM_ITEMS_PER_TXN, RENAME_EXCHANGE, RENAME_WHITEOUT,
    S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, SetAttr, Strip,
    SubvolInfo, Volume,
};
use nxfs::engine::fsck::{CheckOptions, format_report};
use nxfs::engine::fsck_online::OnlineCheckCursor;
use nxfs::engine::send::{SendCursor, SendOptions};
use nxfs::storage::{BLOCK_SIZE, BlockDevice};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, OnceLock, PoisonError, RwLock};
use std::sync::{RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod acls;
mod attr;
mod calls;
mod commit;
mod control;
mod faults;
mod frontend;
mod options;
mod privileges;
mod protected;
mod rebuild;
mod serve;
mod stats;
mod volume_lock;
mod workers;
mod writeback;
mod xattr;

use acls::*;
use attr::*;
use commit::*;
use control::*;
use frontend::*;
pub(crate) use options::*;
use privileges::*;
pub(crate) use rebuild::*;
pub(crate) use serve::*;
use stats::*;
use volume_lock::*;
use workers::*;
use writeback::*;
use xattr::*;

std::thread_local! {
    /// The inode whose set-id bits the running call has cleared. The kernel
    /// leaves that to us and does not ask for the mode again, so it must be
    /// told before the reply (`Nxfs::tell_cleared`).
    static CLEARED_SET_ID: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests;
