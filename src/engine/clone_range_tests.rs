// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use alloc::vec;

use super::crypt::SlotKey;
use super::crypt_store_tests::{create_enc_root_flags, vol_features};
use super::format::{Key, T_EXTENT_DATA, WITH_INLINE, WITH_LZ4};
use super::fs::{
    Durability, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, FileExtent, InodeRef, SV,
    Volume,
};
use super::fs_tests::{clean, vol};
use super::tests::Rng;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

const BLOCK: usize = 4096;

fn data() -> Vec<u8> {
    (0..2 * 1024 * 1024)
        .map(|i| (i as u8).wrapping_mul(17))
        .collect()
}

fn extent_starts(v: &mut Volume<MemoryDisk>, ino: u64) -> Vec<u64> {
    v.store
        .range(
            SV,
            Key::new(ino, T_EXTENT_DATA, 0),
            Key::new(ino, T_EXTENT_DATA + 1, 0),
            usize::MAX,
        )
        .unwrap()
        .into_iter()
        .map(|(_, value)| FileExtent::decode(&value).unwrap().disk_start)
        .collect()
}

fn read(v: &mut Volume<MemoryDisk>, f: InodeRef) -> Vec<u8> {
    let len = v.getattr(f).unwrap().size as usize;
    let mut out = vec![0u8; len];
    assert_eq!(v.read_at(f, 0, &mut out).unwrap(), len);
    out
}

#[test]
fn aligned_clone_shares_extents_and_reclaims_after_both_links() {
    let mut v = vol(65_536, 1024);
    let root = v.root().unwrap();
    let src = v.create(root, b"src", 0o644).unwrap();
    let dst = v.create(root, b"dst", 0o644).unwrap();
    let baseline = v.statfs().1;
    let payload = data();
    v.write_at(src, 0, &payload).unwrap();
    let before = v.statfs().1;
    let src_starts = extent_starts(&mut v, src.ino);

    assert_eq!(
        v.clone_range(src, 0, dst, 0, payload.len() as u64).unwrap(),
        payload.len() as u64
    );
    assert_eq!(read(&mut v, dst), payload);
    assert_eq!(extent_starts(&mut v, dst.ino), src_starts);
    assert!(v.statfs().1 - before < 100, "clone allocated data blocks");

    let src_changed = vec![0x5a; 32 * BLOCK];
    v.write_at(src, BLOCK as u64, &src_changed).unwrap();
    assert_eq!(
        &read(&mut v, dst)[BLOCK..BLOCK + src_changed.len()],
        &payload[BLOCK..BLOCK + src_changed.len()]
    );

    let dst_changed = vec![0xa5; 16 * BLOCK];
    v.write_at(dst, 2 * BLOCK as u64, &dst_changed).unwrap();
    assert_eq!(
        &read(&mut v, src)[2 * BLOCK..2 * BLOCK + dst_changed.len()],
        &src_changed[BLOCK..BLOCK + dst_changed.len()]
    );

    v.unlink(root, b"src").unwrap();
    clean(&mut v);
    v.unlink(root, b"dst").unwrap();
    clean(&mut v);
    assert_eq!(v.statfs().1, baseline);
}

#[test]
fn clone_copies_unaligned_bytes_and_overwrites_existing_destination() {
    let mut v = vol(16_384, 1024);
    let root = v.root().unwrap();
    let src = v.create(root, b"src", 0o644).unwrap();
    let dst = v.create(root, b"dst", 0o644).unwrap();
    let payload = data();
    v.write_at(src, 0, &payload).unwrap();
    v.write_at(dst, 0, &[0xee; 700_000]).unwrap();

    let len = 300_123u64;
    assert_eq!(v.clone_range(src, 113, dst, 0, len).unwrap(), len);
    assert_eq!(
        read(&mut v, dst)[..len as usize],
        payload[113..113 + len as usize]
    );
    assert_eq!(read(&mut v, dst).len(), 700_000);
    clean(&mut v);
}

