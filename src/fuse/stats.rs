// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// How many transactions of freeing a tick does although programs are busy.
pub(super) const TICK_RECLAIM_TXNS: u64 = 16;
/// How long freeing keeps the volume locked at a time (one transaction can take longer).
pub(super) const RECLAIM_HOLD: Duration = Duration::from_millis(20);
/// The least time that others get between two such times.
pub(super) const RECLAIM_PAUSE: Duration = Duration::from_millis(10);
/// A snapshot waits so long for the freeing of what was deleted before, while the others go
/// on. What is left then is freed later.
pub(super) const FREE_BEFORE_SNAPSHOT: Duration = Duration::from_secs(600);
/// With plenty of room one transaction of freeing takes so many items, and may need so
/// many blocks: each one is a commit.
pub(super) const ROOMY_ITEMS: usize = 2048;
pub(super) const ROOMY_BLOCKS: u64 = 48 * 1024;
/// How long telling the device about free blocks keeps the volume locked at a time (one
/// call can take longer), and how many times as long the others get then.
pub(super) const DISCARD_HOLD: Duration = Duration::from_millis(2);
pub(super) const DISCARD_PAUSE: u32 = 10;
/// The same at the end of the mount, for everything that is left.
pub(super) const DISCARD_AT_END: Duration = Duration::from_secs(1);

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Op {
    Destroy = 0,
    Lookup,
    Getattr,
    Setattr,
    Readlink,
    Mknod,
    Mkdir,
    Unlink,
    Rmdir,
    Symlink,
    Rename,
    Link,
    Open,
    Opendir,
    Releasedir,
    Read,
    Write,
    CopyRange,
    Release,
    Fsync,
    Fsyncdir,
    Readdir,
    Readdirplus,
    Statfs,
    Setxattr,
    Getxattr,
    Listxattr,
    Removexattr,
    Create,
    Fallocate,
    Lseek,
    CommitTick,
}

pub(super) const OP_COUNT: usize = 32;

pub(super) const ALL_OPS: [Op; OP_COUNT] = [
    Op::Destroy,
    Op::Lookup,
    Op::Getattr,
    Op::Setattr,
    Op::Readlink,
    Op::Mknod,
    Op::Mkdir,
    Op::Unlink,
    Op::Rmdir,
    Op::Symlink,
    Op::Rename,
    Op::Link,
    Op::Open,
    Op::Opendir,
    Op::Releasedir,
    Op::Read,
    Op::Write,
    Op::CopyRange,
    Op::Release,
    Op::Fsync,
    Op::Fsyncdir,
    Op::Readdir,
    Op::Readdirplus,
    Op::Statfs,
    Op::Setxattr,
    Op::Getxattr,
    Op::Listxattr,
    Op::Removexattr,
    Op::Create,
    Op::Fallocate,
    Op::Lseek,
    Op::CommitTick,
];

impl Op {
    /// The calls that `-o dirsync` makes synchronous (mount(8)).
    pub(super) fn changes_a_directory(self) -> bool {
        matches!(
            self,
            Op::Create
                | Op::Mknod
                | Op::Mkdir
                | Op::Unlink
                | Op::Rmdir
                | Op::Symlink
                | Op::Rename
                | Op::Link
        )
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Op::Destroy => "destroy",
            Op::Lookup => "lookup",
            Op::Getattr => "getattr",
            Op::Setattr => "setattr",
            Op::Readlink => "readlink",
            Op::Mknod => "mknod",
            Op::Mkdir => "mkdir",
            Op::Unlink => "unlink",
            Op::Rmdir => "rmdir",
            Op::Symlink => "symlink",
            Op::Rename => "rename",
            Op::Link => "link",
            Op::Open => "open",
            Op::Opendir => "opendir",
            Op::Releasedir => "releasedir",
            Op::Read => "read",
            Op::Write => "write",
            Op::CopyRange => "copy_file_range",
            Op::Release => "release",
            Op::Fsync => "fsync",
            Op::Fsyncdir => "fsyncdir",
            Op::Readdir => "readdir",
            Op::Readdirplus => "readdirplus",
            Op::Statfs => "statfs",
            Op::Setxattr => "setxattr",
            Op::Getxattr => "getxattr",
            Op::Listxattr => "listxattr",
            Op::Removexattr => "removexattr",
            Op::Create => "create",
            Op::Fallocate => "fallocate",
            Op::Lseek => "lseek",
            Op::CommitTick => "commit_tick",
        }
    }
}

pub(super) struct FuseStats {
    pub(super) enabled: AtomicBool,
    pub(super) reported: AtomicBool,
    pub(super) count: [AtomicU64; OP_COUNT],
    wait_ns: [AtomicU64; OP_COUNT],
    work_ns: [AtomicU64; OP_COUNT],
    pub(super) bytes: [AtomicU64; OP_COUNT],
}

impl FuseStats {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            reported: AtomicBool::new(false),
            count: std::array::from_fn(|_| AtomicU64::new(0)),
            wait_ns: std::array::from_fn(|_| AtomicU64::new(0)),
            work_ns: std::array::from_fn(|_| AtomicU64::new(0)),
            bytes: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    pub(super) fn from_env() -> Self {
        Self::new(std::env::var("NXFS_FUSE_STATS").as_deref() == Ok("1"))
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(super) fn record(&self, op: Op, wait: Duration, work: Duration, bytes: u64) {
        if !self.is_enabled() {
            return;
        }
        let idx = op as usize;
        self.count[idx].fetch_add(1, Ordering::Relaxed);
        self.wait_ns[idx].fetch_add(wait.as_nanos() as u64, Ordering::Relaxed);
        self.work_ns[idx].fetch_add(work.as_nanos() as u64, Ordering::Relaxed);
        self.bytes[idx].fetch_add(bytes, Ordering::Relaxed);
    }

    pub(super) fn report(&self) -> String {
        let mut rows: Vec<(Op, u64, u64, u64, u64)> = Vec::new();
        for &op in &ALL_OPS {
            let idx = op as usize;
            let c = self.count[idx].load(Ordering::Relaxed);
            if c > 0 {
                rows.push((
                    op,
                    c,
                    self.wait_ns[idx].load(Ordering::Relaxed),
                    self.work_ns[idx].load(Ordering::Relaxed),
                    self.bytes[idx].load(Ordering::Relaxed),
                ));
            }
        }
        rows.sort_by(|a, b| {
            b.3.cmp(&a.3)
                .then_with(|| (a.0 as usize).cmp(&(b.0 as usize)))
        });
        let mut out = format!(
            "{:<14} {:>8} {:>10} {:>10} {:>10} {:>14}\n",
            "op", "count", "wait_ms", "work_ms", "avg_us", "bytes"
        );
        for (op, c, w_ns, work_ns, b) in rows {
            let wait_ms = w_ns as f64 / 1_000_000.0;
            let work_ms = work_ns as f64 / 1_000_000.0;
            let avg_us = work_ns as f64 / (c as f64 * 1_000.0);
            let _ = writeln!(
                out,
                "{:<14} {:>8} {:>10.3} {:>10.3} {:>10.1} {:>14}",
                op.name(),
                c,
                wait_ms,
                work_ms,
                avg_us,
                b
            );
        }
        out
    }

    pub(super) fn print_once(&self) {
        if self.is_enabled() && !self.reported.swap(true, Ordering::AcqRel) {
            eprintln!("{}", self.report().trim_end());
        }
    }
}
