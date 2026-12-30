// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A single volume smaller than its device (a
//! partition enlarged later, or `mkfs` of part of a block device). The
//! primary label gives the volume size; the backup label and ring sit at
//! the end of the volume. Pools keep the exact-size rule.

use alloc::boxed::Box;
use alloc::vec;

use super::boot::{BootScratch, BootVolume};
use super::format::*;
use super::fs::*;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const T0: (u64, u32) = (1000, 0);
const N: u64 = 4096;

/// A volume of `n` blocks with one file `/f` holding `data`, unmounted.
fn image(n: u64, uuid: [u8; 16], data: &[u8]) -> MemoryDisk {
    let mut v = Volume::format(MemoryDisk::new(n as usize), uuid, HKEY, T0).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, data).unwrap();
    v.unmount().unwrap()
}

/// `d` grown to `n` blocks; the new space is zero.
fn grow(d: &MemoryDisk, n: u64) -> MemoryDisk {
    let mut g = MemoryDisk::new(n as usize);
    let mut b = [0u8; BLOCK_SIZE];
    for i in 0..d.total_blocks() {
        d.read_block(i, &mut b).unwrap();
        g.write_block(i, &b).unwrap();
    }
    g
}

fn read_f<D: BlockDevice>(v: &mut Volume<D>) -> vec::Vec<u8> {
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f").unwrap();
    let a = v.getattr(f).unwrap();
    let mut buf = vec![0u8; a.size as usize];
    v.read_at(f, 0, &mut buf).unwrap();
    buf
}

fn boot_read(dev: &MemoryDisk) -> core::result::Result<vec::Vec<u8>, NxfsError> {
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(dev, &mut sc)?;
    let f = b.lookup(b"/f", &mut sc)?;
    let mut buf = vec![0u8; f.size as usize];
    b.read(&f, 0, &mut buf, &mut sc)?;
    Ok(buf)
}

/// A device that fails the test on any write.
struct NoWrite(MemoryDisk);

impl BlockDevice for NoWrite {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.0.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, _buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        panic!("write to block {b}");
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        Ok(())
    }
    fn total_blocks(&self) -> u64 {
        self.0.total_blocks()
    }
}

fn zero(d: &mut MemoryDisk, b: u64) {
    d.write_block(b, &[0u8; BLOCK_SIZE]).unwrap();
}

/// Mount, write, remount, check and boot-read a volume on a larger device;
/// nothing past the volume is touched.
#[test]
fn volume_smaller_than_device_mounts_and_stays_in_its_blocks() {
    let d = grow(&image(N, UUID, b"hello"), N + 3000);
    let mut v = Volume::mount(d, false, T0).unwrap();
    assert_eq!(v.store.committed.total_blocks, N);
    assert_eq!(read_f(&mut v), b"hello");
    let root = v.root().unwrap();
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &[7u8; 100_000]).unwrap();
    let d = v.unmount().unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    for i in N..N + 3000 {
        d.read_block(i, &mut b).unwrap();
        assert!(
            b.iter().all(|&x| x == 0),
            "block {i} past the volume written"
        );
    }
    assert_eq!(boot_read(&d).unwrap(), b"hello");
    let mut v = Volume::mount(d, false, T0).unwrap();
    let r = v.check();
    assert!(r.problems.is_empty(), "{:?}", r.problems);
    assert_eq!(read_f(&mut v), b"hello");
}

/// Without the first two labels a volume that fills its device is mounted by the
/// one at its end, and the mount mends the others. (The boot reader does not know
/// the size of the device: FORMAT 9.)
#[test]
fn full_device_volume_mounts_from_backup_label() {
    let mut d = image(N, UUID, b"hello");
    zero(&mut d, 16);
    assert_eq!(boot_read(&d).unwrap(), b"hello");
    zero(&mut d, 48);
    assert_eq!(boot_read(&d).err(), Some(NxfsError::Corrupted));
    let mut v = Volume::mount(d, false, T0).unwrap();
    assert_eq!(read_f(&mut v), b"hello");
    let d = v.unmount().unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    for place in [16, 48] {
        d.read_block(place, &mut b).unwrap();
        assert!(Label::decode(&b, place).is_ok(), "label {place} mended");
    }
}

/// The first two labels destroyed on a volume smaller than its device: the third
/// cannot be located, and the mount fails cleanly with Corrupted, writing
/// nothing (documented limit).
#[test]
fn smaller_volume_without_primary_label_fails_cleanly() {
    let mut d = grow(&image(N, UUID, b"hello"), N + 3000);
    zero(&mut d, 16);
    zero(&mut d, 48);
    assert_eq!(boot_read(&d).err(), Some(NxfsError::Corrupted));
    let r = Volume::mount(NoWrite(d), false, T0);
    let Err(e) = r else {
        panic!("mounted without a primary label")
    };
    assert_eq!(e, NxfsError::Corrupted);
}

