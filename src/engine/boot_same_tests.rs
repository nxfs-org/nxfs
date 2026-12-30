// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The reference boot reader agrees with the engine, allocates
//! nothing, and never returns unverified bytes.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::fs::*;
use super::fs_tests::vol;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

/// Every regular file under `dir` (path, inode), recursively.
fn files<D: BlockDevice>(
    v: &mut Volume<D>,
    dir: InodeRef,
    prefix: &str,
    out: &mut Vec<(Vec<u8>, InodeRef)>,
) {
    let mut cookie = 0;
    loop {
        let ents = v.readdir(dir, cookie, 256).unwrap();
        if ents.is_empty() {
            return;
        }
        for e in ents {
            cookie = e.next;
            let r = v.inode_ref(e.ino).unwrap();
            let a = v.getattr(r).unwrap();
            let p = alloc::format!("{prefix}/{}", core::str::from_utf8(&e.name).unwrap());
            if a.is_dir() {
                files(v, r, &p, out);
            } else if a.mode & S_IFMT == S_IFREG {
                out.push((p.into_bytes(), r));
            }
        }
    }
}

/// Read every regular file through the boot reader and the engine; they
/// must agree byte for byte. Returns the number of files compared.
fn agree<D: BlockDevice>(v: &mut Volume<D>, dev: &D, mask: Option<u64>) -> usize {
    let root = v.root().unwrap();
    let mut list = Vec::new();
    files(v, root, "", &mut list);
    let mut sc = Box::new(BootScratch::new());
    let mut b = BootVolume::open(dev, &mut sc).unwrap();
    if let Some(m) = mask {
        b.set_hash_mask_for_tests(m);
    }
    for (path, r) in &list {
        let a = v.getattr(*r).unwrap();
        let f = b
            .lookup(path, &mut sc)
            .unwrap_or_else(|e| panic!("{path:?}: {e:?}"));
        assert_eq!((f.ino, f.size), (r.ino, a.size), "{path:?}");
        let mut want = vec![0u8; a.size as usize];
        v.read_at(*r, 0, &mut want).unwrap();
        let mut got = vec![0u8; a.size as usize];
        assert_eq!(
            b.read(&f, 0, &mut got, &mut sc).unwrap(),
            want.len(),
            "{path:?}"
        );
        assert!(got == want, "{path:?}: contents differ");
        // An unaligned window too.
        if a.size > 10_000 {
            let mut w = vec![0u8; 7_001];
            let n = b.read(&f, 4_093, &mut w, &mut sc).unwrap();
            assert_eq!(&w[..n], &want[4_093..4_093 + n], "{path:?}: window");
        }
    }
    assert!(matches!(
        b.lookup(b"/no/such", &mut sc),
        Err(NxfsError::NotFound)
    ));
    list.len()
}

fn populate<D: BlockDevice>(v: &mut Volume<D>) {
    let root = v.root().unwrap();
    let boot = v.mkdir(root, b"boot", 0o755).unwrap();
    let k = v.create(boot, b"kernel.elf", 0o644).unwrap();
    let kernel: Vec<u8> = (0..700_000usize)
        .map(|x| (x * 31 + x / 4096) as u8)
        .collect();
    v.write_at(k, 0, &kernel).unwrap();
    for (name, size) in [
        (&b"empty"[..], 0usize),
        (b"one", 1),
        (b"block", 4096),
        (b"odd", 4095),
    ] {
        let f = v.create(root, name, 0o644).unwrap();
        v.write_at(f, 0, &vec![size as u8 ^ 0x5a; size]).unwrap();
    }
    // Sparse with holes, partly overwritten, preallocated.
    let sp = v.create(root, b"sparse", 0o644).unwrap();
    v.write_at(sp, 3 * 4096, &[1u8; 5000]).unwrap();
    v.write_at(sp, 40 * 4096 + 7, &[2u8; 9000]).unwrap();
    v.write_at(sp, 3 * 4096 + 100, &[3u8; 200]).unwrap();
    let pa = v.create(root, b"prealloc", 0o644).unwrap();
    v.fallocate(pa, 0, 0, 20 * 4096).unwrap();
    v.write_at(pa, 5 * 4096, &[4u8; 4096]).unwrap();
    // A large directory (multi-level tree).
    let many = v.mkdir(root, b"many", 0o755).unwrap();
    for i in 0..1500u32 {
        let f = v
            .create(many, alloc::format!("file-{i:05}").as_bytes(), 0o644)
            .unwrap();
        if i % 97 == 0 {
            v.write_at(f, 0, &i.to_le_bytes()).unwrap();
        }
    }
}

