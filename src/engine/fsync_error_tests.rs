// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A completed call that a failed commit dropped must never be reported
//! durable by a later `fsync` or `sync` (power-cut test, 2026-12-16).
use alloc::rc::Rc;
use core::cell::Cell;

use super::fs::{AtimeMode, Durability, InodeRef, MountOptions, Volume};
use super::tests::{HKEY, UUID};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Fail {
    None,
    Writes,
    Flushes,
}

pub(super) struct Disk {
    inner: MemoryDisk,
    fail: Rc<Cell<Fail>>,
}

impl BlockDevice for Disk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        if self.fail.get() == Fail::Writes {
            return Err(libc::EIO);
        }
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn flush(&mut self) -> Result<(), i32> {
        if self.fail.get() == Fail::Flushes {
            return Err(libc::EIO);
        }
        self.inner.flush()
    }
}

/// Two files written in one open batch.
pub(super) fn two_files() -> (Volume<Disk>, Rc<Cell<Fail>>, InodeRef, InodeRef) {
    let fail = Rc::new(Cell::new(Fail::None));
    let disk = Disk {
        inner: MemoryDisk::new(16_384),
        fail: fail.clone(),
    };
    let mut v = Volume::format(disk, UUID, HKEY, (50, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 100_000,
    })
    .unwrap();
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    v.sync().unwrap();
    v.write_at(a, 0, &[1u8; 9000]).unwrap();
    v.write_at(b, 0, &[2u8; 9000]).unwrap();
    (v, fail, a, b)
}

#[test]
fn fsync_after_another_files_failed_fsync_reports_the_loss() {
    for how in [Fail::Writes, Fail::Flushes] {
        let (mut v, fail, a, b) = two_files();
        fail.set(how);
        assert!(v.fsync(a).is_err(), "{how:?}: fsync(a)");
        assert!(
            v.fsync(b).is_err(),
            "{how:?}: fsync(b) reported dropped data as durable"
        );
    }
}

#[test]
fn fsync_after_a_failed_background_commit_reports_the_loss() {
    for how in [Fail::Writes, Fail::Flushes] {
        let (mut v, fail, a, b) = two_files();
        fail.set(how);
        assert!(v.commit_batch().is_err(), "{how:?}: background commit");
        fail.set(Fail::None);
        assert!(v.fsync(a).is_err(), "{how:?}: fsync(a) after the loss");
        assert!(v.fsync(b).is_err(), "{how:?}: fsync(b) after the loss");
    }
}

/// Once a batch is lost, a call that changes something must not succeed: it
/// would vanish as well, without an error to anyone who does not `fsync`.
/// Reading goes on, from the last commit.
#[test]
fn changes_after_a_failed_commit_are_refused_and_reads_go_on() {
    for per_call in [false, true] {
        for how in [Fail::Writes, Fail::Flushes] {
            let ctx = alloc::format!("{how:?}, per call {per_call}");
            let (v, fail, a, _) = two_files();
            // Reads that are due to update the access time as well.
            let opts = MountOptions {
                atime: AtimeMode::Relatime,
                ..Default::default()
            };
            let dev = v.unmount().unwrap();
            let mut v = Volume::mount_with(dev, false, (100, 0), &opts).unwrap();
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 100_000,
            })
            .unwrap();
            let root = v.root().unwrap();
            if per_call {
                v.set_durability(Durability::PerCall).unwrap();
            }
            let r = if per_call {
                fail.set(how);
                v.write_at(a, 0, &[3u8; 9000]).map(|_| ())
            } else {
                v.write_at(a, 0, &[3u8; 9000]).unwrap();
                fail.set(how);
                v.commit_batch()
            };
            assert!(r.is_err(), "{ctx}");
            if !per_call || how == Fail::Flushes {
                fail.set(Fail::None);
                let io = Some(crate::error::NxfsError::Io);
                assert_eq!(v.create(root, b"c", 0o644).err(), io, "{ctx}");
                assert_eq!(v.mkdir(root, b"d", 0o755).err(), io, "{ctx}");
                assert_eq!(v.unlink(root, b"b").err(), io, "{ctx}");
                assert_eq!(v.rename(root, b"b", root, b"e", 0).err(), io, "{ctx}");
                assert_eq!(v.truncate(a, 1).err(), io, "{ctx}");
                assert_eq!(v.set_xattr(a, b"user.k", b"v", 0).err(), io, "{ctx}");
                assert_eq!(v.snapshot(b"s", true).err(), io, "{ctx}");
            }
            let mut buf = [0u8; 9000];
            let b = v.lookup(root, b"b").unwrap();
            for (f, want) in [(a, 1u8), (b, 2)] {
                assert_eq!(v.read_at(f, 0, &mut buf), Ok(9000), "{ctx}");
                assert!(buf.iter().all(|x| *x == want), "{ctx}");
            }
            assert_eq!(v.readdir(root, 0, 10).unwrap().len(), 2, "{ctx}");
        }
    }
}

