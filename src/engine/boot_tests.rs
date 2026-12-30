// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The boot reader: another subvolume than the default one, and how often it asks the
//! device. (That it reads the same as the engine: `boot_same_tests`.)

use alloc::boxed::Box;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;

use super::boot::{BootScratch, BootVolume};
use super::crypt_store_tests::create_enc_root;
use super::format::{Key, ROOT_INO, T_DEFAULT_SUBVOL, T_INODE};
use super::fs::*;
use super::fs_tests::vol;
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const SYSTEM: u64 = 256;

fn write<D: BlockDevice>(v: &mut Volume<D>, name: &[u8], data: &[u8]) -> InodeRef {
    let root = v.root().unwrap();
    let f = v
        .lookup(root, name)
        .or_else(|_| v.create(root, name, 0o644))
        .unwrap();
    v.write_at(f, 0, data).unwrap();
    v.sync().unwrap();
    f
}

fn read<D: BlockDevice>(
    b: &BootVolume<D>,
    path: &[u8],
    sc: &mut BootScratch,
) -> Result<Vec<u8>, NxfsError> {
    let f = b.lookup(path, sc)?;
    let mut out = vec![0; f.size as usize];
    b.read(&f, 0, &mut out, sc)?;
    Ok(out)
}

fn list<D: BlockDevice>(
    b: &BootVolume<D>,
    sc: &mut BootScratch,
) -> Vec<(u64, Vec<u8>, Result<(), NxfsError>)> {
    let mut out = Vec::new();
    let mut after = 0;
    while let Some(s) = b.next_subvolume(after, sc).unwrap() {
        out.push((s.id, s.name.to_vec(), s.usable));
        after = s.id;
    }
    out
}

/// A system, and two snapshots of it from before its updates.
fn updated_system() -> (Volume<MemoryDisk>, [u64; 2]) {
    let mut v = vol(8192, 1024);
    write(&mut v, b"kernel", &[1; 70_000]);
    let one = v.snapshot(b"before 1", true).unwrap();
    write(&mut v, b"kernel", &[2; 70_000]);
    let two = v.snapshot(b"before 2", false).unwrap();
    write(&mut v, b"kernel", &[3; 70_000]);
    (v, [one, two])
}

#[test]
fn an_older_system_can_be_selected() {
    let (v, [one, two]) = updated_system();
    let dev = v.unmount().unwrap();
    let mut sc = Box::new(BootScratch::new());
    let mut b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!(b.subvolume(), Ok(SYSTEM));
    let all = list(&b, &mut sc);
    let want = [
        (SYSTEM, b"".to_vec(), Ok(())),
        (one, b"before 1".to_vec(), Ok(())),
        (two, b"before 2".to_vec(), Ok(())),
    ];
    assert_eq!(all, want);
    let s = b.next_subvolume(SYSTEM, &mut sc).unwrap().unwrap();
    assert_eq!((s.parent, s.created), (SYSTEM, 1000));

    let newest = b.lookup(b"/kernel", &mut sc).unwrap();
    for (id, byte) in [(SYSTEM, 3), (one, 1), (two, 2)] {
        b.select(id, &mut sc).unwrap();
        assert_eq!(b.subvolume(), Ok(id));
        assert_eq!(read(&b, b"/kernel", &mut sc), Ok(vec![byte; 70_000]));
    }
    // A file of one subvolume is not read in another one.
    let mut out = [0; 10];
    let r = b.read(&newest, 0, &mut out, &mut sc);
    assert_eq!(r, Err(NxfsError::Stale));
    // After an error the same one is selected.
    for none in [0, 1, 4, 255, 999, u64::MAX] {
        assert_eq!(b.select(none, &mut sc), Err(NxfsError::NotFound));
    }
    assert_eq!(b.next_subvolume(u64::MAX, &mut sc), Ok(None));
    assert_eq!(read(&b, b"/kernel", &mut sc), Ok(vec![2; 70_000]));
}