#[test]
fn boot_reader_agrees_with_the_engine() {
    let mut v = vol(16_384, 1024);
    populate(&mut v);
    let dev = v.store.dev.clone();
    let n = agree(&mut v, &dev, None);
    assert!(n > 1500, "{n} files compared");
}

#[test]
fn boot_reader_reads_lz4_extents_whole_and_trimmed() {
    let dev = MemoryDisk::new(16_384);
    let mut v = Volume::format_lz4(dev, UUID, HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    let z = v.create(root, b"z", 0o644).unwrap();
    v.set_compression(z, true).unwrap();
    let text: Vec<u8> = b"nxfs boot reader "
        .iter()
        .cycle()
        .take(300_000)
        .copied()
        .collect();
    v.write_at(z, 0, &text).unwrap();
    v.write_at(z, 70_000, &[7u8; 9_000]).unwrap(); // trims compressed pieces
    v.truncate(z, 250_001).unwrap();
    populate(&mut v);
    let dev = v.store.dev.clone();
    agree(&mut v, &dev, None);
}

#[test]
fn boot_reader_follows_hash_collision_chains() {
    let mut v = vol(8192, 1024);
    v.set_hash_mask_for_tests(0x3);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    for i in 0..200u32 {
        let f = v
            .create(d, alloc::format!("c{i}").as_bytes(), 0o644)
            .unwrap();
        v.write_at(f, 0, alloc::format!("content {i}").as_bytes())
            .unwrap();
    }
    let dev = v.store.dev.clone();
    agree(&mut v, &dev, Some(0x3));
}

#[test]
fn boot_reader_resolves_the_default_subvolume() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"kernel", 0o644).unwrap();
    v.write_at(f, 0, b"old kernel").unwrap();
    let snap = v.snapshot(b"rollback", true).unwrap();
    v.write_at(f, 0, b"NEW kernel").unwrap();
    let dev = v.store.dev.clone();
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    let k = b.lookup(b"kernel", &mut sc).unwrap();
    let mut buf = [0u8; 10];
    b.read(&k, 0, &mut buf, &mut sc).unwrap();
    assert_eq!(&buf, b"NEW kernel");
    // Rollback: the snapshot becomes the default subvolume.
    v.set_default_subvol(snap).unwrap();
    let dev = v.store.dev.clone();
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    assert_eq!(b.subvolume(), Ok(snap));
    let k = b.lookup(b"kernel", &mut sc).unwrap();
    b.read(&k, 0, &mut buf, &mut sc).unwrap();
    assert_eq!(&buf, b"old kernel");
}

#[test]
fn boot_reader_allocates_nothing() {
    let mut v = vol(16_384, 1024);
    populate(&mut v);
    let dev = v.store.dev.clone();
    let mut sc = Box::new(BootScratch::new());
    let mut out = vec![0u8; 700_000];
    let ((), peak) = super::windows_tests::peak_of(|| {
        let b = BootVolume::open(&dev, &mut sc).unwrap();
        let f = b.lookup(b"/boot/kernel.elf", &mut sc).unwrap();
        assert_eq!(b.read(&f, 0, &mut out, &mut sc).unwrap(), 700_000);
        let _ = b.lookup(b"/many/file-01455", &mut sc).unwrap();
    });
    assert_eq!(peak, 0, "the boot reader allocated {peak} bytes");
}

fn flip(d: &mut MemoryDisk, b: u64, at: usize) {
    let mut x = [0u8; BLOCK_SIZE];
    d.read_block(b, &mut x).unwrap();
    x[at] ^= 0x10;
    d.write_block(b, &x).unwrap();
}

