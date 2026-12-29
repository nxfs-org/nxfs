// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! LZ4-compressed extents.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

fn lz4_vol(blocks: usize) -> Volume<MemoryDisk> {
    Volume::format_lz4(MemoryDisk::new(blocks), UUID, HKEY, (1000, 0), 1024).unwrap()
}

fn compressible(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| ((i / 512) as u8).wrapping_add(seed))
        .collect()
}

fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn read_all(v: &mut Volume<MemoryDisk>, f: InodeRef) -> Vec<u8> {
    let n = v.getattr(f).unwrap().size as usize;
    let mut b = vec![0u8; n];
    v.read_at(f, 0, &mut b).unwrap();
    b
}

#[test]
fn compressible_data_takes_less_space_and_round_trips() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let base = v.statfs().1;
    let data = compressible(200 * 1024, 3);
    v.write_at(f, 0, &data).unwrap();
    let used = v.statfs().1 - base;
    assert!(used < 25, "200 KiB of compressible data used {used} blocks");
    assert_eq!(
        v.getattr(f).unwrap().blocks,
        50,
        "blocks counts logical blocks"
    );
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
}

#[test]
fn incompressible_data_is_stored_plain() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"n", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let base = v.statfs().1;
    let data = noise(64 * 1024, 7);
    v.write_at(f, 0, &data).unwrap();
    assert!(v.statfs().1 - base >= 16);
    assert_eq!(read_all(&mut v, f), data);
    clean(&mut v);
}

#[test]
fn partial_overwrite_truncate_and_unlink_of_compressed_data() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let mut model = compressible(128 * 1024, 1);
    v.write_at(f, 0, &model).unwrap();
    // Overwrite the middle of a compressed extent (pieces via extent_offset).
    let patch = vec![0xABu8; 10_000];
    v.write_at(f, 20_000, &patch).unwrap();
    model[20_000..30_000].copy_from_slice(&patch);
    assert_eq!(read_all(&mut v, f), model);
    clean(&mut v);
    // Truncate into a compressed piece, then extend.
    v.truncate(f, 50_000).unwrap();
    model.truncate(50_000);
    v.truncate(f, 70_000).unwrap();
    model.resize(70_000, 0);
    assert_eq!(read_all(&mut v, f), model);
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert_eq!(read_all(&mut v, f), model);
    v.unlink(root, b"c").unwrap();
    assert_eq!(v.statfs().1, base, "every compressed block freed");
    clean(&mut v);
}

#[test]
fn compressed_data_and_snapshots() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    let orig = compressible(100 * 1024, 5);
    v.write_at(f, 0, &orig).unwrap();
    let s = v.snapshot(b"s", true).unwrap();
    let mut changed = orig.clone();
    v.write_at(f, 8192, &[1u8; 30_000]).unwrap();
    changed[8192..38_192].fill(1);
    assert_eq!(read_all(&mut v, f), changed);
    v.select_subvol(s).unwrap();
    let sroot = v.root().unwrap();
    let fs_ = v.lookup(sroot, b"c").unwrap();
    assert_eq!(read_all(&mut v, fs_), orig, "snapshot view intact");
    v.select_subvol(FIRST_SUBVOL).unwrap();
    clean(&mut v);
    v.delete_subvol(s).unwrap();
    v.unlink(root, b"c").unwrap();
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

#[test]
fn the_first_compressed_file_turns_the_feature_on() {
    let mut v = super::fs_tests::vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let lz4 = crate::format::registry::LZ4_FEATURE.bit;
    assert!(!v.store.committed.incompat.has(lz4));
    v.set_compression(f, true).unwrap();
    v.write_at(f, 0, &compressible(64 * 1024, 9)).unwrap();
    assert!(v.store.committed.incompat.has(lz4));
}

#[test]
fn corrupted_compressed_block_is_detected() {
    let mut v = lz4_vol(4096);
    let root = v.root().unwrap();
    let f = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(f, true).unwrap();
    v.write_at(f, 0, &compressible(64 * 1024, 9)).unwrap();
    let (_, val) = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    assert_eq!(e.compression, COMPRESS_LZ4);
    let mut blk = [0u8; BLOCK];
    v.store.dev.read_block(e.disk_start, &mut blk).unwrap();
    blk[20] ^= 0x40;
    v.store.dev.write_block(e.disk_start, &blk).unwrap();
    let mut v = super::audit5_remount(v); // drop the decompression cache
    let mut b = vec![0u8; 100];
    assert_eq!(v.read_at(f, 0, &mut b), Err(NxfsError::Corrupted));
    assert!(!v.check().ok());
}

struct WriteCountingDev {
    inner: MemoryDisk,
    writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl WriteCountingDev {
    fn new(inner: MemoryDisk) -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Self {
                inner,
                writes: std::sync::Arc::clone(&writes),
            },
            writes,
        )
    }
}

impl BlockDevice for WriteCountingDev {
    fn read_block(&self, block_id: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        self.inner.read_block(block_id, buf)
    }