#[test]
fn clone_extends_and_same_file_nonoverlap_rejects_overlap() {
    let mut v = vol(16_384, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let payload = vec![0x3c; 1024 * 1024];
    v.write_at(f, 0, &payload).unwrap();

    assert_eq!(
        v.clone_range(f, 0, f, 512 * BLOCK as u64, payload.len() as u64)
            .unwrap(),
        payload.len() as u64
    );
    assert_eq!(v.getattr(f).unwrap().size, 768 * BLOCK as u64);
    let got = read(&mut v, f);
    assert_eq!(&got[512 * BLOCK..], payload.as_slice());
    assert_eq!(v.clone_range(f, 0, f, 4096, 8192), Err(NxfsError::Invalid));
    clean(&mut v);
}

/// Live `cp` of a 7,777-byte file hung the daemon: the reserve estimate
/// rounded a partial tail up to whole blocks inside its loop and
/// underflowed `left`. Lengths that are not a block multiple, from an
/// aligned offset, must clone and match.
#[test]
fn aligned_clone_of_partial_tail_lengths_completes() {
    let mut v = vol(65_536, 1024);
    let root = v.root().unwrap();
    let payload = data();
    for (i, len) in [1usize, 100, 4095, 4097, 7777, 3 * BLOCK + 5, 200_001]
        .into_iter()
        .enumerate()
    {
        let src = v.create(root, format!("s{i}").as_bytes(), 0o644).unwrap();
        let dst = v.create(root, format!("d{i}").as_bytes(), 0o644).unwrap();
        v.write_at(src, 0, &payload[..len]).unwrap();
        assert_eq!(
            v.clone_range(src, 0, dst, 0, len as u64).unwrap(),
            len as u64
        );
        assert_eq!(read(&mut v, dst), &payload[..len]);
        // Asking for more than the file holds clones up to EOF only.
        let dst2 = v.create(root, format!("e{i}").as_bytes(), 0o644).unwrap();
        assert_eq!(
            v.clone_range(src, 0, dst2, 0, len as u64 + 5000).unwrap(),
            len as u64
        );
        assert_eq!(read(&mut v, dst2), &payload[..len]);
    }
    clean(&mut v);
}

/// A file of `n` single-block extents of `byte`.
fn fragmented(v: &mut Volume<MemoryDisk>, name: &[u8], n: u64, byte: u8) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name, 0o644).unwrap();
    let other = v.create(root, &[name, b"-other"].concat(), 0o644).unwrap();
    for i in 0..n {
        v.write_at(f, i * BLOCK as u64, &[byte; BLOCK]).unwrap();
        v.write_at(other, i * BLOCK as u64, &[!byte; BLOCK])
            .unwrap();
    }
    f
}

/// `clone_range`, or in an encrypted subvolume, which refuses it, the plain
/// copy that `cp` falls back to.
fn copy(
    v: &mut Volume<MemoryDisk>,
    src: InodeRef,
    from: u64,
    dst: InodeRef,
    to: u64,
    len: u64,
) -> u64 {
    if !v.selected_is_encrypted() {
        return v.clone_range(src, from, dst, to, len).unwrap();
    }
    let size = v.getattr(src).unwrap().size;
    let n = size.saturating_sub(from).min(len);
    if n > 0 {
        let r = v.clone_range(src, from, dst, to, len);
        assert_eq!(r, Err(NxfsError::NotSupported));
        let mut buf = vec![0u8; n as usize];
        assert_eq!(v.read_at(src, from, &mut buf).unwrap(), n as usize);
        assert_eq!(v.write_at(dst, to, &buf).unwrap(), n as usize);
    }
    n
}

/// A volume in batched mode; `enc`: with an unlocked encrypted subvolume
/// selected. Returns its id and key as well.
fn batched(enc: bool) -> (Volume<MemoryDisk>, Option<(u64, SlotKey)>) {
    let mut v = Volume::format(MemoryDisk::new(32_768), [1; 16], [2; 16], (1, 0)).unwrap();
    let root = enc.then(|| {
        let (id, key) = create_enc_root_flags(&mut v, b"vault", 5, 40, 0);
        v.crypt_unlock(id, &key).unwrap();
        v.select_subvol(id).unwrap();
        (id, key)
    });
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    (v, root)
}