#[test]
fn boot_reader_never_returns_damaged_bytes() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"k", 0o644).unwrap();
    v.write_at(f, 0, &vec![9u8; 50_000]).unwrap();
    let maps = v.extent_maps();
    let (&data, _) = maps.data_extents.iter().next().unwrap();
    let node = v.store.root_of(super::format::FIRST_SUBVOL).unwrap().block;
    let mut dev = v.store.dev.clone();
    flip(&mut dev, data + 2, 77);
    let mut sc = Box::new(BootScratch::new());
    let b = BootVolume::open(&dev, &mut sc).unwrap();
    assert!(b.is_newest());
    let k = b.lookup(b"k", &mut sc).unwrap();
    let mut out = vec![0u8; 50_000];
    assert!(matches!(
        b.read(&k, 0, &mut out, &mut sc),
        Err(NxfsError::Corrupted)
    ));
    // A damaged root node in the newest commit: the reader, which writes nothing, takes
    // the next older one (FORMAT 9). The engine stays with the newest, for an older one
    // cannot be repaired, and says that the subvolume is damaged (FORMAT 3.3, step 5).
    let newest = v.store.committed.generation;
    let mut dev2 = v.store.dev.clone();
    flip(&mut dev2, node, 500);
    let b = BootVolume::open(&dev2, &mut sc).unwrap();
    assert!(b.generation() < newest, "the damaged commit is not used");
    assert!(!b.is_newest());
    match b.lookup(b"k", &mut sc) {
        Ok(f) => {
            let mut x = vec![0u8; f.size as usize];
            b.read(&f, 0, &mut x, &mut sc).unwrap();
            assert!(x.iter().all(|&x| x == 9));
        }
        Err(e) => assert_eq!(e, NxfsError::NotFound),
    }
    let mut eng = Volume::mount(dev2, true, (5000, 0)).unwrap();
    assert_eq!(eng.store.committed.generation, newest);
    let seen = eng.root().and_then(|r| eng.lookup(r, b"k"));
    assert_eq!(seen.err(), Some(NxfsError::Corrupted));
}

#[test]
fn boot_reader_refuses_pools_and_empty_disks() {
    let p = super::pool_test_help::new_pool(2, super::format::PROFILE_MIRROR2);
    let member = p.into_dev().into_devices().remove(0);
    let mut sc = Box::new(BootScratch::new());
    assert!(matches!(
        BootVolume::open(&member, &mut sc),
        Err(NxfsError::NotSupported)
    ));
    let blank = MemoryDisk::new(4096);
    assert!(BootVolume::open(&blank, &mut sc).is_err());
}