    fn read_blocks(&self, start: u64, buf: &mut [u8]) -> core::result::Result<(), i32> {
        self.inner.read_blocks(start, buf)
    }

    fn write_block(&mut self, block_id: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write_block(block_id, buf)
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), i32> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write_blocks(start, buf)
    }

    fn write_in_place(
        &mut self,
        block_id: u64,
        buf: &[u8; BLOCK],
    ) -> core::result::Result<(), i32> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write_in_place(block_id, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.inner.flush()
    }

    fn discard(&mut self, start_block: u64, count: u64) -> core::result::Result<(), i32> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.discard(start_block, count)
    }
}

fn mount_compress<D: BlockDevice>(dev: D, ro: bool) -> Result<Volume<D>> {
    let opts = MountOptions {
        compress: true,
        ..MountOptions::default()
    };
    Volume::mount_with(dev, ro, (2000, 0), &opts)
}

fn file_extents<D: BlockDevice>(v: &mut Volume<D>, ino: u64) -> Vec<(u64, FileExtent)> {
    v.store
        .range(
            SV,
            Key::new(ino, T_EXTENT_DATA, 0),
            Key::new(ino, T_EXTENT_DATA + 1, 0),
            usize::MAX,
        )
        .unwrap()
        .into_iter()
        .map(|(k, val)| (k.offset / BLOCK as u64, FileExtent::decode(&val).unwrap()))
        .collect()
}

fn read_all_d<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Vec<u8> {
    let n = v.getattr(f).unwrap().size as usize;
    let mut b = vec![0u8; n];
    v.read_at(f, 0, &mut b).unwrap();
    b
}

#[test]
fn mount_compress_refuses_volume_without_lz4_and_never_modifies_it() {
    let lz4 = crate::format::registry::LZ4_FEATURE.bit;
    let dev = Volume::format_with(MemoryDisk::new(4096), UUID, HKEY, (1000, 0), 1024)
        .unwrap()
        .into_dev();
    for ro in [false, true] {
        let (counted, writes) = WriteCountingDev::new(dev.clone());
        assert_eq!(
            mount_compress(counted, ro).err(),
            Some(NxfsError::NotSupported)
        );
        assert_eq!(
            writes.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "refused mount must not write (ro={ro})"
        );
    }
    let mut v = Volume::mount(dev, false, (2000, 0)).unwrap();
    assert!(!v.has_lz4_feature());
    assert!(!v.compress_enabled());
    assert_eq!(v.set_compress(true), Err(NxfsError::NotSupported));
    assert!(!v.compress_enabled());
    assert!(!v.store.committed.incompat.has(lz4));
}