/// What `cp` does over an existing file: truncate, then clone. A truncate
/// frees 64 extents and leaves the rest for later; the clone must not take
/// that tail for part of the new file, nor lose new blocks to it.
#[test]
fn clone_onto_a_file_with_a_pending_truncate() {
    for (blocks, extra) in [(10, 100), (10, 0), (90, 1), (200, 4000), (0, 50)] {
        for (at, enc) in [
            (0u64, false),
            (3, false),
            (150, false),
            (0, true),
            (150, true),
        ] {
            let (mut v, vault) = batched(enc);
            let dst = fragmented(&mut v, b"dst", 120, 0xAA);
            let root = v.root().unwrap();
            let src = v.create(root, b"src", 0o644).unwrap();
            let len = blocks * BLOCK + extra;
            let body: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            v.write_at(src, 0, &body).unwrap();
            v.sync().unwrap();
            v.truncate(dst, 0).unwrap();
            let off = at * BLOCK as u64;
            assert_eq!(copy(&mut v, src, 0, dst, off, len as u64), len as u64);
            let mut want = vec![0u8; off as usize];
            want.extend_from_slice(&body);
            assert!(read(&mut v, dst) == want, "{blocks} + {extra} at {at}");
            v.sync().unwrap();
            assert!(read(&mut v, dst) == want);
            assert!(v.check().ok());
            let mut v = Volume::mount(v.unmount().unwrap(), false, (3, 0)).unwrap();
            if let Some((id, key)) = vault {
                v.crypt_unlock(id, &key).unwrap();
                v.select_subvol(id).unwrap();
            }
            assert!(read(&mut v, dst) == want);
        }
    }
}

/// Every call that changes file contents, mixed at random on fragmented
/// files in one batch, against plain byte vectors.
#[test]
fn random_file_calls_match_a_model() {
    for seed in 0..40u64 {
        let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 1) | 1;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let (mut v, _) = batched(seed % 4 == 3);
        if seed % 3 == 0 {
            // Many steps for one call.
            v.set_reclaim_items_per_txn(4).unwrap();
        }
        let root = v.root().unwrap();
        let mut files: Vec<(InodeRef, Vec<u8>)> = Vec::new();
        for i in 0..4u8 {
            let f = fragmented(&mut v, &[b'a' + i], 100, i + 1);
            files.push((f, vec![i + 1; 100 * BLOCK]));
        }
        const B: u64 = BLOCK as u64;
        for step in 0..120 {
            let a = below(4) as usize;
            let off = below(130) * B + if below(3) == 0 { below(B) } else { 0 };
            let len = 1 + below(40 * B);
            let len = if below(2) == 0 {
                len.next_multiple_of(B)
            } else {
                len
            };
            let (f, _) = files[a];
            let grow = |m: &mut Vec<u8>, end: u64| {
                if (m.len() as u64) < end {
                    m.resize(end as usize, 0);
                }
            };
            match below(9) {
                0..=1 => {
                    let size = if below(2) == 0 { 0 } else { below(110 * B) };
                    v.truncate(f, size).unwrap();
                    files[a].1.resize(size as usize, 0);
                }
                2 => {
                    let data = vec![step as u8; len as usize];
                    v.write_at(f, off, &data).unwrap();
                    grow(&mut files[a].1, off + len);
                    files[a].1[off as usize..(off + len) as usize].copy_from_slice(&data);
                }
                3 => {
                    // Many small extents.
                    for i in (0..120).step_by(2) {
                        v.write_at(f, i * B, &[step as u8; BLOCK]).unwrap();
                        grow(&mut files[a].1, (i + 1) * B);
                        files[a].1[(i * B) as usize..((i + 1) * B) as usize].fill(step as u8);
                    }
                }
                4 => {
                    let (mode, keep) = [
                        (0, false),
                        (FALLOC_KEEP_SIZE, true),
                        (FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, true),
                        (FALLOC_ZERO_RANGE, false),
                    ][below(4) as usize];
                    v.fallocate(f, mode, off, len).unwrap();
                    if !keep {
                        grow(&mut files[a].1, off + len);
                    }
                    if mode & (FALLOC_PUNCH_HOLE | FALLOC_ZERO_RANGE) != 0 {
                        let size = files[a].1.len() as u64;
                        let (s, e) = (off.min(size), (off + len).min(size));
                        files[a].1[s as usize..e as usize].fill(0);
                    }
                }
                5..=7 => {
                    let b = (a + 1 + below(3) as usize) % 4;
                    let from = if below(4) == 0 { off % (20 * B) } else { 0 };
                    let to = if below(2) == 0 { 0 } else { off };
                    if below(2) == 0 {
                        v.truncate(files[b].0, 0).unwrap();
                        files[b].1.clear();
                    }
                    let n = copy(&mut v, f, from, files[b].0, to, len);
                    let want = (files[a].1.len() as u64).saturating_sub(from).min(len);
                    assert_eq!(n, want);
                    if n > 0 {
                        let part = files[a].1[from as usize..(from + n) as usize].to_vec();
                        grow(&mut files[b].1, to + n);
                        files[b].1[to as usize..(to + n) as usize].copy_from_slice(&part);
                    }
                }
                _ => {
                    if below(3) == 0 {
                        v.sync().unwrap();
                    }
                }
            }
            for (i, (f, want)) in files.iter().enumerate() {
                let got = read(&mut v, *f);
                assert!(got == *want, "seed {seed} step {step} file {i}");
            }
        }
        v.sync().unwrap();
        let report = v.check();
        assert!(report.ok(), "seed {seed}: {:#?}", report.problems);
        assert_eq!(v.root().unwrap(), root);
    }
}