#[test]
fn boot_reader_on_mutated_images_never_panics_and_agrees_when_both_succeed() {
    // Mutated copies of the fuzz base (LZ4 volume with a diverged
    // snapshot): the reader must never panic or hang; when both the reader
    // and the engine read a file successfully, the bytes are identical.
    let fz = super::crash_tests::fuzz_base(2048, 512, false);
    let paths: [&[u8]; 4] = [b"/a", b"/b", b"/d/x", b"/z"];
    let iters: u32 = std::env::var("NXFS_BOOT_FUZZ_ITERS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(1500);
    let seed: u64 = std::env::var("NXFS_BOOT_FUZZ_SEED")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0xb007);
    let mut rng = super::tests::Rng(seed | 1);
    let (mut opened, mut compared) = (0u32, 0u32);
    let mut sc = Box::new(BootScratch::new());
    for _ in 0..iters {
        let (img, _) = super::crash_tests::mutate_once(&fz, &mut rng);
        let dev = super::crash_tests::CrashDisk::from_image(img);
        let Ok(b) = BootVolume::open(&dev, &mut sc) else {
            continue;
        };
        opened += 1;
        let mut eng = Volume::mount(
            super::crash_tests::CrashDisk::from_image(dev_image(&dev)),
            true,
            (5000, 0),
        )
        .ok();
        for p in paths {
            let Ok(f) = b.lookup(p, &mut sc) else {
                continue;
            };
            let mut got = vec![0u8; (f.size as usize).min(1 << 20)];
            let Ok(n) = b.read(&f, 0, &mut got, &mut sc) else {
                continue;
            };
            if let Some(v) = eng.as_mut()
                && let Ok(r) = v.root().and_then(|root| {
                    let name = core::str::from_utf8(p).unwrap().trim_start_matches('/');
                    let mut cur = root;
                    for part in name.split('/') {
                        cur = v.lookup(cur, part.as_bytes())?;
                    }
                    Ok(cur)
                })
                && let Ok(a) = v.getattr(r)
                && a.size == f.size
            {
                let mut want = vec![0u8; got.len()];
                let er = v.read_at(r, 0, &mut want);
                // Where the engine (at the same commit)
                // refuses a read, the reader must not have returned bytes.
                assert!(
                    er.is_ok() || b.generation() != v.store.committed.generation,
                    "{p:?}: reader returned {n} bytes, engine refused with {:?} (generation {})",
                    er,
                    b.generation()
                );
                // (The reader does not look at the extent tree, and not at the
                // other copy of a slot: they can have different commits.)
                if er.is_ok() && b.generation() == v.store.committed.generation {
                    compared += 1;
                    assert!(
                        got[..n] == want[..n],
                        "{p:?}: reader and engine disagree (reader generation {}, engine generation {}, size {})",
                        b.generation(),
                        v.store.committed.generation,
                        f.size
                    );
                }
            }
        }
    }
    std::println!(
        "boot fuzz: {iters} mutated images (seed {seed:#x}), reader opened {opened}, files compared {compared}"
    );
    assert!(opened > 0 && compared > 0);
}

/// A copy of a crash disk's image.
fn dev_image(d: &super::crash_tests::CrashDisk) -> super::crash_tests::Image {
    d.image()
}

/// One damaged byte in the primary label's version or
/// incompat field (checksum now wrong, backup label intact): the engine
/// mounts from the backup, and so does the reader, at the same commit.
#[test]
fn boot_reader_falls_back_to_the_backup_label() {
    let mut v = vol(4096, 1024);
    populate(&mut v);
    let dev0 = v.unmount().unwrap();
    for at in [8usize, 49] {
        let mut dev = dev0.clone();
        flip(&mut dev, 0, at);
        let eng = Volume::mount(dev.clone(), true, (5000, 0)).unwrap();
        let mut sc = Box::new(BootScratch::new());
        let b = BootVolume::open(&dev, &mut sc)
            .unwrap_or_else(|e| panic!("byte {at}: reader {e:?}, engine mounted"));
        assert_eq!(b.generation(), eng.store.committed.generation, "byte {at}");
        b.lookup(b"/boot/kernel.elf", &mut sc).unwrap();
    }
}

/// Replace file `f`'s extent item at offset 0 by a compressed extent of one
/// newly written block (`payload`, checksummed): an image that is valid at
/// every checksum level but whose extent says what the test wants.
fn craft_lz4(
    v: &mut Volume<MemoryDisk>,
    f: InodeRef,
    payload: &[u8; BLOCK_SIZE],
    num_bytes: u64,
    extent_offset: u64,
) {
    use super::format::{Key, T_EXTENT_DATA};
    v.store.begin().unwrap();
    let backref = super::store::BackRef::Data {
        subvol: v.store.selected(),
        ino: f.ino,
        offset: 0,
    };
    let (nb, _) = v.store.alloc_data(1, None, backref).unwrap();
    v.store.write_data(nb, payload).unwrap();
    v.csum_insert(nb, &[crate::storage::crc32c(payload)])
        .unwrap();
    let e = FileExtent::compressed(nb, 1, num_bytes / 4096, v.store.txn_gen());
    let mut enc = e.encode();
    enc[24..32].copy_from_slice(&extent_offset.to_le_bytes());
    v.store
        .insert(SV, Key::new(f.ino, T_EXTENT_DATA, 0), &enc)
        .unwrap();
    v.store.commit((6000, 0)).unwrap();
}