#[test]
fn mount_compress_compresses_new_writes_and_stores_incompressible_plain() {
    let opts = MountOptions {
        compress: true,
        inline_data: true,
        ..MountOptions::default()
    };
    let dev = lz4_vol(8192).unmount().unwrap();
    let mut v = Volume::mount_with(dev, false, (2000, 0), &opts).unwrap();
    assert!(v.compress_enabled());
    assert!(v.has_lz4_feature());
    let root = v.root().unwrap();

    // Compressible data compresses without per-file set_compression.
    let base = v.statfs().1;
    let f = v.create(root, b"comp", 0o644).unwrap();
    let data = compressible(200 * 1024, 3);
    v.write_at(f, 0, &data).unwrap();
    let used = v.statfs().1 - base;
    assert!(used < 25, "200 KiB compressible used {used} blocks");
    assert_eq!(v.getattr(f).unwrap().blocks, 50);
    let exts = file_extents(&mut v, f.ino);
    assert!(
        exts.iter().all(|(_, e)| e.compression == COMPRESS_LZ4),
        "{exts:?}"
    );
    for (_, e) in &exts {
        let ek = Key::new(e.disk_start, T_EXTENT, e.disk_len);
        let ev = v.store.get(EXTENT_TREE, &ek).unwrap().unwrap();
        assert_ne!(
            super::store::ExtentItem::decode(&ek, &ev).unwrap().flags & super::store::EXT_LZ4,
            0
        );
    }
    assert_eq!(read_all_d(&mut v, f), data);

    // Incompressible data is stored plain.
    let nbase = v.statfs().1;
    let nf = v.create(root, b"noise", 0o644).unwrap();
    let ndata = noise(64 * 1024, 11);
    v.write_at(nf, 0, &ndata).unwrap();
    assert!(v.statfs().1 - nbase >= 16);
    assert!(
        file_extents(&mut v, nf.ino)
            .iter()
            .all(|(_, e)| e.compression == 0)
    );
    assert_eq!(read_all_d(&mut v, nf), ndata);

    // Mixed write: first 16 blocks noise, second 16 blocks compressible.
    // The plain fallback must be capped at one compression chunk so the second
    // chunk is still compressed.
    let mf = v.create(root, b"mixed", 0o644).unwrap();
    let mut mdata = noise(16 * BLOCK, 29);
    mdata.extend_from_slice(&compressible(16 * BLOCK, 41));
    v.write_at(mf, 0, &mdata).unwrap();
    let mexts = file_extents(&mut v, mf.ino);
    assert!(
        mexts.iter().any(|(fb, e)| *fb == 0 && e.compression == 0),
        "first chunk should stay plain: {mexts:?}"
    );
    assert!(
        mexts
            .iter()
            .any(|(fb, e)| *fb == 16 && e.compression == COMPRESS_LZ4),
        "second chunk should compress: {mexts:?}"
    );
    assert_eq!(read_all_d(&mut v, mf), mdata);

    // Data that does not compress is not cut into small extents: the pieces grow,
    // and start small again after a chunk that was compressed.
    let gf = v.create(root, b"grow", 0o644).unwrap();
    let mut gdata = noise(112 * BLOCK, 31);
    gdata.extend_from_slice(&compressible(16 * BLOCK, 43));
    gdata.extend_from_slice(&noise(48 * BLOCK, 37));
    v.write_at(gf, 0, &gdata).unwrap();
    let gexts: Vec<_> = file_extents(&mut v, gf.ino)
        .iter()
        .map(|(fb, e)| (*fb, e.lblocks(), e.compression == COMPRESS_LZ4))
        .collect();
    assert_eq!(
        gexts,
        [
            (0, 16, false),
            (16, 32, false),
            (48, 64, false),
            (112, 16, true),
            (128, 16, false),
            (144, 32, false)
        ]
    );
    assert_eq!(read_all_d(&mut v, gf), gdata);

    // Tiny file remains inline when inline_data is on.
    let sf = v.create(root, b"small", 0o644).unwrap();
    let sdata = vec![b'A'; 500];
    v.write_at(sf, 0, &sdata).unwrap();
    let sexts = file_extents(&mut v, sf.ino);
    assert_eq!(sexts.len(), 1);
    assert_eq!(sexts[0].1.kind, EXT_INLINE);
    assert_eq!(read_all_d(&mut v, sf), sdata);

    clean(&mut v);
    let dev = v.unmount().unwrap();
    // Default MountOptions has compress off.
    let mut v = Volume::mount(dev, false, (3000, 0)).unwrap();
    assert!(!v.compress_enabled());
    let root = v.root().unwrap();
    let uf = v.create(root, b"off", 0o644).unwrap();
    v.write_at(uf, 0, &compressible(64 * 1024, 5)).unwrap();
    assert!(
        file_extents(&mut v, uf.ino)
            .iter()
            .all(|(_, e)| e.compression == 0)
    );
    assert_eq!(read_all_d(&mut v, f), data);
    assert_eq!(read_all_d(&mut v, mf), mdata);
    clean(&mut v);
}