/// The volume opens although the default subvolume does not, whatever is wrong with it.
#[test]
fn a_system_is_there_although_the_default_cannot_be_read() {
    // No subvolume, and a damaged item.
    for value in [&999u64.to_le_bytes()[..], b"junk"] {
        let (mut v, [one, _]) = updated_system();
        v.store.begin().unwrap();
        let key = Key::new(0, T_DEFAULT_SUBVOL, 0);
        v.store.insert(1, key, value).unwrap();
        v.store.commit((2000, 0)).unwrap();
        let dev = v.store.dev.clone();
        let mut sc = Box::new(BootScratch::new());
        let mut b = BootVolume::open(&dev, &mut sc).unwrap();
        assert!(b.subvolume().is_err() && b.is_newest());
        assert_eq!(list(&b, &mut sc).len(), 3);
        b.select(one, &mut sc).unwrap();
        assert_eq!(read(&b, b"/kernel", &mut sc), Ok(vec![1; 70_000]));
    }

    // Its root node is bad, in all commits that there are.
    let (mut v, [one, two]) = updated_system();
    v.select_subvol(two).unwrap();
    for i in 0..20 {
        write(&mut v, b"other", &[i; 5000]);
    }
    let root = v.store.root_of(SYSTEM).unwrap().block;
    let newest = v.store.generation();
    let mut dev = v.store.dev.clone();
    dev.write_block(root, &[0x55; BLOCK_SIZE]).unwrap();
    let mut sc = Box::new(BootScratch::new());
    let mut b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!((b.generation(), b.is_newest()), (newest, true));
    assert_eq!(b.subvolume(), Err(NxfsError::Corrupted));
    assert_eq!(b.select(SYSTEM, &mut sc), Err(NxfsError::Corrupted));
    let r = b.lookup(b"/kernel", &mut sc);
    assert_eq!(r.err(), Some(NxfsError::Corrupted));
    b.select(two, &mut sc).unwrap();
    assert_eq!(read(&b, b"/other", &mut sc), Ok(vec![19; 5000]));
    b.select(one, &mut sc).unwrap();
    assert_eq!(read(&b, b"/kernel", &mut sc), Ok(vec![1; 70_000]));

    // Bad only in the newest commit: the one before has it.
    let (mut v, _) = updated_system();
    let root = v.store.root_of(SYSTEM).unwrap().block;
    let mut dev = v.store.dev.clone();
    dev.write_block(root, &[0x55; BLOCK_SIZE]).unwrap();
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!((b.subvolume(), b.is_newest()), (Ok(SYSTEM), false));

    // The older commits have no better one: the newest it is.
    let (mut v, [_, two]) = updated_system();
    v.select_subvol(two).unwrap();
    for i in 0..20 {
        write(&mut v, b"other", &[i; 5000]);
    }
    let old = v.store.root_of(SYSTEM).unwrap().block;
    v.store.begin().unwrap();
    let key = Key::new(0, T_DEFAULT_SUBVOL, 0);
    v.store.insert(1, key, &999u64.to_le_bytes()).unwrap();
    v.store.commit((2000, 0)).unwrap();
    v.store.begin().unwrap();
    v.store.insert(1, key, &SYSTEM.to_le_bytes()).unwrap();
    let folder = Key::new(ROOT_INO, T_INODE, 0);
    let same = v.store.get(SYSTEM, &folder).unwrap().unwrap();
    v.store.insert(SYSTEM, folder, &same).unwrap();
    v.store.commit((2000, 0)).unwrap();
    let root = v.store.root_of(SYSTEM).unwrap().block;
    let mut dev = v.store.dev.clone();
    for root in [old, root] {
        dev.write_block(root, &[0x55; BLOCK_SIZE]).unwrap();
    }
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!(
        (b.subvolume(), b.is_newest()),
        (Err(NxfsError::Corrupted), true)
    );
}

#[test]
fn what_cannot_be_read_is_said_and_what_is_deleted_is_not_listed() {
    let (mut v, [one, two]) = updated_system();
    let (locked, _) = create_enc_root(&mut v, b"private", 1, 2);
    v.delete_subvol_later(one).unwrap();
    v.sync().unwrap();
    let dev = v.store.dev.clone();
    let mut sc = Box::new(BootScratch::new());
    let mut b = BootVolume::open(&dev, &mut sc).unwrap();
    let all = list(&b, &mut sc);
    let want = [
        (SYSTEM, b"".to_vec(), Ok(())),
        (two, b"before 2".to_vec(), Ok(())),
        (locked, b"private".to_vec(), Err(NxfsError::Locked)),
    ];
    assert_eq!(all, want);
    assert_eq!(b.select(one, &mut sc), Err(NxfsError::NotFound));
    assert_eq!(b.select(locked, &mut sc), Err(NxfsError::Locked));
}

/// More than one leaf of the root tree.
#[test]
fn many_subvolumes_are_listed() {
    let mut v = vol(8192, 1024);
    for i in 0..150 {
        v.snapshot(format!("a longer name {i}").as_bytes(), true)
            .unwrap();
    }
    v.sync().unwrap();
    let want: Vec<_> = v
        .list_subvols()
        .unwrap()
        .into_iter()
        .map(|s| (s.id, s.name, Ok(())))
        .collect();
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&v.store.dev, &mut sc).unwrap();
    assert_eq!(list(&b, &mut sc), want);
    assert_eq!(want.len(), 151);
}

struct Counting(MemoryDisk, Cell<u32>);

impl BlockDevice for Counting {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), i32> {
        self.read_blocks(b, buf)
    }
    fn read_blocks(&self, b: u64, buf: &mut [u8]) -> Result<(), i32> {
        self.1.set(self.1.get() + 1);
        self.0.read_blocks(b, buf)
    }
    fn write_block(&mut self, b: u64, _: &[u8; BLOCK_SIZE]) -> Result<(), i32> {
        panic!("write to block {b}");
    }
    fn total_blocks(&self) -> u64 {
        self.0.total_blocks()
    }
}