/// The parts of a clone that are copied, not shared, are written like any others: behind
/// the end of a deleted file that is still open they must not take what the same clone
/// has put there for the rest of a truncate.
#[test]
fn a_clone_into_a_deleted_open_file_is_whole() {
    let block = BLOCK as u64;
    let all = data();
    // The source: its length, and its holes in blocks.
    let sources: [(usize, &[(usize, usize)]); 4] = [
        (40 * BLOCK, &[]),
        (40 * BLOCK + 100, &[]),
        (40 * BLOCK, &[(7, 9), (20, 21)]),
        (40 * BLOCK + 1, &[(0, 1), (11, 30)]),
    ];
    for (len, holes) in sources {
        for (deleted, was, to) in [
            (false, 0, 0),
            (true, 0, 0),
            (true, 60, 0),
            (true, 0, 5),
            (true, 60, 5),
            (true, 3, 5),
        ] {
            let what = alloc::format!("{len} {holes:?} {deleted} {was} {to}");
            let mut v = vol(4096, 1024);
            let root = v.root().unwrap();
            let src = v.create(root, b"src", 0o644).unwrap();
            let dst = v.create(root, b"dst", 0o644).unwrap();
            let mut want = all[..len].to_vec();
            v.write_at(src, 0, &want).unwrap();
            for &(from, end) in holes {
                want[from * BLOCK..end * BLOCK].fill(0);
                let mode = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
                let (at, n) = (from as u64 * block, (end - from) as u64 * block);
                v.fallocate(src, mode, at, n).unwrap();
            }
            v.open(dst).unwrap();
            v.write_at(dst, 0, &vec![0xEE; was * BLOCK]).unwrap();
            if deleted {
                v.unlink(root, b"dst").unwrap();
            }
            v.truncate(dst, 0).unwrap();
            let n = v.clone_range(src, 0, dst, to * block, len as u64).unwrap();
            assert_eq!(n, len as u64, "{what}");
            let mut all = vec![0; to as usize * BLOCK];
            all.extend_from_slice(&want);
            assert!(read(&mut v, dst) == all, "{what}");
            assert!(read(&mut v, src) == want, "{what}");
            clean(&mut v);
        }
    }
}

/// Holes and preallocated space of the source are holes in the copy, compressed data is
/// copied in long pieces, and what the copy had there before is gone.
#[test]
fn a_clone_of_a_sparse_file_has_its_holes() {
    let mut v = Volume::format_features(
        MemoryDisk::new(32_768),
        [1; 16],
        [2; 16],
        (1, 0),
        1024,
        WITH_LZ4,
    )
    .unwrap();
    let root = v.root().unwrap();
    let block = BLOCK as u64;
    for tail in [0u64, 77] {
        let src = v.create(root, b"src", 0o644).unwrap();
        // Shared, a hole, preallocated, compressed, a hole up to the end.
        v.write_at(src, 0, &data()[..5 * BLOCK]).unwrap();
        v.fallocate(src, 0, 50 * block, 30 * block).unwrap();
        v.write_at(src, 60 * block, &[4; BLOCK]).unwrap();
        v.set_compression(src, true).unwrap();
        v.write_at(src, 100 * block, &[9; 64 * BLOCK]).unwrap();
        let size = 9000 * block + tail;
        v.truncate(src, size).unwrap();
        let want = read(&mut v, src);
        for old in [0, 1, 200] {
            let dst = v.create(root, b"dst", 0o644).unwrap();
            v.write_at(dst, 0, &vec![0xee; old * BLOCK]).unwrap();
            if old == 1 {
                v.truncate(dst, 100).unwrap();
            }
            let before = v.statfs().1;
            assert_eq!(v.clone_range(src, 0, dst, 0, size), Ok(size));
            assert!(v.statfs().1 < before + 120, "{tail} {old}");
            assert!(read(&mut v, dst) == want, "{tail} {old}");
            let items = extent_starts(&mut v, dst.ino).len();
            assert!(items <= 12, "{tail} {old}: {items} items");
            clean(&mut v);
            // Only a part, over data and into the middle of another file.
            let part = v.clone_range(src, 3 * block, dst, 40 * block, 120 * block);
            assert_eq!(part, Ok(120 * block));
            let mut both = want.clone();
            let (from, to) = (3 * BLOCK, 40 * BLOCK);
            both[to..to + 120 * BLOCK].copy_from_slice(&want[from..from + 120 * BLOCK]);
            assert!(read(&mut v, dst) == both, "{tail} {old}: part");
            v.unlink(root, b"dst").unwrap();
            clean(&mut v);
        }
        v.unlink(root, b"src").unwrap();
        clean(&mut v);
    }
}