#[test]
fn mount_compress_encrypted_subvolumes() {
    use super::crypt::CRYPT_FLAG_LZ4;
    use super::crypt_store_tests::create_enc_root_flags;

    // 1. Volume WITH lz4: encrypted subvol WITH CRYPT_FLAG_LZ4 compresses,
    //    encrypted subvol WITHOUT CRYPT_FLAG_LZ4 is refused.
    let mut v = lz4_vol(8192);
    let (enc_lz4, key_lz4) = create_enc_root_flags(&mut v, b"lz4v", 0x11, 1, CRYPT_FLAG_LZ4);
    let (enc_plain, key_plain) = create_enc_root_flags(&mut v, b"plainv", 0x22, 2, 0);
    let dev = v.unmount().unwrap();

    let mut v = mount_compress(dev, false).unwrap();
    let u_plain = v.crypt_unlock_check(enc_plain, &key_plain).unwrap();
    assert_eq!(v.crypt_mount(&u_plain), Err(NxfsError::NotSupported));
    assert!(!v.crypt_is_unlocked(enc_plain));

    v.crypt_unlock(enc_plain, &key_plain).unwrap();
    assert_eq!(v.select_subvol(enc_plain), Err(NxfsError::NotSupported));
    v.crypt_lock(enc_plain).unwrap();

    let u_lz4 = v.crypt_unlock_check(enc_lz4, &key_lz4).unwrap();
    v.crypt_mount(&u_lz4).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"secret", 0o600).unwrap();
    let marker = b"NXFS_LZ4_ENC_SECRET_PATTERN_1234";
    let mut data = Vec::with_capacity(64 * 1024);
    while data.len() < 64 * 1024 {
        data.extend_from_slice(marker);
    }
    v.write_at(f, 0, &data).unwrap();
    let exts = file_extents(&mut v, f.ino);
    assert!(
        exts.iter().all(|(_, e)| e.compression == COMPRESS_LZ4),
        "{exts:?}"
    );
    // Ciphertext on disk must not contain plaintext marker.
    for (_, e) in &exts {
        for off in 0..e.disk_len {
            let mut blk = [0u8; BLOCK];
            v.store
                .dev
                .read_block(e.disk_start + off, &mut blk)
                .unwrap();
            assert!(!blk.windows(marker.len()).any(|w| w == marker));
        }
    }
    // Overwrite, punch, zero-range, and incompressible write on encrypted LZ4.
    let patch = vec![0x5Au8; 6000];
    v.write_at(f, 10_000, &patch).unwrap();
    data[10_000..16_000].copy_from_slice(&patch);
    v.fallocate(f, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 20_000, 12_000)
        .unwrap();
    data[20_000..32_000].fill(0);
    v.fallocate(f, FALLOC_ZERO_RANGE, 40_000, 8_000).unwrap();
    data[40_000..48_000].fill(0);
    assert_eq!(read_all_d(&mut v, f), data);

    let nf = v.create(root, b"rand", 0o600).unwrap();
    let ndata = noise(32 * 1024, 99);
    v.write_at(nf, 0, &ndata).unwrap();
    assert!(
        file_extents(&mut v, nf.ino)
            .iter()
            .all(|(_, e)| e.compression == 0)
    );
    assert_eq!(read_all_d(&mut v, nf), ndata);
    clean(&mut v);

    let dev = v.unmount().unwrap();
    let mut v = mount_compress(dev, false).unwrap();
    let u_lz4 = v.crypt_unlock_check(enc_lz4, &key_lz4).unwrap();
    v.crypt_mount(&u_lz4).unwrap();
    assert_eq!(read_all_d(&mut v, f), data);
    assert_eq!(read_all_d(&mut v, nf), ndata);
    clean(&mut v);

    // 2. Volume WITHOUT lz4 feature refuses mount_compress even if it holds an
    //    encrypted subvolume created with CRYPT_FLAG_LZ4.
    let mut v = Volume::format_with(MemoryDisk::new(4096), UUID, HKEY, (1000, 0), 1024).unwrap();
    let _ = create_enc_root_flags(&mut v, b"lz4v", 0x33, 3, CRYPT_FLAG_LZ4);
    let dev = v.unmount().unwrap();
    let (counted, writes) = WriteCountingDev::new(dev);
    assert_eq!(
        mount_compress(counted, false).err(),
        Some(NxfsError::NotSupported)
    );
    assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn mount_compress_overwrite_inside_compressed_extent() {
    for batched in [false, true] {
        let mut v = mount_compress(lz4_vol(8192).unmount().unwrap(), false).unwrap();
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 4096,
            })
            .unwrap();
        }
        let root = v.root().unwrap();
        let base = v.statfs().1;
        let f = v.create(root, b"ow", 0o644).unwrap();
        let mut model = compressible(128 * 1024, 7);
        v.write_at(f, 0, &model).unwrap();
        // Partial single-block overwrite inside first compressed extent.
        let p1 = vec![0x11u8; 300];
        v.write_at(f, 5_000, &p1).unwrap();
        model[5_000..5_300].copy_from_slice(&p1);
        // Multi-block overwrite straddling the 64 KiB extent boundary.
        let p2 = compressible(24 * 1024, 77);
        v.write_at(f, 56 * 1024, &p2).unwrap();
        model[56 * 1024..80 * 1024].copy_from_slice(&p2);
        assert_eq!(read_all_d(&mut v, f), model);
        v.sync().unwrap();
        clean(&mut v);
        // Full replacement frees old physical blocks.
        let p3 = compressible(128 * 1024, 91);
        v.write_at(f, 0, &p3).unwrap();
        assert_eq!(read_all_d(&mut v, f), p3);
        v.sync().unwrap();
        let mut v = mount_compress(v.unmount().unwrap(), false).unwrap();
        assert_eq!(read_all_d(&mut v, f), p3);
        let root = v.root().unwrap();
        v.unlink(root, b"ow").unwrap();
        v.sync().unwrap();
        assert_eq!(v.statfs().1, base);
        clean(&mut v);
    }
}