/// A compressed payload block: header (logical, compressed length) and
/// the LZ4 stream of `logical` bytes of `fill`.
fn lz4_block(logical: usize, fill: u8, claimed_comp: Option<u32>) -> [u8; BLOCK_SIZE] {
    let src = vec![fill; logical];
    let mut out = vec![0u8; BLOCK_SIZE];
    let n = crate::lz4::compress_block(&src, &mut out).unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    b[0..4].copy_from_slice(&(logical as u32).to_le_bytes());
    b[4..8].copy_from_slice(&claimed_comp.unwrap_or(n as u32).to_le_bytes());
    b[8..8 + n].copy_from_slice(&out[..n]);
    b
}

/// Engine and reader results for `len` bytes of `path` at `off`.
fn both(
    v: &mut Volume<MemoryDisk>,
    path: &[u8],
    off: u64,
    len: usize,
    sc: &mut BootScratch,
) -> (Result<Vec<u8>, NxfsError>, Result<Vec<u8>, NxfsError>) {
    let root = v.root().unwrap();
    let r = v.lookup(root, &path[1..]).unwrap();
    let mut a = vec![0u8; len];
    let eng = v.read_at(r, off, &mut a).map(|_| a);
    let dev = v.store.dev.clone();
    let b = BootVolume::open(&dev, sc).unwrap();
    let rd = b.lookup(path, sc).and_then(|f| {
        let mut x = vec![0u8; len];
        b.read(&f, off, &mut x, sc).map(|_| x)
    });
    (eng, rd)
}

/// Crafted compressed extents (the auditor's cases 4a-4c)
/// and an over-long path component (4d). Wherever the engine refuses, the
/// reader refuses; it never returns zeros, stale bytes or panics.
#[test]
fn boot_reader_refuses_what_the_engine_refuses() {
    let dev = MemoryDisk::new(16_384);
    let mut v = Volume::format_lz4(dev, UUID, HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"comp", 0o644).unwrap();
    v.write_at(f, 0, &[3u8; 32_768]).unwrap();
    // A two-block compressed file read first leaves bytes in the
    // reader's second input block.
    let big = v.create(root, b"big", 0o644).unwrap();
    v.set_compression(big, true).unwrap();
    let mut semi = Vec::new();
    for i in 0..32_768u32 {
        semi.push(if i % 3 == 0 {
            (i.wrapping_mul(2_654_435_761) >> 24) as u8
        } else {
            0
        });
    }
    v.write_at(big, 0, &semi).unwrap();
    let mut sc = Box::new(BootScratch::new());

    // 4a: the stream holds 4096 bytes, the extent claims 32768.
    craft_lz4(&mut v, f, &lz4_block(4096, 7, None), 32_768, 0);
    let (e, b) = both(&mut v, b"/comp", 0, 4096, &mut sc);
    assert_eq!(e.as_ref().ok(), b.as_ref().ok(), "4a block 0");
    let (e, b) = both(&mut v, b"/comp", 4096, 4096, &mut sc);
    assert!(e.is_err(), "4a: engine refuses");
    assert!(b.is_err(), "4a: reader returned {:?}", b.map(|x| x[0]));

    // 4b: a one-block extent claiming 5000 compressed bytes, read right
    // after the two-block file.
    craft_lz4(&mut v, f, &lz4_block(4096, 7, Some(5000)), 4096, 0);
    let dev = v.store.dev.clone();
    let bv = BootVolume::open(&dev, &mut sc).unwrap();
    let bf = bv.lookup(b"/big", &mut sc).unwrap();
    let mut x = vec![0u8; 32_768];
    bv.read(&bf, 0, &mut x, &mut sc).unwrap();
    assert!(x == semi);
    let cf = bv.lookup(b"/comp", &mut sc).unwrap();
    let mut y = vec![0u8; 4096];
    let rb = bv.read(&cf, 0, &mut y, &mut sc);
    let mut z = vec![0u8; 4096];
    let re = v.read_at(f, 0, &mut z);
    assert!(re.is_err(), "4b: engine refuses");
    assert!(rb.is_err(), "4b: reader returned stale bytes {:?}", y[0]);

    // 4c: an extent offset that overflows.
    craft_lz4(&mut v, f, &lz4_block(4096, 7, None), 4096, u64::MAX - 8);
    let (e, b) = both(&mut v, b"/comp", 4096, 4096, &mut sc);
    assert!(e.is_err() && b.is_err(), "4c: engine {e:?}, reader {b:?}");
    let (e, b) = both(&mut v, b"/comp", 0, 4096, &mut sc);
    assert!(
        e.is_err() && b.is_err(),
        "4c block 0: engine {e:?}, reader {b:?}"
    );

    // 4d: a 256-byte component.
    let dev = v.store.dev.clone();
    let bv = BootVolume::open(&dev, &mut sc).unwrap();
    let mut p = b"/".to_vec();
    p.extend_from_slice(&[b'a'; 256]);
    assert_eq!(
        bv.lookup(&p, &mut sc).map(|_| ()),
        Err(NxfsError::NameTooLong)
    );
}