/// A hole costs nothing, however long it is, and the byte limit of one call counts
/// from the first extent of either file.
#[test]
fn a_clone_passes_a_long_hole_at_once() {
    let mut v = vol(32_768, 1024);
    let root = v.root().unwrap();
    let block = BLOCK as u64;
    let max = i64::MAX as u64;
    let far = 1 << 62;
    let src = v.create(root, b"src", 0o644).unwrap();
    v.write_at(src, far, &data()).unwrap();
    v.truncate(src, max).unwrap();
    let dst = v.create(root, b"dst", 0o644).unwrap();
    let first = v.clone_range(src, 0, dst, 0, max).unwrap();
    assert!(first > far && first < max);
    // Only the hole up to the end is left.
    let rest = v.clone_range(src, first, dst, first, max).unwrap();
    assert_eq!(first + rest, max);
    assert_eq!(v.getattr(dst).unwrap().size, max);
    let mut got = vec![0; data().len()];
    v.read_at(dst, far, &mut got).unwrap();
    assert!(got == data());
    assert_eq!(v.seek_data(dst, 0), Ok(far));
    clean(&mut v);

    // A part of the destination in front of the data of the source is replaced.
    let old = v.create(root, b"old", 0o644).unwrap();
    v.write_at(old, 1000 * block, &data()).unwrap();
    assert_eq!(v.unmapped_bytes(old, 0, max), Ok(1000 * block));
    assert_eq!(v.unmapped_bytes(old, 1, max), Ok(0));
    let mut done = 0;
    let mut calls = 0;
    while done < max {
        done += v.clone_range(src, done, old, done, max - done).unwrap();
        calls += 1;
    }
    assert!(calls <= 4, "{calls}");
    assert_eq!(v.seek_data(old, 0), Ok(far));
    assert_eq!(
        v.getattr(old).unwrap().blocks,
        v.getattr(src).unwrap().blocks
    );
    // The end of the destination has to be a place in a file.
    let small = v.create(root, b"small", 0o644).unwrap();
    assert_eq!(
        v.clone_range(src, 0, small, far, max),
        Err(NxfsError::FileTooLarge)
    );
    clean(&mut v);
}

/// The last block of a clone is only part of one. It is left out where both files have
/// nothing, and never where the source keeps its bytes inside the inode.
#[test]
fn the_partial_end_of_a_clone_is_copied_unless_it_is_a_hole() {
    for features in [0, WITH_INLINE] {
        let mut v = Volume::format_features(
            MemoryDisk::new(4096),
            [1; 16],
            [2; 16],
            (1, 0),
            1024,
            features,
        )
        .unwrap();
        let root = v.root().unwrap();
        let block = BLOCK as u64;
        let small = v.create(root, b"small", 0o644).unwrap();
        v.write_at(small, 0, b"twelve bytes").unwrap();
        let sparse = v.create(root, b"sparse", 0o644).unwrap();
        v.write_at(sparse, 0, &data()[..BLOCK]).unwrap();
        v.truncate(sparse, 9 * block + 5).unwrap();
        for (n, src) in [small, sparse].into_iter().enumerate() {
            let want = read(&mut v, src);
            let len = want.len() as u64;
            for old in [0, 3, BLOCK, 12 * BLOCK] {
                let dst = v.create(root, b"dst", 0o644).unwrap();
                v.write_at(dst, 0, &vec![0xee; old]).unwrap();
                assert_eq!(v.clone_range(src, 0, dst, 0, len), Ok(len));
                let got = read(&mut v, dst);
                assert!(got[..want.len()] == want, "{features} {n} {old}");
                assert!(got[want.len()..].iter().all(|&b| b == 0xee));
                assert_eq!(got.len(), old.max(want.len()));
                // (A destination with its bytes inside the inode is copied to.)
                if n == 1 && (old == BLOCK || features == 0 && old < BLOCK) {
                    assert_eq!(v.getattr(dst).unwrap().blocks, 1, "{features} {old}");
                }
                v.unlink(root, b"dst").unwrap();
                clean(&mut v);
            }
        }
    }
}