#[test]
fn mount_compress_clone_range() {
    let mut v = mount_compress(lz4_vol(16_384).unmount().unwrap(), false).unwrap();
    let root = v.root().unwrap();
    let block = BLOCK as u64;

    // Plain source (written uncompressed before compress was enabled).
    v.set_compress(false).unwrap();
    let plain_src = v.create(root, b"plain_src", 0o644).unwrap();
    let pdata = compressible(64 * 1024, 1);
    v.write_at(plain_src, 0, &pdata).unwrap();
    v.set_compress(true).unwrap();

    // Aligned clone of plain source shares blocks.
    let plain_dst = v.create(root, b"plain_dst", 0o644).unwrap();
    assert_eq!(
        v.clone_range(plain_src, 0, plain_dst, 0, pdata.len() as u64),
        Ok(pdata.len() as u64)
    );
    assert_eq!(
        file_extents(&mut v, plain_dst.ino)[0].1.disk_start,
        file_extents(&mut v, plain_src.ino)[0].1.disk_start
    );
    assert_eq!(read_all_d(&mut v, plain_dst), pdata);

    // Aligned clone of compressed source copies and compresses destination.
    let comp_src = v.create(root, b"comp_src", 0o644).unwrap();
    let cdata = compressible(128 * 1024, 5);
    v.write_at(comp_src, 0, &cdata).unwrap();
    let comp_dst = v.create(root, b"comp_dst", 0o644).unwrap();
    assert_eq!(
        v.clone_range(comp_src, 0, comp_dst, 0, cdata.len() as u64),
        Ok(cdata.len() as u64)
    );
    assert!(
        file_extents(&mut v, comp_dst.ino)
            .iter()
            .all(|(_, e)| e.compression == COMPRESS_LZ4)
    );
    assert_eq!(read_all_d(&mut v, comp_dst), cdata);

    // Unaligned clone compresses destination.
    let unaligned_dst = v.create(root, b"unaligned", 0o644).unwrap();
    let len = (64 * 1024 - 123) as u64;
    assert_eq!(v.clone_range(comp_src, 123, unaligned_dst, 0, len), Ok(len));
    assert_eq!(read_all_d(&mut v, unaligned_dst), &cdata[123..64 * 1024]);

    // Many separate 2-block compressed extents exercise clone_step's copied_runs bound.
    let frag = v.create(root, b"frag", 0o644).unwrap();
    // (The file ends with the last of them, and so does a clone.)
    let mut frag_model = vec![0u8; (39 * 4 + 2) * BLOCK];
    for idx in 0..40usize {
        let off = idx * 4 * BLOCK;
        let chunk = compressible(2 * BLOCK, idx as u8);
        v.write_at(frag, off as u64, &chunk).unwrap();
        frag_model[off..off + 2 * BLOCK].copy_from_slice(&chunk);
    }
    let frag_dst = v.create(root, b"frag_dst", 0o644).unwrap();
    assert_eq!(
        v.clone_range(frag, 0, frag_dst, 0, frag_model.len() as u64),
        Ok(frag_model.len() as u64)
    );
    assert_eq!(read_all_d(&mut v, frag_dst), frag_model);

    // Sparse file with holes, prealloc, and compressed extents.
    let sp = v.create(root, b"sparse", 0o644).unwrap();
    v.fallocate(sp, 0, 10 * block, 10 * block).unwrap();
    v.write_at(sp, 30 * block, &compressible(32 * BLOCK, 9))
        .unwrap();
    v.truncate(sp, 80 * block).unwrap();
    let sp_want = read_all_d(&mut v, sp);
    let sp_dst = v.create(root, b"sparse_dst", 0o644).unwrap();
    assert_eq!(
        v.clone_range(sp, 0, sp_dst, 0, sp_want.len() as u64),
        Ok(sp_want.len() as u64)
    );
    assert_eq!(read_all_d(&mut v, sp_dst), sp_want);

    clean(&mut v);
    let mut v = mount_compress(v.unmount().unwrap(), false).unwrap();
    assert_eq!(read_all_d(&mut v, frag_dst), frag_model);
    assert_eq!(read_all_d(&mut v, sp_dst), sp_want);
    clean(&mut v);
}

#[test]
fn mount_compress_holes_and_seek() {
    let mut v = mount_compress(lz4_vol(8192).unmount().unwrap(), false).unwrap();
    let root = v.root().unwrap();
    let block = BLOCK as u64;
    let f = v.create(root, b"holes", 0o644).unwrap();
    let mut model = vec![0u8; 40 * BLOCK];
    let c1 = compressible(16 * BLOCK, 2);
    v.write_at(f, 4 * block, &c1).unwrap();
    model[4 * BLOCK..20 * BLOCK].copy_from_slice(&c1);
    let c2 = compressible(8 * BLOCK, 4);
    v.write_at(f, 28 * block, &c2).unwrap();
    model[28 * BLOCK..36 * BLOCK].copy_from_slice(&c2);
    v.truncate(f, 40 * block).unwrap();

    assert_eq!(v.seek_data(f, 0), Ok(4 * block));
    assert_eq!(v.seek_hole(f, 4 * block), Ok(20 * block));
    assert_eq!(v.seek_data(f, 20 * block), Ok(28 * block));
    assert_eq!(v.seek_hole(f, 28 * block), Ok(36 * block));

    // Punch a hole inside the compressed extent (with partial edge bytes).
    v.fallocate(
        f,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        6 * block + 512,
        5 * block,
    )
    .unwrap();
    model[6 * BLOCK + 512..11 * BLOCK + 512].fill(0);
    assert_eq!(v.seek_hole(f, 4 * block), Ok(7 * block));
    assert_eq!(v.seek_data(f, 7 * block), Ok(11 * block));

    // ZERO_RANGE inside the second compressed extent keeps blocks preallocated.
    v.fallocate(f, FALLOC_ZERO_RANGE, 30 * block, 3 * block)
        .unwrap();
    model[30 * BLOCK..33 * BLOCK].fill(0);
    assert_eq!(v.seek_hole(f, 28 * block), Ok(30 * block));
    assert_eq!(v.seek_data(f, 30 * block), Ok(33 * block));

    assert_eq!(read_all_d(&mut v, f), model);
    clean(&mut v);
    let mut v = mount_compress(v.unmount().unwrap(), false).unwrap();
    assert_eq!(read_all_d(&mut v, f), model);
    clean(&mut v);
}