/// #94: a loader pays for each call to its firmware.
#[test]
fn a_large_file_takes_few_reads() {
    const LEN: usize = 16 << 20;
    let data: Vec<u8> = (0..LEN).map(|i| (i / 700) as u8).collect();
    for (lz4, most) in [(false, 100), (true, 400)] {
        let dev = MemoryDisk::new(16_384);
        let mut v = match lz4 {
            false => Volume::format_with(dev, UUID, HKEY, (1000, 0), 1024).unwrap(),
            true => Volume::format_lz4(dev, UUID, HKEY, (1000, 0), 1024).unwrap(),
        };
        // (So that the trees are higher than one node.)
        for i in 0..500 {
            let root = v.root().unwrap();
            let f = v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
            v.write_at(f, 0, &[7; 5000]).unwrap();
        }
        let f = write(&mut v, b"image", &[]);
        v.set_compression(f, lz4).unwrap();
        write(&mut v, b"image", &data);
        let dev = Counting(v.unmount().unwrap(), Cell::new(0));
        let mut sc = Box::new(BootScratch::new());
        let b = BootVolume::open(&dev, &mut sc).unwrap();
        let f = b.lookup(b"/image", &mut sc).unwrap();
        dev.1.set(0);
        let mut out = vec![0; LEN];
        assert_eq!(b.read(&f, 0, &mut out, &mut sc), Ok(LEN));
        assert!(out == data);
        let calls = dev.1.get();
        std::println!("lz4 {lz4}: {calls} calls");
        assert!(calls < most, "lz4 {lz4}: {calls} calls");
    }
}

/// Files of many pieces, read from anywhere.
#[test]
fn pieces_and_holes_are_read_as_the_engine_reads_them() {
    let mut rng = Rng(94);
    let mut below = |n: u64| rng.next() % n;
    for lz4 in [false, true] {
        let dev = MemoryDisk::new(16_384);
        let mut v = match lz4 {
            false => Volume::format_with(dev, UUID, HKEY, (1000, 0), 1024).unwrap(),
            true => Volume::format_lz4(dev, UUID, HKEY, (1000, 0), 1024).unwrap(),
        };
        const SIZE: u64 = 6 << 20;
        let f = write(&mut v, b"f", &[]);
        v.set_compression(f, lz4).unwrap();
        for i in 0..1500u32 {
            let (off, len) = (below(SIZE), 1 + below(20_000));
            match below(8) {
                0 => v.fallocate(f, 3, off, len).unwrap(),
                1 => v.fallocate(f, 1, off, len).unwrap(),
                _ => {
                    let _ = v.write_at(f, off, &vec![i as u8; len as usize]).unwrap();
                }
            }
        }
        v.sync().unwrap();
        let size = v.getattr(f).unwrap().size;
        let dev = v.store.dev.clone();
        let mut sc = Box::new(BootScratch::new());
        let b = BootVolume::open(&dev, &mut sc).unwrap();
        let file = b.lookup(b"/f", &mut sc).unwrap();
        for i in 0..400 {
            let (off, len) = match i {
                0 => (0, size),
                _ => (below(size + 5000), below(200_000)),
            };
            let (mut a, mut z) = (vec![9; len as usize], vec![9; len as usize]);
            let n = v.read_at(f, off, &mut a).unwrap();
            assert_eq!(b.read(&file, off, &mut z, &mut sc), Ok(n));
            assert!(a[..n] == z[..n], "lz4 {lz4}: {len} from {off}");
            assert!(z[n..].iter().all(|&x| x == 9));
        }
    }
}

/// A bad block in the middle of a run: an error, and no byte of it in the buffer.
#[test]
fn a_run_with_a_bad_block_leaves_nothing_behind() {
    let mut v = vol(8192, 1024);
    let data = [0xAB; 40 * BLOCK_SIZE];
    write(&mut v, b"f", &data);
    let mut dev = v.unmount().unwrap();
    let mut block = [0; BLOCK_SIZE];
    let holds = |dev: &MemoryDisk, b, block: &mut [u8; BLOCK_SIZE]| {
        dev.read_block(b, block).unwrap();
        block[..] == data[..BLOCK_SIZE]
    };
    let first = (0..8192).find(|&b| holds(&dev, b, &mut block)).unwrap();
    block[5] ^= 1;
    dev.write_block(first + 20, &block).unwrap();
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    let f = b.lookup(b"/f", &mut sc).unwrap();
    let mut out = vec![0; data.len()];
    let r = b.read(&f, 0, &mut out, &mut sc);
    assert_eq!(r, Err(NxfsError::Corrupted));
    assert!(out.iter().all(|&x| x == 0));
    // What lies before and behind it can be read.
    for (off, len) in [(0, 20), (21, 19)] {
        let out = &mut out[..len * BLOCK_SIZE];
        let r = b.read(&f, (off * BLOCK_SIZE) as u64, out, &mut sc);
        assert_eq!(r, Ok(out.len()));
        assert!(out.iter().all(|&x| x == 0xAB));
    }
}