/// A clone up to the end of the source shares also the last block, if the destination
/// has nothing behind it. What comes behind either end later stays apart.
#[test]
fn a_clone_of_a_whole_file_shares_its_last_block() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let want = data()[..9000].to_vec();
    for (old, shared) in [(0, true), (9000, true), (8500, true), (9001, false)] {
        let src = v.create(root, b"src", 0o644).unwrap();
        v.write_at(src, 0, &want).unwrap();
        let dst = v.create(root, b"dst", 0o644).unwrap();
        v.write_at(dst, 0, &vec![0xee; old]).unwrap();
        assert_eq!(v.clone_range(src, 0, dst, 0, 9000), Ok(9000));
        let a = v.getattr(dst).unwrap();
        assert_eq!((a.size, a.blocks), (old.max(9000) as u64, 3));
        let same = extent_starts(&mut v, src.ino) == extent_starts(&mut v, dst.ino);
        assert_eq!(same, shared, "{old}");
        assert!(read(&mut v, dst)[..9000] == want[..]);
        clean(&mut v);
        v.write_at(dst, 9100, b"x").unwrap();
        let got = read(&mut v, dst);
        assert!(got[..9000] == want[..] && got[9100] == b'x');
        assert!(got[old.max(9000)..9100].iter().all(|&b| b == 0));
        v.truncate(src, 3 * BLOCK as u64).unwrap();
        let got = read(&mut v, src);
        assert!(got[..9000] == want[..] && got[9000..].iter().all(|&b| b == 0));
        v.unlink(root, b"dst").unwrap();
        clean(&mut v);
        assert!(read(&mut v, src)[..9000] == want[..]);
        v.unlink(root, b"src").unwrap();
        clean(&mut v);
    }
}

/// A small file whose data is in the tree gets the hole and the shared blocks behind it,
/// not a copy.
#[test]
fn a_clone_behind_the_data_of_a_small_file_copies_nothing() {
    const B: u64 = BLOCK as u64;
    let mut v = vol_features(4096, 1024, WITH_INLINE);
    let root = v.root().unwrap();
    let src = v.create(root, b"src", 0o644).unwrap();
    v.write_at(src, 2000 * B, &data()).unwrap();
    let len = v.getattr(src).unwrap().size;
    let dst = v.create(root, b"dst", 0o644).unwrap();
    v.write_at(dst, 0, b"ten bytes!").unwrap();
    v.sync().unwrap();
    let before = v.statfs().1;
    let mut done = B;
    while done < len {
        done += v.clone_range(src, done, dst, done, len - done).unwrap();
    }
    v.sync().unwrap();
    let used = v.statfs().1 - before;
    assert!(used < 32, "{used} blocks");
    assert_eq!(v.getattr(dst).unwrap().blocks, 513);
    let (a, b) = (read(&mut v, src), read(&mut v, dst));
    assert!(b[..10] == *b"ten bytes!" && b[10..BLOCK].iter().all(|&x| x == 0));
    assert!(a[BLOCK..] == b[BLOCK..]);
    clean(&mut v);
}

/// The end is that of the source, not of the length that was asked for.
#[test]
fn a_clone_up_to_the_largest_size_of_a_file() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let src = v.create(root, b"src", 0o644).unwrap();
    v.write_at(src, 0, &[7; 4095]).unwrap();
    let dst = v.create(root, b"dst", 0o644).unwrap();
    let at = i64::MAX as u64 - 4095;
    assert_eq!(v.clone_range(src, 0, dst, at, 8192), Ok(4095));
    assert_eq!(v.getattr(dst).unwrap().size, i64::MAX as u64);
    assert_eq!(
        v.clone_range(src, 0, dst, at + 1, 8192),
        Err(NxfsError::FileTooLarge)
    );
    clean(&mut v);
}