#[test]
fn mount_compress_preallocated_space_on_full_volume() {
    use super::crypt::CRYPT_FLAG_LZ4;
    use super::crypt_store_tests::create_enc_root_flags;

    for encrypted in [false, true] {
        let mut v = lz4_vol(4096);
        let enc = if encrypted {
            let (id, key) = create_enc_root_flags(&mut v, b"vault", 0x44, 4, CRYPT_FLAG_LZ4);
            Some((id, key))
        } else {
            None
        };
        let mut v = mount_compress(v.unmount().unwrap(), false).unwrap();
        if let Some((id, key)) = &enc {
            let u = v.crypt_unlock_check(*id, key).unwrap();
            v.crypt_mount(&u).unwrap();
        }
        let root = v.root().unwrap();
        let f_grow = v.create(root, b"pre_grow", 0o644).unwrap();
        let f_keep = v.create(root, b"pre_keep", 0o644).unwrap();
        v.fallocate(f_grow, 0, 0, 16 * BLOCK as u64).unwrap();
        v.fallocate(f_keep, FALLOC_KEEP_SIZE, 0, 16 * BLOCK as u64)
            .unwrap();

        // Fill the remaining volume down to zero ordinary blocks.
        let mut n = 0usize;
        let filler = noise(32 * BLOCK, 123);
        loop {
            let name = alloc::format!("fill_{n}");
            let Ok(ff) = v.create(root, name.as_bytes(), 0o644) else {
                break;
            };
            match v.write_at(ff, 0, &filler) {
                Ok(w) if w == filler.len() => n += 1,
                _ => break,
            }
            assert!(n < 400);
        }
        let one = noise(BLOCK, 777);
        while let Ok(ff) = v.create(root, alloc::format!("f1_{n}").as_bytes(), 0o644) {
            if v.write_at(ff, 0, &one).is_err() {
                break;
            }
            n += 1;
            assert!(n < 600);
        }
        if let Ok(p) = v.create(root, b"probe", 0o644) {
            assert_eq!(v.write_at(p, 0, &one).err(), Some(NxfsError::NoSpace));
        }

        // Writing compressible data into preallocated space converts in place
        // without allocating new data blocks.
        let d1 = compressible(16 * BLOCK, 3);
        let d2 = compressible(16 * BLOCK, 6);
        assert_eq!(v.write_at(f_grow, 0, &d1), Ok(d1.len()));
        assert_eq!(v.write_at(f_keep, 0, &d2), Ok(d2.len()));
        assert_eq!(read_all_d(&mut v, f_grow), d1);
        assert_eq!(read_all_d(&mut v, f_keep), d2);
        clean(&mut v);
        let mut v = mount_compress(v.unmount().unwrap(), false).unwrap();
        if let Some((id, key)) = &enc {
            let u = v.crypt_unlock_check(*id, key).unwrap();
            v.crypt_mount(&u).unwrap();
        }
        assert_eq!(read_all_d(&mut v, f_grow), d1);
        assert_eq!(read_all_d(&mut v, f_keep), d2);
        clean(&mut v);
    }
}