/// Two more valid-checksum images the engine refuses. (a)
/// A regular extent whose tail runs past the data region, read at an
/// in-bounds block. (b) A directory-hash item with garbage after the
/// matching entry. The reader refuses both, as the engine does.
#[test]
fn boot_reader_refuses_out_of_region_extents_and_malformed_hash_items() {
    use super::format::{Key, ROOT_INO, T_DIR_HASH, T_EXTENT_DATA};
    let mut v = vol(4096, 1024);
    populate(&mut v);
    let root = v.root().unwrap();
    // (a) /edge: two blocks from the last data block; the first is real,
    // checksummed data.
    let edge = v.create(root, b"edge", 0o644).unwrap();
    v.write_at(edge, 0, &[5u8; 8192]).unwrap();
    let last = v.store.data_end() - 1;
    let blk = [0x5Au8; BLOCK_SIZE];
    v.store.dev.write_block(last, &blk).unwrap();
    v.store.begin().unwrap();
    v.csum_insert(last, &[crate::storage::crc32c(&blk)])
        .unwrap();
    let e = FileExtent::written(last, 2, v.store.txn_gen());
    v.store
        .insert(SV, Key::new(edge.ino, T_EXTENT_DATA, 0), &e.encode())
        .unwrap();
    v.store.commit((6000, 0)).unwrap();
    let mut sc = Box::new(BootScratch::new());
    let mut a = vec![0u8; 4096];
    let eng = v.read_at(edge, 0, &mut a);
    let dev = v.store.dev.clone();
    let bv = BootVolume::open(&dev, &mut sc).unwrap();
    let bf = bv.lookup(b"/edge", &mut sc).unwrap();
    let mut b = vec![0u8; 4096];
    let rd = bv.read(&bf, 0, &mut b, &mut sc);
    assert!(eng.is_err(), "(a) engine refuses");
    assert!(rd.is_err(), "(a) reader returned {rd:?}");
    // (b) garbage after the "boot" entry of its hash item.
    let items = v
        .store
        .range(
            SV,
            Key::new(ROOT_INO, T_DIR_HASH, 0),
            Key::new(ROOT_INO, T_DIR_HASH + 1, 0),
            usize::MAX,
        )
        .unwrap();
    let (k, mut val) = items
        .into_iter()
        .find(|(_, val)| val.windows(4).any(|w| w == b"boot"))
        .unwrap();
    val.extend_from_slice(&[0xDE, 0xAD, 0xBE]);
    v.store.begin().unwrap();
    v.store.insert(SV, k, &val).unwrap();
    v.store.commit((6001, 0)).unwrap();
    let root = v.root().unwrap();
    let eng = v.lookup(root, b"boot");
    let dev = v.store.dev.clone();
    let bv = BootVolume::open(&dev, &mut sc).unwrap();
    let rd = bv.lookup(b"/boot", &mut sc);
    assert!(eng.is_err(), "(b) engine refuses");
    assert!(rd.is_err(), "(b) reader returned {:?}", rd.map(|f| f.ino));
}