/// A volume with LZ4, and two files of it.
fn pair() -> (Volume<MemoryDisk>, InodeRef, InodeRef) {
    let disk = MemoryDisk::new(32_768);
    let mut v =
        Volume::format_features(disk, [1; 16], [2; 16], (1, 0), 1024, WITH_LZ4 | WITH_INLINE)
            .unwrap();
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    (v, a, b)
}

/// Equal data is shared; nothing but the place of the data changes.
#[test]
fn dedupe_shares_equal_data() {
    let (mut v, a, b) = pair();
    let len = data().len() as u64;
    v.write_at(a, 0, &data()).unwrap();
    v.write_at(b, 0, &data()).unwrap();
    v.setattr(b, Some(0o6755), None, None, None, None).unwrap();
    v.set_now((50, 0)).unwrap();
    let (was, used) = (v.getattr(b).unwrap(), v.statfs().1);
    let mut done = 0;
    while done < len {
        let n = v.dedupe_range(a, done, b, done, len - done).unwrap();
        assert!(n > 0);
        done += n;
    }
    assert_eq!(done, len);
    for fb in 0..len / BLOCK as u64 {
        let at = [a, b].map(|f| {
            let (s, e) = v.extent_at(f.ino, fb).unwrap().unwrap();
            e.disk_start + fb - s
        });
        assert_eq!(at[0], at[1], "block {fb}");
    }
    let is = v.getattr(b).unwrap();
    assert_eq!((is.mtime, is.ctime), (was.mtime, was.ctime));
    assert_eq!(
        (is.mode, is.size, is.blocks),
        (was.mode, was.size, was.blocks)
    );
    clean(&mut v);
    let now = v.statfs().1;
    assert!(now < used - len / BLOCK as u64 + 40, "{used}, then {now}");
    // Again: nothing to do, and nothing is written.
    let before = v.store.txn_gen();
    assert_eq!(v.dedupe_range(a, 0, b, 0, len), Ok(len));
    assert_eq!(v.store.txn_gen(), before);
    // Each file has its own data from now on.
    v.write_at(a, 5000, &[1; 9000]).unwrap();
    assert!(read(&mut v, b) == data());
    clean(&mut v);
}

/// It goes up to the first block that differs, whatever the caller says.
#[test]
fn dedupe_does_not_believe_the_caller() {
    let (mut v, a, b) = pair();
    let block = BLOCK as u64;
    v.write_at(a, 0, &data()[..40 * BLOCK]).unwrap();
    v.write_at(b, 0, &data()[..40 * BLOCK]).unwrap();
    v.write_at(b, 17 * block + 9, b"x").unwrap();
    let want = read(&mut v, b);
    let done = v.dedupe_range(a, 0, b, 0, 40 * block).unwrap();
    assert_eq!(done, 17 * block);
    assert_eq!(v.dedupe_range(a, done, b, done, 3 * block), Ok(0));
    assert!(read(&mut v, b) == want);
    // Zeros in the place of a hole, and the other way round.
    v.fallocate(a, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 8 * block)
        .unwrap();
    v.write_at(b, 0, &[0; 5 * BLOCK]).unwrap();
    let want = read(&mut v, b);
    assert_eq!(v.dedupe_range(a, 0, b, 0, 8 * block), Ok(5 * block));
    assert!(v.extent_at(b.ino, 4).unwrap().is_none());
    assert!(v.extent_at(b.ino, 5).unwrap().is_some());
    assert!(read(&mut v, b) == want);
    v.write_at(a, 0, &[0; 5 * BLOCK]).unwrap();
    assert_eq!(v.dedupe_range(a, 0, b, 0, 5 * block), Ok(5 * block));
    assert!(v.extent_at(b.ino, 0).unwrap().is_none());
    clean(&mut v);
}