#[test]
fn mount_compress_full_volume_and_reclaim() {
    // 1. Free space in small holes: what finds no room in one piece is stored in
    //    smaller parts.
    let mut v = mount_compress(lz4_vol(4096).unmount().unwrap(), false).unwrap();
    let root = v.root().unwrap();
    let mut keepers = Vec::new();
    let mut holes = Vec::new();
    for i in 0..40usize {
        let name = alloc::format!("k{i}");
        let fk = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(fk, 0, &noise(BLOCK, i as u64 + 1)).unwrap();
        keepers.push(name);
        let hname = alloc::format!("h{i}");
        let fh = v.create(root, hname.as_bytes(), 0o644).unwrap();
        v.write_at(fh, 0, &noise(BLOCK, i as u64 + 100)).unwrap();
        holes.push(hname);
    }
    // Fill remaining space with incompressible data first, then free the
    // interleaved single blocks so only 1-block holes remain.
    let fb = v.create(root, b"frag_comp", 0o644).unwrap();
    let mut idx = 0usize;
    let big = noise(16 * BLOCK, 501);
    while let Ok(ff) = v.create(root, alloc::format!("b{idx}").as_bytes(), 0o644) {
        if v.write_at(ff, 0, &big).is_err() {
            let _ = v.unlink(root, alloc::format!("b{idx}").as_bytes());
            break;
        }
        idx += 1;
        assert!(idx < 400);
    }
    let mut one_idx = 0usize;
    let one = noise(BLOCK, 601);
    while let Ok(ff) = v.create(root, alloc::format!("o{one_idx}").as_bytes(), 0o644) {
        if v.write_at(ff, 0, &one).is_err() {
            let _ = v.unlink(root, alloc::format!("o{one_idx}").as_bytes());
            break;
        }
        one_idx += 1;
        assert!(one_idx < 400);
    }
    for hname in &holes {
        v.unlink(root, hname.as_bytes()).unwrap();
    }
    // Half noise, half compressible: about 9 blocks compressed as a whole, for which
    // there is no room in one piece. Smaller parts are stored, compressed or not.
    let mut frag_data = noise(8 * BLOCK, 13);
    frag_data.extend_from_slice(&compressible(8 * BLOCK, 13));
    if let Ok(n) = v.write_at(fb, 0, &frag_data)
        && n == frag_data.len()
    {
        let extents = file_extents(&mut v, fb.ino);
        assert!(extents.len() > 1, "{extents:?}");
        for (at, e) in &extents {
            let plain = e.num_bytes.div_ceil(BLOCK as u64);
            assert!(
                e.compression == 0 || e.disk_len < plain,
                "{at}: compressed without a gain: {e:?}"
            );
        }
        assert_eq!(read_all_d(&mut v, fb), frag_data);
    }
    // Reclaim via block-aligned truncate and unlink on a full volume.
    if idx > 0 {
        let last = v
            .lookup(root, alloc::format!("b{}", idx - 1).as_bytes())
            .unwrap();
        v.truncate(last, 0).unwrap();
        v.unlink(root, alloc::format!("b{}", idx - 1).as_bytes())
            .unwrap();
    }
    for i in 0..idx.saturating_sub(1) {
        v.unlink(root, alloc::format!("b{i}").as_bytes()).unwrap();
    }
    for i in 0..one_idx {
        v.unlink(root, alloc::format!("o{i}").as_bytes()).unwrap();
    }
    let _ = v.unlink(root, b"frag_comp");
    for kname in &keepers {
        v.unlink(root, kname.as_bytes()).unwrap();
    }
    clean(&mut v);

    // 2. Full volume with compressed files: write until NoSpace, then delete all.
    let mut v = mount_compress(lz4_vol(2048).unmount().unwrap(), false).unwrap();
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let payload = compressible(64 * BLOCK, 17);
    let mut names = Vec::new();
    let mut saw_nospace = false;
    for i in 0..500usize {
        let name = alloc::format!("c{i}");
        let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
            saw_nospace = true;
            break;
        };
        match v.write_at(f, 0, &payload) {
            Ok(w) if w == payload.len() => names.push(name),
            Ok(_) | Err(NxfsError::NoSpace) => {
                names.push(name);
                saw_nospace = true;
                break;
            }
            Err(e) => panic!("unexpected error filling volume: {e:?}"),
        }
    }
    assert!(saw_nospace, "expected volume to fill");
    for name in &names {
        v.unlink(root, name.as_bytes()).unwrap();
    }
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

#[test]
fn mount_compress_write_cached_writeback() {
    let mut v = mount_compress(lz4_vol(8192).unmount().unwrap(), false).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 4096,
    })
    .unwrap();
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"wb", 0o644).unwrap();
    let data = compressible(128 * 1024, 21);
    let attrs = SetAttr {
        mtime: Some((5555, 123)),
        ctime: Some((5555, 456)),
        ..SetAttr::default()
    };
    let item = v.write_cached(f, 0, &data, &attrs, false).unwrap();
    assert_eq!(item.mtime, (5555, 123));
    assert_eq!(item.ctime, (5555, 456));
    assert!(
        file_extents(&mut v, f.ino)
            .iter()
            .all(|(_, e)| e.compression == COMPRESS_LZ4)
    );
    v.sync().unwrap();
    assert!(v.statfs().1 - base < 20);
    assert_eq!(read_all_d(&mut v, f), data);

    // promised = true into preallocated range works.
    let p = v.create(root, b"wb_pre", 0o644).unwrap();
    v.fallocate(p, 0, 0, 16 * BLOCK as u64).unwrap();
    let pdata = compressible(16 * BLOCK, 22);
    v.write_cached(p, 0, &pdata, &attrs, true).unwrap();
    v.sync().unwrap();
    assert_eq!(read_all_d(&mut v, p), pdata);
    clean(&mut v);
}