/// A stale tail: volume A filled the device, then volume B was formatted
/// on its first blocks without clearing A's backup label and ring (an
/// older mkfs, or a partition enlarged over old data). B mounts by its
/// primary label and never reads A's tail.
#[test]
fn smaller_volume_over_a_stale_tail_mounts_by_its_primary() {
    let a = image(N + 3000, [0xaa; 16], b"volume A");
    let b = image(N, UUID, b"volume B");
    let mut d = a.clone();
    let mut buf = [0u8; BLOCK_SIZE];
    for i in 0..N {
        b.read_block(i, &mut buf).unwrap();
        d.write_block(i, &buf).unwrap();
    }
    assert_eq!(boot_read(&d).unwrap(), b"volume B");
    let mut v = Volume::mount(d, false, T0).unwrap();
    assert_eq!(v.store.label.volume_uuid, UUID);
    assert_eq!(read_f(&mut v), b"volume B");
    let r = v.check();
    assert!(r.problems.is_empty(), "{:?}", r.problems);
}

/// With the first labels destroyed, a valid device-end label of another
/// volume must never be used. Here A is intact apart from blocks 16 to 48,
/// which hold B's (destroyed) labels and B's primary ring:
/// A would mount from its device-end label and ring, but B's slots in the
/// primary ring show that the device-end label is not this volume's, so
/// the mount and the boot reader fail with Corrupted and write nothing.
#[test]
fn stale_device_end_label_of_another_volume_is_never_used() {
    let a = image(N + 3000, [0xaa; 16], b"volume A");
    let b = image(N, UUID, b"volume B");
    let mut buf = [0u8; BLOCK_SIZE];
    // Control: A with its own primary ring and no primary label mounts
    // from its device-end copies (the full-device redundancy).
    let mut own = a.clone();
    zero(&mut own, 16);
    zero(&mut own, 48);
    let mut v = Volume::mount(own, true, T0).unwrap();
    assert_eq!(read_f(&mut v), b"volume A");
    // B's primary ring over A, no primary label.
    let mut d = a.clone();
    for i in RING_A..RING_A + RING_SLOTS {
        b.read_block(i, &mut buf).unwrap();
        d.write_block(i, &buf).unwrap();
    }
    zero(&mut d, 16);
    zero(&mut d, 48);
    assert_eq!(boot_read(&d).err(), Some(NxfsError::Corrupted));
    let r = Volume::mount(NoWrite(d), false, T0);
    let Err(e) = r else {
        panic!("mounted volume A's stale label")
    };
    assert_eq!(e, NxfsError::Corrupted);
}

/// A smaller volume B over a stale whole-device volume A, with B's own
/// tail label (at B's end, not the device's) damaged: B mounts from its
/// primary alone, A's device-end label is ignored, and the mount's label
/// repair rewrites B's tail copy, never the device tail.
#[test]
fn damaged_volume_tail_label_is_repaired_at_the_volume_tail_only() {
    let a = image(N + 3000, [0xaa; 16], b"volume A");
    let b = image(N, UUID, b"volume B");
    let mut d = a.clone();
    let mut buf = [0u8; BLOCK_SIZE];
    for i in 0..N {
        b.read_block(i, &mut buf).unwrap();
        d.write_block(i, &buf).unwrap();
    }
    let vol_tail = N - TAIL_BLOCKS;
    let dev_tail = N + 3000 - TAIL_BLOCKS;
    d.read_block(dev_tail, &mut buf).unwrap();
    let a_label = buf;
    assert_eq!(
        Label::decode(&a_label, dev_tail).unwrap().volume_uuid,
        [0xaa; 16]
    );
    zero(&mut d, vol_tail);
    let mut v = Volume::mount(d, false, T0).unwrap();
    assert_eq!(v.store.label.volume_uuid, UUID);
    assert_eq!(read_f(&mut v), b"volume B");
    let d = v.unmount().unwrap();
    d.read_block(vol_tail, &mut buf).unwrap();
    let healed = Label::decode(&buf, vol_tail).expect("volume-tail label repaired");
    assert_eq!((healed.volume_uuid, healed.format_blocks), (UUID, N));
    d.read_block(dev_tail, &mut buf).unwrap();
    assert!(buf == a_label, "device-end block must not be written");
}

/// A device smaller than the volume is still rejected.
#[test]
fn device_smaller_than_volume_is_rejected() {
    let d = image(N, UUID, b"hello");
    let mut s = MemoryDisk::new((N - 100) as usize);
    let mut buf = [0u8; BLOCK_SIZE];
    for i in 0..N - 100 {
        d.read_block(i, &mut buf).unwrap();
        s.write_block(i, &buf).unwrap();
    }
    assert!(Volume::mount(s, false, T0).is_err());
}