/// Ranges that are refused, and data that is left alone.
#[test]
fn dedupe_at_its_limits() {
    let (mut v, a, b) = pair();
    let block = BLOCK as u64;
    let root = v.root().unwrap();
    for f in [a, b] {
        v.write_at(f, 0, &data()[..3 * BLOCK + 100]).unwrap();
    }
    let size = 3 * block + 100;
    let bad = Err(NxfsError::Invalid);
    assert_eq!(v.dedupe_range(a, 0, b, 0, size + 1), bad);
    assert_eq!(v.dedupe_range(a, 0, b, 0, block + 1), bad);
    assert_eq!(v.dedupe_range(a, 1, b, 0, block), bad);
    assert_eq!(v.dedupe_range(a, 0, b, 1, block), bad);
    assert_eq!(v.dedupe_range(a, 0, a, block, 2 * block), bad);
    assert_eq!(v.dedupe_range(a, u64::MAX - 4095, b, 0, block), bad);
    assert_eq!(v.dedupe_range(root, 0, b, 0, block), bad);
    // The rest of the last block, if both end there.
    assert_eq!(v.dedupe_range(a, 0, b, 0, size), Ok(size));
    assert_eq!(extent_starts(&mut v, a.ino), extent_starts(&mut v, b.ino));
    v.write_at(b, 0, &data()[..4 * BLOCK]).unwrap();
    assert_eq!(v.dedupe_range(a, 0, b, 0, size), bad);
    assert_eq!(v.dedupe_range(a, 0, b, 0, 3 * block), Ok(3 * block));
    // Compressed data can be replaced, but not shared. Small files stay where they are.
    let c = v.create(root, b"c", 0o644).unwrap();
    v.set_compression(c, true).unwrap();
    v.write_at(c, 0, &[7; 64 * BLOCK]).unwrap();
    let d = v.create(root, b"d", 0o644).unwrap();
    v.write_at(d, 0, &[7; 64 * BLOCK]).unwrap();
    let (cs, ds) = (extent_starts(&mut v, c.ino), extent_starts(&mut v, d.ino));
    assert_eq!(v.dedupe_range(c, 0, d, 0, 64 * block), Ok(64 * block));
    assert_eq!(extent_starts(&mut v, d.ino), ds);
    assert_eq!(v.dedupe_range(d, 0, c, 0, 64 * block), Ok(64 * block));
    assert_ne!(extent_starts(&mut v, c.ino), cs);
    assert_eq!(read(&mut v, c), [7; 64 * BLOCK]);
    for name in [b"s", b"t"] {
        let f = v.create(root, name, 0o644).unwrap();
        v.write_at(f, 0, b"small").unwrap();
    }
    let (s, t) = (v.lookup(root, b"s").unwrap(), v.lookup(root, b"t").unwrap());
    assert_eq!(v.dedupe_range(s, 0, t, 0, 5), Ok(5));
    assert_eq!(extent_starts(&mut v, t.ino), [0]);
    clean(&mut v);
}

/// Random calls on two files of a few kinds of blocks: no call changes any data.
#[test]
fn dedupe_never_changes_data() {
    let block = BLOCK as u64;
    let (mut shared, mut differed) = (0, 0);
    for seed in 0..40 {
        let mut rng = Rng(seed * 77 + 5);
        let (mut v, a, b) = pair();
        v.set_compression(b, seed % 4 == 3).unwrap();
        let files = [a, b];
        for f in files {
            v.truncate(f, 64 * block + seed % 3 * 50).unwrap();
        }
        for step in 0..120 {
            let f = files[rng.below(2) as usize];
            let (at, n) = (rng.below(60), 1 + rng.below(4));
            match rng.below(6) {
                0 | 1 => {
                    let one = vec![rng.below(3) as u8; n as usize * BLOCK];
                    v.write_at(f, at * block, &one).unwrap();
                }
                2 => {
                    let mode = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
                    v.fallocate(f, mode, at * block, n * block).unwrap();
                }
                3 => v
                    .fallocate(f, FALLOC_KEEP_SIZE, at * block, n * block)
                    .unwrap(),
                _ => {
                    let (from, to) = (rng.below(48), rng.below(48));
                    let len = (1 + rng.below(16)) * block;
                    let was = files.map(|f| read(&mut v, f));
                    let g = files[rng.below(2) as usize];
                    match v.dedupe_range(f, from * block, g, to * block, len) {
                        Ok(0) => differed += 1,
                        Ok(_) => shared += 1,
                        r => assert_eq!((r, f == g), (Err(NxfsError::Invalid), true)),
                    }
                    assert!(files.map(|f| read(&mut v, f)) == was, "{seed} {step}");
                }
            }
        }
        clean(&mut v);
    }
    assert!(shared > 100 && differed > 100, "{shared} {differed}");
}