/// The same after a call that commits on its own (`-o sync`, a snapshot, a
/// nearly full volume): the flush failed, so the device may have lost
/// anything that it had only in its cache.
#[test]
fn fsync_after_a_failed_commit_of_a_single_call_reports_it() {
    for snapshot in [false, true] {
        let (mut v, fail, a, b) = two_files();
        v.sync().unwrap();
        if !snapshot {
            v.set_durability(Durability::PerCall).unwrap();
        }
        fail.set(Fail::Flushes);
        let r = if snapshot {
            v.snapshot(b"s", true).map(|_| ())
        } else {
            v.write_at(a, 0, &[3; 100]).map(|_| ())
        };
        let io = Err(crate::error::NxfsError::Io);
        assert_eq!(r, io, "snapshot {snapshot}");
        fail.set(Fail::None);
        assert_eq!(v.fsync(b), io, "snapshot {snapshot}: fsync");
        assert_eq!(v.sync(), io, "snapshot {snapshot}: sync");
        assert_eq!(v.commit_batch(), io, "snapshot {snapshot}: commit_batch");
        assert!(v.unmount().is_err(), "snapshot {snapshot}: unmount");
    }
}

/// What a failed commit took along is not "deleted": its numbers are at or
/// above the saved counter, which an encrypted root keeps in its own tree.
#[test]
fn an_inode_that_a_failed_commit_took_is_told_from_a_deleted_one() {
    use super::crypt_store_tests::create_enc_root;
    for encrypted in [false, true] {
        let (mut v, fail, a, _) = two_files();
        if encrypted {
            v.sync().unwrap();
            let (enc, key) = create_enc_root(&mut v, b"enc", 7, 40);
            v.crypt_unlock(enc, &key).unwrap();
            v.select_subvol(enc).unwrap();
        }
        let root = v.root().unwrap();
        let kept = v.create(root, b"kept", 0o644).unwrap();
        let gone = v.create(root, b"gone", 0o644).unwrap();
        v.unlink(root, b"gone").unwrap();
        v.sync().unwrap();
        let lost = v.create(root, b"lost", 0o644).unwrap();
        assert!(!v.may_be_lost(gone.ino) && !v.may_be_lost(u64::MAX));
        fail.set(Fail::Writes);
        assert!(v.sync().is_err());
        for r in [gone, lost] {
            let r = v.inode_ref(r.ino);
            assert_eq!(r, Err(crate::error::NxfsError::NotFound), "{encrypted}");
        }
        assert!(v.may_be_lost(lost.ino), "{encrypted}");
        assert!(!v.may_be_lost(gone.ino), "{encrypted}");
        for r in [a, kept, gone, lost] {
            assert_eq!(v.fsync(r), Err(crate::error::NxfsError::Io), "{encrypted}");
        }
    }
}