#[test]
fn mount_compress_basic_subvolume_stays_uncompressed() {
    use super::boot::{BootScratch, BootVolume};

    let dev = Volume::format_features(
        MemoryDisk::new(8192),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        WITH_LZ4 | WITH_BASIC,
    )
    .unwrap()
    .unmount()
    .unwrap();
    let mut v = mount_compress(dev, false).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"b", 0o644).unwrap();
    let d1 = compressible(64 * 1024, 31);
    v.write_at(f, 0, &d1).unwrap();
    assert!(
        file_extents(&mut v, f.ino)
            .iter()
            .all(|(_, e)| e.compression == 0),
        "basic subvolume must never compress"
    );
    let dev = v.unmount().unwrap();
    let mut sc = alloc::boxed::Box::new(BootScratch::new());
    let bv = BootVolume::open(&dev, &mut sc).unwrap();
    let bf = bv.lookup(b"/b", &mut sc).unwrap();
    let mut out = vec![0u8; bf.size as usize];
    bv.read(&bf, 0, &mut out, &mut sc).unwrap();
    assert_eq!(out, d1);

    let mut v = mount_compress(dev, false).unwrap();
    v.clear_basic(FIRST_SUBVOL).unwrap();
    let root = v.root().unwrap();
    let f2 = v.create(root, b"after", 0o644).unwrap();
    let d2 = compressible(64 * 1024, 32);
    v.write_at(f2, 0, &d2).unwrap();
    assert!(
        file_extents(&mut v, f2.ino)
            .iter()
            .all(|(_, e)| e.compression == COMPRESS_LZ4)
    );
    assert_eq!(read_all_d(&mut v, f2), d2);
    clean(&mut v);
}

#[test]
fn mount_compress_pool_mirror2_and_raidz1() {
    use super::pool::{PoolError, PoolOptions, PoolShape};

    let opts = MountOptions {
        compress: true,
        ..MountOptions::default()
    };

    for (profile, n) in [(PROFILE_MIRROR2, 2usize), (PROFILE_RAIDZ1, 4usize)] {
        let shape = PoolShape::of(profile, 2048).unwrap();
        let devs: Vec<MemoryDisk> = (0..n).map(|_| MemoryDisk::new(8192)).collect();
        let v = Volume::format_pool(devs, &shape, UUID, HKEY, (1000, 0), WITH_LZ4).unwrap();
        let devs = v.unmount().unwrap().into_devices();
        let mut v =
            Volume::mount_pool_with(devs, (2000, 0), &opts, &PoolOptions::default()).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"c", 0o644).unwrap();
        let cdata = compressible(128 * 1024, 41);
        v.write_at(f, 0, &cdata).unwrap();
        assert!(
            file_extents(&mut v, f.ino)
                .iter()
                .all(|(_, e)| e.compression == COMPRESS_LZ4)
        );
        let nf = v.create(root, b"n", 0o644).unwrap();
        let ndata = noise(32 * 1024, 42);
        v.write_at(nf, 0, &ndata).unwrap();
        assert!(
            file_extents(&mut v, nf.ino)
                .iter()
                .all(|(_, e)| e.compression == 0)
        );
        clean(&mut v);
        let devs = v.unmount().unwrap().into_devices();
        let mut v =
            Volume::mount_pool_with(devs, (3000, 0), &opts, &PoolOptions::default()).unwrap();
        assert_eq!(read_all_d(&mut v, f), cdata);
        assert_eq!(read_all_d(&mut v, nf), ndata);
        clean(&mut v);
    }

    // Pool without WITH_LZ4 refuses MountOptions::compress with zero writes.
    let shape = PoolShape::of(PROFILE_MIRROR2, 2048).unwrap();
    let devs: Vec<MemoryDisk> = (0..2).map(|_| MemoryDisk::new(8192)).collect();
    let devs = Volume::format_pool(devs, &shape, UUID, HKEY, (1000, 0), 0)
        .unwrap()
        .unmount()
        .unwrap()
        .into_devices();
    let mut counted = Vec::new();
    let mut counters = Vec::new();
    for d in devs {
        let (c, w) = WriteCountingDev::new(d);
        counted.push(c);
        counters.push(w);
    }
    let err = Volume::mount_pool_with(counted, (2000, 0), &opts, &PoolOptions::default()).err();
    assert_eq!(
        err.as_ref().map(PoolError::reason),
        Some(&PoolError::Fs(NxfsError::NotSupported))
    );
    for w in counters {
        assert_eq!(w.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}

#[test]
fn drop_unused_features_disables_session_compress() {
    let lz4 = crate::format::registry::LZ4_FEATURE.bit;
    let mut v = mount_compress(lz4_vol(4096).unmount().unwrap(), false).unwrap();
    assert!(v.compress_enabled());
    assert!(v.has_lz4_feature());
    assert_eq!(v.drop_unused_features(), Ok(vec!["lz4"]));
    assert!(!v.compress_enabled());
    assert!(!v.has_lz4_feature());
    let root = v.root().unwrap();
    let f = v.create(root, b"after_drop", 0o644).unwrap();
    v.write_at(f, 0, &compressible(64 * 1024, 55)).unwrap();
    assert!(!v.store.committed.incompat.has(lz4));
    assert!(
        file_extents(&mut v, f.ino)
            .iter()
            .all(|(_, e)| e.compression == 0)
    );
    clean(&mut v);
}
