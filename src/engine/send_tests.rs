// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Comprehensive tests for NXFS send / receive (`docs/v1/STREAM.md`).
//!
//! Covers:
//! - Stream codec round-trips (LZ4 multi-chunk, `OPTIONAL` unknown records,
//!   bad CRCs, bad version, trailing garbage, 1 MiB data bound).
//! - Full & incremental sends across all file types (regular, dir, short/long
//!   symlinks, chr/blk/fifo/sock), special mode bits, negative timestamps,
//!   hard links, renames, `RENAME_EXCHANGE`, directory hierarchy inversions,
//!   sparse files/holes/prealloc, identical-rewrite checksum dedup, inline &
//!   LZ4-compressed files, `nex.*` and POSIX ACL xattrs, and round-trip send
//!   back to origin.
//! - Format-bit invariance on volumes that never received, `T_RECEIVED` and
//!   `SUBVOL_RECEIVING` fsck/repair/visibility rules.
//! - Incremental stream size proportional to changed bytes.
//! - Seeded model tests comparing every field of received vs original
//!   subvolumes across snapshot chains `S1..S6`.
//! - Systematic stream corruption (truncation, bit flips, dropped, duplicated,
//!   and reordered records) leaving fsck clean and recoverable.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::format::{
    BLOCK, FIRST_SUBVOL, Key, ROOT_INO, ROOT_TREE, ReceivedItem, T_DIR_INDEX, T_EXTENT_DATA,
    T_INODE, T_RECEIVED, WITH_INLINE, WITH_LZ4, get_u32,
};
use super::fs::{
    Durability, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, InodeItem, MAX_INLINE,
    MountOptions, RENAME_EXCHANGE, RepairOptions, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK,
    S_IFMT, S_IFREG, S_IFSOCK, SUBVOL_READ_ONLY, SUBVOL_RECEIVING, TEST_DECOMPRESS_CALLS, Volume,
};
use super::send::{
    FLAG_FINAL, FLAG_OPTIONAL, HeaderRecord, InodeRecord, MAX_DATA_LEN, REC_HEADER, RECORD_CRC_LEN,
    RECORD_HEADER_LEN, ReceiveOptions, Record, SendOptions, StreamReader, StreamWriter,
    SubvolRecord,
};
use super::tests::Rng;
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const SRC_UUID: [u8; 16] = [0x11; 16];
const SRC_HKEY: [u8; 16] = [0x22; 16];
const DST_UUID: [u8; 16] = [0x33; 16];
const DST_HKEY: [u8; 16] = [0x44; 16];

#[derive(Clone, Debug, PartialEq, Eq)]
struct FullInodeSnap {
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    rdev: u64,
    flags: u64,
    size: u64,
    atime: (u64, u32),
    mtime: (u64, u32),
    ctime: (u64, u32),
    crtime: (u64, u32),
    project: u32,
    xattr_count: u64,
    xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
    entries: BTreeMap<Vec<u8>, u64>,
    data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FullSubvolSnap {
    next_ino: u64,
    created: (u64, u32),
    inodes: BTreeMap<u64, FullInodeSnap>,
}

fn capture_subvol<D: BlockDevice>(v: &mut Volume<D>, sv_id: u64) -> FullSubvolSnap {
    let orig = v.selected_subvol();
    if orig != sv_id {
        v.select_subvol(sv_id).unwrap();
    }
    let sv_item = v.subvol_item(sv_id).unwrap();
    let mut inodes: BTreeMap<u64, FullInodeSnap> = BTreeMap::new();
    let mut queue = vec![ROOT_INO];
    while let Some(ino) = queue.pop() {
        if inodes.contains_key(&ino) {
            continue;
        }
        let r = v.inode_ref(ino).unwrap();
        let item = v.getattr(r).unwrap();
        let mut xattrs = BTreeMap::new();
        for name in v.list_xattr(r).unwrap() {
            let val = v.get_xattr(r, &name).unwrap();
            xattrs.insert(name, val);
        }
        let mut entries = BTreeMap::new();
        let mut data = Vec::new();
        match item.mode & S_IFMT {
            S_IFDIR => {
                let mut cookie = 0;
                loop {
                    let batch = v.readdir(r, cookie, 64).unwrap();
                    let Some(last) = batch.last() else { break };
                    cookie = last.next;
                    for e in batch {
                        assert!(
                            entries.insert(e.name, e.ino).is_none(),
                            "duplicate entry in dir {ino}"
                        );
                        if !inodes.contains_key(&e.ino) {
                            queue.push(e.ino);
                        }
                    }
                }
            }
            S_IFLNK => {
                data = v.readlink(r).unwrap();
            }
            S_IFREG => {
                data = vec![0u8; item.size as usize];
                let mut off = 0usize;
                while off < data.len() {
                    let n = v.read_at(r, off as u64, &mut data[off..]).unwrap();
                    assert!(n > 0, "short read at {off} of {}", data.len());
                    off += n;
                }
            }
            _ => {}
        }
        inodes.insert(
            ino,
            FullInodeSnap {
                mode: item.mode,
                uid: item.uid,
                gid: item.gid,
                nlink: item.nlink,
                rdev: item.rdev,
                flags: item.flags,
                size: item.size,
                atime: item.atime,
                mtime: item.mtime,
                ctime: item.ctime,
                crtime: item.crtime,
                project: item.project,
                xattr_count: item.xattr_count,
                xattrs,
                entries,
                data,
            },
        );
    }
    if orig != sv_id {
        v.select_subvol(orig).unwrap();
    }
    FullSubvolSnap {
        next_ino: sv_item.next_ino,
        created: sv_item.created,
        inodes,
    }
}

pub(crate) fn assert_subvols_equal<D1: BlockDevice, D2: BlockDevice>(
    src: &mut Volume<D1>,
    src_sv: u64,
    dst: &mut Volume<D2>,
    dst_sv: u64,
    ctx: &str,
) {
    let a = capture_subvol(src, src_sv);
    let b = capture_subvol(dst, dst_sv);
    assert_eq!(a.next_ino, b.next_ino, "{ctx}: next_ino mismatch");
    assert_eq!(a.created, b.created, "{ctx}: created mismatch");
    assert_eq!(
        a.inodes.keys().collect::<Vec<_>>(),
        b.inodes.keys().collect::<Vec<_>>(),
        "{ctx}: inode number sets differ"
    );
    for (ino, ai) in &a.inodes {
        let bi = &b.inodes[ino];
        assert_eq!(ai, bi, "{ctx}: inode {ino} differs");
    }
    let sr = src.check();
    assert!(sr.ok(), "{ctx}: src fsck: {:#?}", sr.problems);
    let dr = dst.check();
    assert!(dr.ok(), "{ctx}: dst fsck: {:#?}", dr.problems);
}

pub(crate) fn send_to_vec<D: BlockDevice>(
    v: &mut Volume<D>,
    snap: u64,
    parent: Option<u64>,
    lz4: bool,
) -> Vec<u8> {
    let mut buf = Vec::new();
    v.send(snap, parent, &SendOptions::new().with_lz4(lz4), &mut buf)
        .unwrap();
    buf
}

pub(crate) fn receive_from_slice<D: BlockDevice>(
    v: &mut Volume<D>,
    stream: &[u8],
    name: Option<&[u8]>,
) -> super::format::Result<u64> {
    let mut src = stream;
    let opts = match name {
        Some(n) => ReceiveOptions::new().with_name(n.to_vec()),
        None => ReceiveOptions::new(),
    };
    v.receive(&mut src, &opts)
}

/// Split a valid raw stream into `(offset, total_len)` spans for every record.
fn record_spans(stream: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut pos = 0usize;
    while pos < stream.len() {
        let len = get_u32(stream, pos + 4) as usize;
        let total = RECORD_HEADER_LEN + len + RECORD_CRC_LEN;
        assert!(pos + total <= stream.len());
        spans.push((pos, total));
        pos += total;
    }
    spans
}

// ======================================================================
// 1. Stream codec unit tests
// ======================================================================

#[test]
fn stream_codec_round_trip_lz4_and_optional_records() {
    let hdr = HeaderRecord {
        volume_uuid: SRC_UUID,
        snapshot_uuid: [0xaa; 16],
        snapshot_generation: 42,
        parent_uuid: [0; 16],
        parent_generation: 0,
        engine_version: String::from("1.0.0-alpha"),
    };
    let sv = SubvolRecord {
        name: b"snap1".to_vec(),
        next_ino: 300,
        created: (1_700_000_000, 123_456_789),
    };
    let ino = InodeRecord {
        ino: 257,
        mode: S_IFREG | 0o644,
        uid: 1000,
        gid: 1000,
        // (Without `final` they say nothing: STREAM.md 5.)
        nlink: 0,
        rdev: 0,
        flags: 0,
        size: 0,
        atime: (100, 1),
        mtime: (200, 2),
        ctime: (300, 3),
        crtime: (400, 4),
        project: 0,
    };
    // Multi-chunk compressible payload (> 64 KiB) to exercise multi-block LZ4 framing.
    let mut big_comp = Vec::with_capacity(140_000);
    for i in 0..140_000usize {
        big_comp.push(((i / 64) % 16) as u8);
    }
    // Incompressible payload falls back to uncompressed WRITE automatically.
    let mut rng = Rng(0x55aa_1234_5678_9abc);
    let rand_data: Vec<u8> = (0..4096).map(|_| rng.next() as u8).collect();

    let records = vec![
        Record::Header(hdr.clone()),
        Record::Subvol(sv.clone()),
        Record::Inode(ino),
        Record::Link {
            dir_ino: ROOT_INO,
            target_ino: 257,
            name: b"file".to_vec(),
        },
        Record::Unlink {
            dir_ino: ROOT_INO,
            name: b"old".to_vec(),
        },
        Record::Symlink {
            ino: 258,
            target: b"/usr/bin/env".to_vec(),
        },
        Record::Write {
            ino: 257,
            offset: 0,
            data: big_comp.clone(),
        },
        Record::Write {
            ino: 257,
            offset: 140_000,
            data: rand_data.clone(),
        },
        Record::Hole {
            ino: 257,
            offset: 4096,
            length: 8192,
        },
        Record::Truncate {
            ino: 257,
            size: 144_096,
        },
        Record::XattrSet {
            ino: 257,
            name: b"nex.tag".to_vec(),
            value: b"important".to_vec(),
        },
        Record::XattrDel {
            ino: 257,
            name: b"user.gone".to_vec(),
        },
        Record::Delete { ino: 259 },
    ];

    let mut raw = Vec::new();
    let end = {
        let mut w = StreamWriter::new(&mut raw, true);
        for r in &records {
            w.write_record(r).unwrap();
        }
        // Inject an unknown record carrying FLAG_OPTIONAL: must be skipped cleanly.
        w.write_raw(999, FLAG_OPTIONAL, b"future", &[b"-optional-payload"])
            .unwrap();
        w.finish().unwrap()
    };
    assert_eq!(end.record_count, records.len() as u64 + 1);
    // Compressed stream must be dramatically smaller than raw 140 KiB payload.
    assert!(
        raw.len() < 40_000,
        "expected LZ4 compression, got {} bytes",
        raw.len()
    );

    let mut slice = raw.as_slice();
    let mut reader = StreamReader::new(&mut slice);
    let mut decoded = Vec::new();
    while let Some(r) = reader.next_record().unwrap() {
        if let Record::End(e) = r {
            assert_eq!(e, end);
            break;
        }
        decoded.push(r);
    }
    assert_eq!(reader.skipped_optional(), 1);
    assert_eq!(decoded, records);
    assert_eq!(reader.next_record().unwrap(), None);

    // Unknown record WITHOUT FLAG_OPTIONAL must fail with NotSupported.
    let mut req = Vec::new();
    {
        let mut w = StreamWriter::new(&mut req, false);
        w.write_record(&Record::Header(hdr)).unwrap();
        w.write_raw(999, 0, b"required", &[]).unwrap();
        w.finish().unwrap();
    }
    let mut s = req.as_slice();
    let mut r = StreamReader::new(&mut s);
    assert!(matches!(r.next_record(), Ok(Some(Record::Header(_)))));
    assert_eq!(r.next_record(), Err(NxfsError::NotSupported));

    // Trailing garbage after END must fail with Corrupted.
    let mut with_tail = raw.clone();
    with_tail.push(0x42);
    let mut s = with_tail.as_slice();
    let mut r = StreamReader::new(&mut s);
    let mut saw_err = false;
    loop {
        match r.next_record() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(NxfsError::Corrupted) => {
                saw_err = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
    assert!(saw_err, "trailing bytes after END must fail");

    // Oversized WRITE (> 1 MiB) is rejected by the writer.
    let mut dummy = Vec::new();
    let mut w = StreamWriter::new(&mut dummy, false);
    assert_eq!(
        w.write_record(&Record::Write {
            ino: 257,
            offset: 0,
            data: vec![0u8; MAX_DATA_LEN + 1],
        }),
        Err(NxfsError::ArgTooBig)
    );
}

// ======================================================================
// 2. Full & incremental feature coverage + round-trip to origin
// ======================================================================

#[test]
fn full_and_incremental_feature_coverage() {
    // Sender has COMPRESS_LZ4 + INLINE_DATA; receiver has plain default features.
    let mut src = Volume::format_features(
        MemoryDisk::new(8192),
        SRC_UUID,
        SRC_HKEY,
        (1000, 0),
        1024,
        WITH_LZ4 | WITH_INLINE,
    )
    .unwrap();
    let mut dst =
        Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();

    // Build rich S1: all file types, special mode bits, negative timestamp,
    // hard links, short+long symlinks, sparse+prealloc+LZ4+inline files,
    // nex.* & POSIX ACL & large (>1 KiB) xattrs.
    let root = src.root().unwrap();
    src.setattr(
        root,
        Some(0o750),
        Some(10),
        Some(20),
        Some((1001, 111)),
        Some((1002, 222)),
    )
    .unwrap();
    src.set_xattr(root, b"nex.volume.role", b"primary", 0)
        .unwrap();

    src.set_creator(1000, 2000);
    let dir_a = src.mkdir(root, b"a", 0o2755).unwrap();
    let dir_b = src.mkdir(dir_a, b"b", 0o1777).unwrap();

    // Small inline file with negative pre-1970 mtime.
    let small = src.create(root, b"small", 0o4755).unwrap();
    src.write_at(small, 0, b"inline payload!").unwrap();
    src.setattr(
        small,
        None,
        None,
        None,
        Some(((-86_400i64) as u64, 500)),
        Some(((-1000i64) as u64, 999_999_999)),
    )
    .unwrap();

    // Sparse file with holes + prealloc + data + nex.* and POSIX ACL xattrs.
    let sparse = src.create(dir_a, b"sparse", 0o640).unwrap();
    src.write_at(sparse, 0, &[0x11u8; 5000]).unwrap();
    src.write_at(sparse, 10 * BLOCK as u64, &[0x22u8; 9000])
        .unwrap();
    src.truncate(sparse, 20 * BLOCK as u64 + 777).unwrap();
    src.fallocate(sparse, FALLOC_KEEP_SIZE, 4 * BLOCK as u64, 3 * BLOCK as u64)
        .unwrap();
    src.link(sparse, dir_b, b"sparse-hardlink").unwrap();
    src.set_xattr(sparse, b"nex.embedding", &[0x5au8; 8192], 0)
        .unwrap();
    src.set_xattr(
        sparse,
        b"system.posix_acl_access",
        &[2, 0, 0, 0, 1, 0, 6, 0, 0xff, 0xff, 0xff, 0xff],
        0,
    )
    .unwrap();
    src.set_xattr(
        dir_a,
        b"system.posix_acl_default",
        &[2, 0, 0, 0, 1, 0, 7, 0, 0xff, 0xff, 0xff, 0xff],
        0,
    )
    .unwrap();

    // LZ4 compressed file.
    let comp = src.create(root, b"comp", 0o644).unwrap();
    src.set_compression(comp, true).unwrap();
    src.write_at(comp, 0, &vec![0x33u8; 64 * 1024]).unwrap();
    src.set_file_flags(comp, crate::engine::fs::INODE_APPEND, 0)
        .unwrap();

    // Short and long (> MAX_INLINE) symlinks.
    let _sym_short = src.symlink(root, b"sym-short", b"a/sparse").unwrap();
    let long_target = [b'x'; MAX_INLINE + 200];
    let _sym_long = src.symlink(dir_b, b"sym-long", &long_target).unwrap();

    // Special files: char, block, fifo, socket.
    let _chr = src.mknod(root, b"null", S_IFCHR | 0o666, 0x0103).unwrap();
    let _blk = src.mknod(root, b"sda", S_IFBLK | 0o660, 0x0800).unwrap();
    let _fifo = src.mknod(dir_a, b"pipe", S_IFIFO | 0o644, 0).unwrap();
    let _sock = src.mknod(dir_b, b"sock", S_IFSOCK | 0o755, 0).unwrap();

    src.set_now((1100, 50)).unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();

    // Full send S1 -> dst (with LZ4).
    let stream1 = send_to_vec(&mut src, s1, None, true);
    let d1 = receive_from_slice(&mut dst, &stream1, None).unwrap();
    assert_subvols_equal(&mut src, s1, &mut dst, d1, "S1 full");

    // Mutate origin for S2:
    // - RENAME_EXCHANGE between files and directories
    // - Directory hierarchy inversion: /a/b -> /b, /a -> /b/a !
    // - Punch hole & zero range & truncate shrink
    // - Rewrite comp with identical data (checksum dedup) + partial overwrite
    // - Xattr replace + delete
    src.set_now((1200, 123)).unwrap();
    let root = src.root().unwrap();
    let dir_a = src.lookup(root, b"a").unwrap();
    let dir_b = src.lookup(dir_a, b"b").unwrap();
    // Invert a/b into /b/a:
    src.rename(dir_a, b"b", root, b"b", 0).unwrap();
    src.rename(root, b"a", dir_b, b"a", 0).unwrap();
    // Swap small and comp via RENAME_EXCHANGE.
    src.rename(root, b"small", root, b"comp", RENAME_EXCHANGE)
        .unwrap();
    // Punch hole & zero range in sparse.
    let sparse = src.lookup(dir_a, b"sparse").unwrap();
    src.fallocate(
        sparse,
        FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
        10 * BLOCK as u64,
        2 * BLOCK as u64,
    )
    .unwrap();
    src.fallocate(
        sparse,
        FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
        0,
        BLOCK as u64 + 100,
    )
    .unwrap();
    src.set_xattr(sparse, b"nex.embedding", b"tiny-now", 0)
        .unwrap();
    src.remove_xattr(sparse, b"system.posix_acl_access")
        .unwrap();
    // Rewrite comp (now at "small") with identical bytes on first half, new bytes on tail.
    let comp_now = src.lookup(root, b"small").unwrap();
    src.write_at(comp_now, 0, &vec![0x33u8; 32 * 1024]).unwrap();
    src.write_at(comp_now, 60 * 1024, &[0x77u8; 8 * 1024])
        .unwrap();
    // Grow inline file (now at "comp") past MAX_INLINE into block extent.
    let small_now = src.lookup(root, b"comp").unwrap();
    src.write_at(small_now, 0, &[0x99u8; MAX_INLINE + 1000])
        .unwrap();
    // Unlink one hard link and delete special file.
    src.unlink(dir_b, b"sparse-hardlink").unwrap();
    src.unlink(root, b"null").unwrap();

    let s2 = src.snapshot(b"s2", true).unwrap();
    let stream2 = send_to_vec(&mut src, s2, Some(s1), false);
    let d2 = receive_from_slice(&mut dst, &stream2, None).unwrap();
    assert_subvols_equal(&mut src, s2, &mut dst, d2, "S2 incremental");

    // Remount dst and verify S1 and S2 are both intact and read-only.
    dst = Volume::mount(dst.into_dev(), false, (3000, 0)).unwrap();
    assert_subvols_equal(&mut src, s1, &mut dst, d1, "S1 after remount");
    assert_subvols_equal(&mut src, s2, &mut dst, d2, "S2 after remount");

    // Round-trip: clone d2 on dst, modify it, snapshot d3, and send d3 --parent d2
    // BACK to src (matching src's own S2 uuid + generation!).
    dst.select_subvol(d2).unwrap();
    let w_clone = dst.snapshot(b"work", false).unwrap();
    dst.select_subvol(w_clone).unwrap();
    dst.set_now((3100, 999)).unwrap();
    let droot = dst.root().unwrap();
    let back_f = dst.create(droot, b"from-backup", 0o600).unwrap();
    dst.write_at(back_f, 0, b"round-trip back to origin!")
        .unwrap();
    let d3 = dst.snapshot(b"s3-back", true).unwrap();
    let stream_back = send_to_vec(&mut dst, d3, Some(d2), true);
    let s3_on_src = receive_from_slice(&mut src, &stream_back, Some(b"from-dst")).unwrap();
    assert_subvols_equal(
        &mut dst,
        d3,
        &mut src,
        s3_on_src,
        "round-trip back to origin",
    );

    // Deleting a received subvolume removes its T_RECEIVED item and leaves fsck clean.
    dst.select_subvol(FIRST_SUBVOL).unwrap();
    dst.delete_subvol(d1).unwrap();
    assert!(
        dst.store
            .get(ROOT_TREE, &Key::new(d1, T_RECEIVED, 0))
            .unwrap()
            .is_none()
    );
    let r = dst.check();
    assert!(r.ok(), "dst fsck after delete_subvol: {:#?}", r.problems);
}

// ======================================================================
// 3. Format bits invariance, visibility & fsck/repair rules
// ======================================================================

#[test]
fn format_bits_unchanged_without_receive_and_fsck_rules() {
    let mut src =
        Volume::format_with(MemoryDisk::new(4096), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let f = src.create(root, b"hello", 0o644).unwrap();
    src.write_at(f, 0, b"world").unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();

    // Writable subvolume refused by send (both as snapshot and as parent).
    let mut sink = Vec::new();
    assert_eq!(
        src.send(FIRST_SUBVOL, None, &SendOptions::new(), &mut sink),
        Err(NxfsError::Invalid)
    );
    assert_eq!(
        src.send(s1, Some(FIRST_SUBVOL), &SendOptions::new(), &mut sink),
        Err(NxfsError::Invalid)
    );
    // create_inode_with_ino is refused outside a RECEIVING subvolume.
    src.store.begin().unwrap();
    let dummy_ino = InodeRecord {
        ino: 500,
        mode: S_IFREG | 0o644,
        uid: 0,
        gid: 0,
        nlink: 1,
        rdev: 0,
        flags: 0,
        size: 0,
        atime: (1, 0),
        mtime: (1, 0),
        ctime: (1, 0),
        crtime: (1, 0),
        project: 0,
    };
    assert_eq!(
        src.create_inode_with_ino(&dummy_ino),
        Err(NxfsError::Invalid)
    );
    src.store.abort();

    let full = send_to_vec(&mut src, s1, None, false);
    let src_dev = src.unmount().unwrap();
    let mut src = Volume::mount(src_dev, false, (1500, 0)).unwrap();

    // Incremental receive on a fresh volume without parent fails with NotFound.
    let s2 = src.snapshot(b"s2", true).unwrap();
    let inc = send_to_vec(&mut src, s2, Some(s1), false);
    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    assert_eq!(
        receive_from_slice(&mut dst, &inc, None),
        Err(NxfsError::NotFound)
    );

    // Truncated stream after HEADER+SUBVOL+INODE leaves a RECEIVING subvolume:
    // hidden from list_subvols, refused by select/default/send, fsck reports
    // "incomplete receive" in pending (not corruption).
    let spans = record_spans(&full);
    assert!(spans.len() >= 4);
    let cut = spans[3].0; // after HEADER, SUBVOL, first INODE
    assert_eq!(
        receive_from_slice(&mut dst, &full[..cut], None),
        Err(NxfsError::Corrupted)
    );
    assert!(dst.list_subvols().unwrap().iter().all(|s| s.name != b"s1"));
    let recv_id = dst
        .subvol_entries()
        .unwrap()
        .into_iter()
        .find_map(|(id, flags)| (flags & SUBVOL_RECEIVING != 0).then_some(id))
        .expect("expected a RECEIVING subvolume");
    assert_eq!(dst.select_subvol(recv_id), Err(NxfsError::NotFound));
    assert_eq!(dst.set_default_subvol(recv_id), Err(NxfsError::NotFound));
    assert_eq!(dst.root_in(recv_id), Err(NxfsError::Stale));
    let mut tmp = Vec::new();
    assert_eq!(
        dst.send(recv_id, None, &SendOptions::new(), &mut tmp),
        Err(NxfsError::Invalid)
    );
    let rep = dst.check();
    assert!(
        rep.ok(),
        "fsck must be clean on incomplete receive: {:#?}",
        rep.problems
    );
    assert!(
        rep.pending.iter().any(|p| p.contains("incomplete receive")),
        "expected incomplete receive in pending: {:#?}",
        rep.pending
    );

    // Repair removes the incomplete receive cleanly.
    let log = dst.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "after repair: {:#?}", log.after.problems);
    assert!(
        log.actions.iter().any(|a| a.contains("incomplete receive")),
        "repair actions: {:#?}",
        log.actions
    );
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .all(|&(id, _)| id != recv_id)
    );

    // Now do a real receive and test fsck negative cases on T_RECEIVED.
    let d1 = receive_from_slice(&mut dst, &full, None).unwrap();
    assert!(dst.check().ok());

    // Negative fsck check 1: T_RECEIVED for a missing subvolume.
    dst.store.begin().unwrap();
    let bad_rec = ReceivedItem {
        uuid: [0x99; 16],
        generation: 7,
    }
    .encode();
    dst.store
        .insert(ROOT_TREE, Key::new(9999, T_RECEIVED, 0), &bad_rec)
        .unwrap();
    dst.store.commit((2500, 0)).unwrap();
    let r = dst.check();
    assert!(
        r.problems.iter().any(|p| p.contains("missing subvolume")),
        "{:#?}",
        r.problems
    );
    // Clean it up and test negative check 2: RECEIVING | READ_ONLY combined.
    dst.store.begin().unwrap();
    dst.store
        .delete(ROOT_TREE, &Key::new(9999, T_RECEIVED, 0))
        .unwrap();
    dst.edit_subvol(d1, |sv| sv.flags = SUBVOL_READ_ONLY | SUBVOL_RECEIVING)
        .unwrap();
    dst.store.commit((2501, 0)).unwrap();
    assert!(!dst.check().ok());
}

// ======================================================================
// 4. Incremental stream size proportional to changes
// ======================================================================

#[test]
fn incremental_stream_size_proportional_to_changes() {
    let mut src =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let mut files = Vec::new();
    for i in 0..120usize {
        let name = format!("f{i:03}");
        let r = src.create(root, name.as_bytes(), 0o644).unwrap();
        let data = [(i as u8).wrapping_add(1); 8192];
        src.write_at(r, 0, &data).unwrap();
        files.push(r);
    }
    let s1 = src.snapshot(b"s1", true).unwrap();
    let full = send_to_vec(&mut src, s1, None, false);
    assert!(full.len() > 120 * 8192);

    // Modify only 3 files (4 KiB each = 12 KiB).
    for (k, &f) in files.iter().take(3).enumerate() {
        src.write_at(f, 0, &[0xf0u8 + k as u8; 4096]).unwrap();
    }
    let s2 = src.snapshot(b"s2", true).unwrap();
    let inc = send_to_vec(&mut src, s2, Some(s1), false);
    assert!(
        inc.len() < full.len() / 20 && inc.len() < 32 * 1024,
        "incremental size {} not proportional to 12 KiB change (full {})",
        inc.len(),
        full.len()
    );

    // Identical snapshot produces only HEADER + SUBVOL + END.
    let s3 = src.snapshot(b"s3", true).unwrap();
    let empty_inc = send_to_vec(&mut src, s3, Some(s2), false);
    assert!(
        empty_inc.len() < 512,
        "empty incremental too large: {} bytes",
        empty_inc.len()
    );

    // Rewrite a 32 KiB file with identical bytes (CoW new blocks, same content):
    // checksum+content dedup must avoid sending the 32 KiB payload.
    let big = src.create(root, b"same-rewrite", 0o644).unwrap();
    let payload: Vec<u8> = (0..32 * 1024).map(|i| ((i * 31) & 0xff) as u8).collect();
    src.write_at(big, 0, &payload).unwrap();
    let s4 = src.snapshot(b"s4", true).unwrap();
    src.write_at(big, 0, &payload).unwrap();
    let s5 = src.snapshot(b"s5", true).unwrap();
    let dedup_inc = send_to_vec(&mut src, s5, Some(s4), false);
    assert!(
        dedup_inc.len() < 2048,
        "rewritten-same-data stream should skip data, got {} bytes",
        dedup_inc.len()
    );
}

// ======================================================================
// 5. Seeded model test across snapshot chains S1..S6
// ======================================================================

fn run_model_chain(seed: u64, snapshots: usize, ops_per_snap: usize) {
    let mut rng = Rng(seed | 1);
    let incompat = match seed % 3 {
        0 => 0,
        1 => WITH_INLINE,
        _ => WITH_LZ4 | WITH_INLINE,
    };
    let mut src = Volume::format_features(
        MemoryDisk::new(8192),
        SRC_UUID,
        SRC_HKEY,
        (10_000, 0),
        1024,
        incompat,
    )
    .unwrap();
    let mut dst =
        Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (20_000, 0), 1024).unwrap();

    let mut dirs: Vec<u64> = vec![ROOT_INO];
    let mut files: Vec<u64> = Vec::new();
    let mut specials: Vec<u64> = Vec::new();
    let mut names_in: BTreeMap<u64, Vec<(Vec<u8>, u64, bool)>> = BTreeMap::new();
    names_in.insert(ROOT_INO, Vec::new());

    let xnames: [&[u8]; 5] = [
        b"user.a",
        b"nex.emb",
        b"nex.meta",
        b"system.posix_acl_access",
        b"trusted.k",
    ];
    let mut tick = 10_001u64;
    let mut prev_src_snap: Option<u64> = None;
    let mut received_pairs: Vec<(u64, u64)> = Vec::new();

    for snap_idx in 0..snapshots {
        for step in 0..ops_per_snap {
            tick += 1;
            src.set_now((tick, (rng.next() % 1_000_000_000) as u32))
                .unwrap();
            src.set_creator(
                (rng.next() % 5) as u32 * 1000,
                (rng.next() % 5) as u32 * 100,
            );
            let op = rng.below(18);
            let name = format!("n{snap_idx}_{step}_{:x}", rng.next() & 0xffff).into_bytes();
            let dir = dirs[rng.below(dirs.len() as u64) as usize];
            let dir_ref = src.inode_ref(dir).unwrap();

            match op {
                0 | 1 => {
                    // Create regular file.
                    if let Ok(r) = src.create(dir_ref, &name, 0o600 | (rng.next() as u32 & 0o7777))
                    {
                        if incompat & WITH_LZ4 != 0 && rng.below(3) == 0 {
                            let _ = src.set_compression(r, true);
                        }
                        files.push(r.ino);
                        names_in.entry(dir).or_default().push((name, r.ino, false));
                    }
                }
                2 if dirs.len() < 10 => {
                    // Mkdir.
                    if let Ok(r) = src.mkdir(dir_ref, &name, 0o700 | (rng.next() as u32 & 0o777)) {
                        dirs.push(r.ino);
                        names_in.insert(r.ino, Vec::new());
                        names_in.entry(dir).or_default().push((name, r.ino, true));
                    }
                }
                3 => {
                    // Symlink (short or long).
                    let target = if rng.below(4) == 0 {
                        vec![b't'; MAX_INLINE + 100]
                    } else {
                        b"rel/target".to_vec()
                    };
                    if let Ok(r) = src.symlink(dir_ref, &name, &target) {
                        specials.push(r.ino);
                        names_in.entry(dir).or_default().push((name, r.ino, false));
                    }
                }
                4 => {
                    // Special file (chr, blk, fifo, sock).
                    let (mode, rdev) = match rng.below(4) {
                        0 => (S_IFCHR | 0o660, rng.next() & 0xffff),
                        1 => (S_IFBLK | 0o660, rng.next() & 0xffff),
                        2 => (S_IFIFO | 0o644, 0),
                        _ => (S_IFSOCK | 0o755, 0),
                    };
                    if let Ok(r) = src.mknod(dir_ref, &name, mode, rdev) {
                        specials.push(r.ino);
                        names_in.entry(dir).or_default().push((name, r.ino, false));
                    }
                }
                5 if !files.is_empty() => {
                    // Hard link.
                    let ino = files[rng.below(files.len() as u64) as usize];
                    if let Ok(r) = src.inode_ref(ino)
                        && src.link(r, dir_ref, &name).is_ok()
                    {
                        names_in.entry(dir).or_default().push((name, ino, false));
                    }
                }
                6..=8 if !files.is_empty() => {
                    // Sparse or contiguous write.
                    let ino = files[rng.below(files.len() as u64) as usize];
                    if let Ok(r) = src.inode_ref(ino) {
                        let off = rng.below(8) * 2048 + rng.below(500);
                        let len = 1 + rng.below(6000) as usize;
                        let byte = (rng.next() & 0xff) as u8;
                        let _ = src.write_at(r, off, &vec![byte; len]);
                    }
                }
                9 if !files.is_empty() => {
                    // Truncate up or down.
                    let ino = files[rng.below(files.len() as u64) as usize];
                    if let Ok(r) = src.inode_ref(ino) {
                        let sz = rng.below(32 * 1024);
                        let _ = src.truncate(r, sz);
                    }
                }
                10 if !files.is_empty() => {
                    // Punch hole or zero range or prealloc.
                    let ino = files[rng.below(files.len() as u64) as usize];
                    if let Ok(r) = src.inode_ref(ino) {
                        let off = rng.below(6) * 4096 + rng.below(200);
                        let len = 1 + rng.below(8192);
                        let mode = match rng.below(3) {
                            0 => FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE,
                            1 => FALLOC_ZERO_RANGE | FALLOC_KEEP_SIZE,
                            _ => FALLOC_KEEP_SIZE,
                        };
                        let _ = src.fallocate(r, mode, off, len);
                    }
                }
                11 | 12 => {
                    // Xattr set or remove on any live inode.
                    let mut all: Vec<u64> = dirs.clone();
                    all.extend_from_slice(&files);
                    all.extend_from_slice(&specials);
                    let ino = all[rng.below(all.len() as u64) as usize];
                    if let Ok(r) = src.inode_ref(ino) {
                        let xn = xnames[rng.below(xnames.len() as u64) as usize];
                        if op == 11 {
                            let len = if rng.below(5) == 0 {
                                4500
                            } else {
                                rng.below(40) as usize
                            };
                            let val = vec![(rng.next() & 0xff) as u8; len];
                            let _ = src.set_xattr(r, xn, &val, 0);
                        } else {
                            let _ = src.remove_xattr(r, xn);
                        }
                    }
                }
                13 => {
                    // Rename or RENAME_EXCHANGE between two entries.
                    let all_ents: Vec<(u64, Vec<u8>, bool)> = names_in
                        .iter()
                        .flat_map(|(&d, list)| {
                            list.iter().map(move |(n, _, is_d)| (d, n.clone(), *is_d))
                        })
                        .collect();
                    if all_ents.len() >= 2 {
                        let (sd, sn, _) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                        let (dd, dn, _) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                        let sd_ref = src.inode_ref(*sd).unwrap();
                        let dd_ref = src.inode_ref(*dd).unwrap();
                        let flags = if rng.below(2) == 0 {
                            RENAME_EXCHANGE
                        } else {
                            0
                        };
                        if src.rename(sd_ref, sn, dd_ref, dn, flags).is_ok() {
                            rebuild_tracking(
                                &mut src,
                                &mut dirs,
                                &mut files,
                                &mut specials,
                                &mut names_in,
                            );
                        }
                    } else if let Some((sd, sn, _)) = all_ents.first() {
                        let sd_ref = src.inode_ref(*sd).unwrap();
                        if src.rename(sd_ref, sn, dir_ref, &name, 0).is_ok() {
                            rebuild_tracking(
                                &mut src,
                                &mut dirs,
                                &mut files,
                                &mut specials,
                                &mut names_in,
                            );
                        }
                    }
                }
                14 => {
                    // Unlink or rmdir.
                    let all_ents: Vec<(u64, Vec<u8>, bool)> = names_in
                        .iter()
                        .flat_map(|(&d, list)| {
                            list.iter().map(move |(n, _, is_d)| (d, n.clone(), *is_d))
                        })
                        .collect();
                    if !all_ents.is_empty() {
                        let (d, n, is_d) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                        let d_ref = src.inode_ref(*d).unwrap();
                        let ok = if *is_d {
                            src.rmdir(d_ref, n).is_ok()
                        } else {
                            src.unlink(d_ref, n).is_ok()
                        };
                        if ok {
                            rebuild_tracking(
                                &mut src,
                                &mut dirs,
                                &mut files,
                                &mut specials,
                                &mut names_in,
                            );
                        }
                    }
                }
                15 => {
                    // Explicit setattr (mode, uid, gid, atime, mtime).
                    let mut all: Vec<u64> = dirs.clone();
                    all.extend_from_slice(&files);
                    let ino = all[rng.below(all.len() as u64) as usize];
                    if let Ok(r) = src.inode_ref(ino) {
                        let _ = src.setattr(
                            r,
                            Some((rng.next() as u32) & 0o7777),
                            Some((rng.next() % 10) as u32),
                            Some((rng.next() % 10) as u32),
                            Some((rng.below(50_000), (rng.next() % 1_000_000_000) as u32)),
                            Some((rng.below(50_000), (rng.next() % 1_000_000_000) as u32)),
                        );
                    }
                }
                _ => {
                    // Cross-dir rename to a fresh name.
                    let all_ents: Vec<(u64, Vec<u8>, bool)> = names_in
                        .iter()
                        .flat_map(|(&d, list)| {
                            list.iter().map(move |(n, _, is_d)| (d, n.clone(), *is_d))
                        })
                        .collect();
                    if !all_ents.is_empty() {
                        let (sd, sn, _) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                        let sd_ref = src.inode_ref(*sd).unwrap();
                        if src.rename(sd_ref, sn, dir_ref, &name, 0).is_ok() {
                            rebuild_tracking(
                                &mut src,
                                &mut dirs,
                                &mut files,
                                &mut specials,
                                &mut names_in,
                            );
                        }
                    }
                }
            }
        }

        let snap_name = format!("snap-{snap_idx}");
        let s_id = src.snapshot(snap_name.as_bytes(), true).unwrap();
        let lz4 = (snap_idx as u64 ^ seed) & 1 == 0;
        let stream = send_to_vec(&mut src, s_id, prev_src_snap, lz4);
        let d_id = receive_from_slice(&mut dst, &stream, None).unwrap();
        received_pairs.push((s_id, d_id));
        assert_subvols_equal(
            &mut src,
            s_id,
            &mut dst,
            d_id,
            &format!("seed={seed:#x} snap={snap_idx} lz4={lz4}"),
        );
        prev_src_snap = Some(s_id);

        if snap_idx % 2 == 1 {
            dst = Volume::mount(dst.into_dev(), false, (25_000 + snap_idx as u64, 0)).unwrap();
        }
    }

    // Re-check every snapshot in the chain on the final remounted destination.
    dst = Volume::mount(dst.into_dev(), false, (30_000, 0)).unwrap();
    for (idx, &(s_id, d_id)) in received_pairs.iter().enumerate() {
        assert_subvols_equal(
            &mut src,
            s_id,
            &mut dst,
            d_id,
            &format!("seed={seed:#x} final recheck snap={idx}"),
        );
    }
}

/// Children by directory inode: (name, child inode, is a directory).
type NamesIn = BTreeMap<u64, Vec<(Vec<u8>, u64, bool)>>;

fn rebuild_tracking<D: BlockDevice>(
    v: &mut Volume<D>,
    dirs: &mut Vec<u64>,
    files: &mut Vec<u64>,
    specials: &mut Vec<u64>,
    names_in: &mut NamesIn,
) {
    dirs.clear();
    files.clear();
    specials.clear();
    names_in.clear();
    dirs.push(ROOT_INO);
    let mut seen_files = alloc::collections::BTreeSet::new();
    let mut seen_spec = alloc::collections::BTreeSet::new();
    let mut i = 0;
    while i < dirs.len() {
        let d = dirs[i];
        i += 1;
        let r = v.inode_ref(d).unwrap();
        let mut ents = Vec::new();
        let mut cookie = 0;
        loop {
            let batch = v.readdir(r, cookie, 64).unwrap();
            let Some(last) = batch.last() else { break };
            cookie = last.next;
            for e in batch {
                let cr = v.inode_ref(e.ino).unwrap();
                let item: InodeItem = v.getattr(cr).unwrap();
                let is_dir = item.is_dir();
                ents.push((e.name, e.ino, is_dir));
                if is_dir {
                    dirs.push(e.ino);
                } else if item.mode & S_IFMT == S_IFREG {
                    if seen_files.insert(e.ino) {
                        files.push(e.ino);
                    }
                } else if seen_spec.insert(e.ino) {
                    specials.push(e.ino);
                }
            }
        }
        names_in.insert(d, ents);
    }
}

#[test]
fn seeded_model_chain_send_receive() {
    for seed in 1..=100u64 {
        run_model_chain(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), 5, 35);
    }
}

#[test]
#[ignore = "long multi-thousand-seed send/receive model run"]
fn seeded_model_chain_send_receive_long() {
    for seed in 1..=1000u64 {
        run_model_chain(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), 5, 40);
    }
}

// ======================================================================
// 6. Systematic stream corruption test
// ======================================================================

fn assert_corrupt_fails_cleanly(dst: &mut Volume<MemoryDisk>, bad: &[u8], label: &str) {
    let before_subvols = dst.list_subvols().unwrap();
    let res = receive_from_slice(dst, bad, Some(b"corrupt-try"));
    assert!(
        res.is_err(),
        "{label}: corrupt stream unexpectedly succeeded"
    );
    assert_eq!(
        dst.list_subvols().unwrap(),
        before_subvols,
        "{label}: visible subvols changed on failed receive"
    );
    let rep = dst.check();
    assert!(rep.ok(), "{label}: fsck failed: {:#?}", rep.problems);
}

#[test]
fn stream_corruption_fails_cleanly_with_fsck_clean() {
    let mut src =
        Volume::format_with(MemoryDisk::new(4096), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let d = src.mkdir(root, b"dir", 0o755).unwrap();
    let f1 = src.create(d, b"f1", 0o644).unwrap();
    src.write_at(f1, 0, &[0xabu8; 10_000]).unwrap();
    src.set_xattr(f1, b"nex.k", b"v1", 0).unwrap();
    let f2 = src.create(root, b"f2", 0o644).unwrap();
    src.write_at(f2, 0, b"to-delete").unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();

    // Mutate for S2 so incremental has INODE, UNLINK, LINK, WRITE, HOLE, XATTR_SET, DELETE, END.
    src.unlink(root, b"f2").unwrap();
    src.write_at(f1, 0, &[0xcdu8; 4096]).unwrap();
    src.fallocate(f1, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 4096, 4096)
        .unwrap();
    src.set_xattr(f1, b"nex.k", b"v2", 0).unwrap();
    let f3 = src.create(root, b"f3", 0o644).unwrap();
    src.write_at(f3, 0, b"new-file").unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();

    let full_stream = send_to_vec(&mut src, s1, None, true);
    let inc_stream = send_to_vec(&mut src, s2, Some(s1), false);

    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();

    // Test every corruption class on the full stream, then receive S1 cleanly,
    // then test every corruption class on the incremental stream, then receive S2 cleanly.
    for (phase, good_stream, snap_id) in [("full", &full_stream, s1), ("inc", &inc_stream, s2)] {
        let spans = record_spans(good_stream);
        assert!(spans.len() >= 5, "{phase}: too few records");

        // 1. Truncate at every record boundary and mid-record points.
        for (i, &(off, len)) in spans.iter().enumerate() {
            for cut in [off, off + 3, off + RECORD_HEADER_LEN, off + len - 1] {
                if cut < good_stream.len() {
                    assert_corrupt_fails_cleanly(
                        &mut dst,
                        &good_stream[..cut],
                        &format!("{phase} trunc rec {i} at {cut}"),
                    );
                }
            }
        }

        // 2. Flip a bit in every record (header, payload if any, CRC).
        for (i, &(off, len)) in spans.iter().enumerate() {
            let mut positions = vec![off, off + 2, off + 4, off + len - 1];
            if len > RECORD_HEADER_LEN + RECORD_CRC_LEN {
                positions.push(off + RECORD_HEADER_LEN);
                positions.push(off + len - RECORD_CRC_LEN - 1);
            }
            for pos in positions {
                let mut mutated = good_stream.clone();
                mutated[pos] ^= 0x01;
                assert_corrupt_fails_cleanly(
                    &mut dst,
                    &mutated,
                    &format!("{phase} bitflip rec {i} byte {pos}"),
                );
            }
        }

        // 3. Drop every individual record.
        for (i, &(off, len)) in spans.iter().enumerate() {
            let mut dropped = Vec::with_capacity(good_stream.len() - len);
            dropped.extend_from_slice(&good_stream[..off]);
            dropped.extend_from_slice(&good_stream[off + len..]);
            assert_corrupt_fails_cleanly(&mut dst, &dropped, &format!("{phase} drop rec {i}"));
        }

        // 4. Duplicate every individual record.
        for (i, &(off, len)) in spans.iter().enumerate() {
            let mut duped = Vec::with_capacity(good_stream.len() + len);
            duped.extend_from_slice(&good_stream[..off + len]);
            duped.extend_from_slice(&good_stream[off..off + len]);
            duped.extend_from_slice(&good_stream[off + len..]);
            assert_corrupt_fails_cleanly(&mut dst, &duped, &format!("{phase} dup rec {i}"));
        }

        // 5. Reorder (swap) every adjacent pair of records.
        for i in 0..spans.len() - 1 {
            let (o1, l1) = spans[i];
            let (o2, l2) = spans[i + 1];
            let mut swapped = Vec::with_capacity(good_stream.len());
            swapped.extend_from_slice(&good_stream[..o1]);
            swapped.extend_from_slice(&good_stream[o2..o2 + l2]);
            swapped.extend_from_slice(&good_stream[o1..o1 + l1]);
            swapped.extend_from_slice(&good_stream[o2 + l2..]);
            assert_corrupt_fails_cleanly(
                &mut dst,
                &swapped,
                &format!("{phase} swap rec {i}/{next}", next = i + 1),
            );
        }

        // 6. Craft a stream with valid per-record CRCs AND valid END chained CRC
        //    but an invalid HEADER payload (bad magic) to verify payload-level validation.
        let mut bad_hdr = Vec::new();
        {
            let mut w = StreamWriter::new(&mut bad_hdr, false);
            w.write_raw(REC_HEADER, 0, &[0x55u8; 104], &[]).unwrap();
            w.finish().unwrap();
        }
        assert_corrupt_fails_cleanly(&mut dst, &bad_hdr, &format!("{phase} bad magic hdr"));

        // Finally, receive the valid stream: must remove any stale RECEIVING
        // subvolume from the failed attempts above and match the sender exactly!
        let recv_id = receive_from_slice(&mut dst, good_stream, None).unwrap();
        assert_subvols_equal(
            &mut src,
            snap_id,
            &mut dst,
            recv_id,
            &format!("{phase} recovery"),
        );
    }
}

// ======================================================================
// 7. Review round 2 regression tests
// ======================================================================

#[test]
fn lineage_mismatch_delete_and_recreate_end_to_end() {
    let mut src =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();

    // W (default subvol): create file "slot" (ino X) with data & xattrs, and
    // dir "dslot" (ino Y) containing child "c". Snapshot S2.
    let root = src.root().unwrap();
    let x_file = src.create(root, b"slot", 0o644).unwrap();
    src.write_at(x_file, 0, b"from-W").unwrap();
    src.set_xattr(x_file, b"user.same", b"yes", 0).unwrap();
    src.set_xattr(x_file, b"user.k", b"v1", 0).unwrap();
    let y_dir = src.mkdir(root, b"dslot", 0o755).unwrap();
    let y_child = src.create(y_dir, b"c", 0o600).unwrap();
    src.write_at(y_child, 0, b"child-in-y").unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();

    // W2 (writable clone of S1): mkdir "slot" (reuses ino X as S_IFDIR with a
    // different generation!) and create file "dslot" (reuses ino Y as S_IFREG).
    src.select_subvol(s1).unwrap();
    let w2 = src.snapshot(b"w2", false).unwrap();
    src.select_subvol(w2).unwrap();
    src.set_now((1100, 0)).unwrap();
    let r2 = src.root().unwrap();
    let x_dir = src.mkdir(r2, b"slot", 0o750).unwrap();
    assert_eq!(x_dir.ino, x_file.ino);
    assert_ne!(x_dir.generation, x_file.generation);
    let y_file = src.create(r2, b"dslot", 0o640).unwrap();
    assert_eq!(y_file.ino, y_dir.ino);
    assert_ne!(y_file.generation, y_dir.generation);
    src.write_at(y_file, 0, b"from-W2").unwrap();
    src.set_xattr(y_file, b"user.k", b"v2", 0).unwrap();
    let inner = src.create(x_dir, b"inside", 0o644).unwrap();
    src.write_at(inner, 0, b"inside-new-dir").unwrap();
    let s3 = src.snapshot(b"s3", true).unwrap();

    // W3 (writable clone of S1): create regular file "slot" at the exact same
    // parent/name/index as X in S2 (same type, different generation!) and give
    // it a byte-identical xattr item `user.same = "yes"`.
    src.select_subvol(s1).unwrap();
    let w3 = src.snapshot(b"w3", false).unwrap();
    src.select_subvol(w3).unwrap();
    src.set_now((1200, 0)).unwrap();
    let r3 = src.root().unwrap();
    let x_file3 = src.create(r3, b"slot", 0o644).unwrap();
    assert_eq!(x_file3.ino, x_file.ino);
    assert_ne!(x_file3.generation, x_file.generation);
    src.write_at(x_file3, 0, b"from-W3").unwrap();
    src.set_xattr(x_file3, b"user.same", b"yes", 0).unwrap();
    let s4 = src.snapshot(b"s4", true).unwrap();

    let full_s2 = send_to_vec(&mut src, s2, None, false);
    let inc_s3 = send_to_vec(&mut src, s3, Some(s2), false);
    let inc_s4 = send_to_vec(&mut src, s4, Some(s2), false);

    // Verify §6 order: DELETE for reused inodes precedes their new INODE record.
    let mut slice = inc_s3.as_slice();
    let mut reader = StreamReader::new(&mut slice);
    let mut del_pos = BTreeMap::new();
    let mut create_pos = BTreeMap::new();
    let mut idx = 0usize;
    while let Some(rec) = reader.next_record().unwrap() {
        match rec {
            Record::Delete { ino } => {
                del_pos.insert(ino, idx);
            }
            Record::Inode(irec) if !create_pos.contains_key(&irec.ino) => {
                create_pos.insert(irec.ino, idx);
            }
            Record::End(_) => break,
            _ => {}
        }
        idx += 1;
    }
    for reused in [x_file.ino, y_dir.ino] {
        let d = del_pos
            .get(&reused)
            .expect("expected DELETE for reused ino");
        let c = create_pos
            .get(&reused)
            .expect("expected INODE create for reused ino");
        assert!(d < c, "DELETE ({d}) must precede INODE ({c}) for {reused}");
    }

    let mut dst1 =
        Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    receive_from_slice(&mut dst1, &full_s2, None).unwrap();
    let d3 = receive_from_slice(&mut dst1, &inc_s3, None).unwrap();
    assert_subvols_equal(&mut src, s3, &mut dst1, d3, "S3 lineage type swap");

    let mut dst2 =
        Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    receive_from_slice(&mut dst2, &full_s2, None).unwrap();
    let d4 = receive_from_slice(&mut dst2, &inc_s4, None).unwrap();
    assert_subvols_equal(
        &mut src,
        s4,
        &mut dst2,
        d4,
        "S4 lineage same-type different-gen",
    );
}

#[test]
fn bounded_receiver_state_large_stream_and_sender_batching() {
    const TOTAL_INODES: u64 = 50_000;
    const DIR_INO: u64 = ROOT_INO + 1; // 257
    const DIR_ENTRIES: u64 = 20_000;
    const NUM_SYMLINKS: u64 = 500;
    const NUM_INVERTED_PAIRS: u64 = 500;
    const SYM_START: u64 = DIR_INO + 1 + DIR_ENTRIES;
    const INV_START: u64 = SYM_START + NUM_SYMLINKS;
    const ROOT_FILES_START: u64 = INV_START + 2 * NUM_INVERTED_PAIRS;
    let next_ino = ROOT_INO + 1 + TOTAL_INODES; // 50_257
    let root_files = next_ino - ROOT_FILES_START;
    let sym_target = b"target-path";

    let base_inode = |ino: u64, mode: u32, nlink: u32, size: u64| InodeRecord {
        ino,
        mode,
        uid: 0,
        gid: 0,
        nlink,
        rdev: 0,
        flags: 0,
        size,
        atime: (1000, 0),
        mtime: (1000, 0),
        ctime: (1000, 0),
        crtime: (1000, 0),
        project: 0,
    };

    let mut stream = Vec::new();
    {
        let mut w = StreamWriter::new(&mut stream, false);
        w.write_record(&Record::Header(HeaderRecord {
            volume_uuid: SRC_UUID,
            snapshot_uuid: [0x5a; 16],
            snapshot_generation: 7,
            parent_uuid: [0; 16],
            parent_generation: 0,
            engine_version: String::from("1.0.0-alpha"),
        }))
        .unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"big50k".to_vec(),
            next_ino,
            created: (1000, 0),
        }))
        .unwrap();
        // Phase 3: create DIR_INO, 20,000 regular files for DIR_INO, 500
        // symlinks, 500 inverted directory pairs (child < parent), and the
        // remaining regular files under ROOT_INO.
        w.write_record(&Record::Inode(base_inode(DIR_INO, S_IFDIR | 0o755, 2, 0)))
            .unwrap();
        for ino in (DIR_INO + 1)..SYM_START {
            w.write_record(&Record::Inode(base_inode(ino, S_IFREG | 0o644, 1, 0)))
                .unwrap();
        }
        for ino in SYM_START..INV_START {
            w.write_record(&Record::Inode(base_inode(
                ino,
                S_IFLNK | 0o777,
                1,
                sym_target.len() as u64,
            )))
            .unwrap();
        }
        for i in 0..NUM_INVERTED_PAIRS {
            let child_ino = INV_START + 2 * i;
            let parent_ino = child_ino + 1;
            w.write_record(&Record::Inode(base_inode(child_ino, S_IFDIR | 0o755, 2, 0)))
                .unwrap();
            w.write_record(&Record::Inode(base_inode(
                parent_ino,
                S_IFDIR | 0o755,
                3,
                0,
            )))
            .unwrap();
        }
        for ino in ROOT_FILES_START..next_ino {
            w.write_record(&Record::Inode(base_inode(ino, S_IFREG | 0o644, 1, 0)))
                .unwrap();
        }
        // Phase 4: link DIR_INO, its 20,000 entries, the 500 symlinks, the 500
        // inverted directory pairs (linking child under detached parent BEFORE
        // linking parent under ROOT_INO), and the remaining root files.
        w.write_record(&Record::Link {
            dir_ino: ROOT_INO,
            target_ino: DIR_INO,
            name: b"d".to_vec(),
        })
        .unwrap();
        for i in 0..DIR_ENTRIES {
            w.write_record(&Record::Link {
                dir_ino: DIR_INO,
                target_ino: DIR_INO + 1 + i,
                name: format!("f{i}").into_bytes(),
            })
            .unwrap();
        }
        for i in 0..NUM_SYMLINKS {
            w.write_record(&Record::Link {
                dir_ino: ROOT_INO,
                target_ino: SYM_START + i,
                name: format!("s{i}").into_bytes(),
            })
            .unwrap();
        }
        for i in 0..NUM_INVERTED_PAIRS {
            let child_ino = INV_START + 2 * i;
            let parent_ino = child_ino + 1;
            // Child linked under higher-numbered parent while parent is still
            // detached (would grow an `unresolved_dirs` set to 500).
            w.write_record(&Record::Link {
                dir_ino: parent_ino,
                target_ino: child_ino,
                name: b"sub".to_vec(),
            })
            .unwrap();
            w.write_record(&Record::Link {
                dir_ino: ROOT_INO,
                target_ino: parent_ino,
                name: format!("p{i}").into_bytes(),
            })
            .unwrap();
        }
        for i in 0..root_files {
            w.write_record(&Record::Link {
                dir_ino: ROOT_INO,
                target_ino: ROOT_FILES_START + i,
                name: format!("r{i}").into_bytes(),
            })
            .unwrap();
        }
        // Phase 5: symlink targets (emitted after all 500 symlinks were
        // created, which would grow a `created_symlinks` set to 500).
        for ino in SYM_START..INV_START {
            w.write_record(&Record::Symlink {
                ino,
                target: sym_target.to_vec(),
            })
            .unwrap();
        }
        // Phase 6: final INODE records carrying FLAG_FINAL.
        w.write_inode_final(&base_inode(
            ROOT_INO,
            S_IFDIR | 0o755,
            2 + 1 + NUM_INVERTED_PAIRS as u32,
            0,
        ))
        .unwrap();
        w.write_inode_final(&base_inode(DIR_INO, S_IFDIR | 0o755, 2, 0))
            .unwrap();
        for ino in (DIR_INO + 1)..SYM_START {
            w.write_inode_final(&base_inode(ino, S_IFREG | 0o644, 1, 0))
                .unwrap();
        }
        for ino in SYM_START..INV_START {
            w.write_inode_final(&base_inode(
                ino,
                S_IFLNK | 0o777,
                1,
                sym_target.len() as u64,
            ))
            .unwrap();
        }
        for i in 0..NUM_INVERTED_PAIRS {
            let child_ino = INV_START + 2 * i;
            let parent_ino = child_ino + 1;
            w.write_inode_final(&base_inode(child_ino, S_IFDIR | 0o755, 2, 0))
                .unwrap();
            w.write_inode_final(&base_inode(parent_ino, S_IFDIR | 0o755, 3, 0))
                .unwrap();
        }
        for ino in ROOT_FILES_START..next_ino {
            w.write_inode_final(&base_inode(ino, S_IFREG | 0o644, 1, 0))
                .unwrap();
        }
        w.finish().unwrap();
    }

    let mut dst = Volume::format_with(
        MemoryDisk::new(32_768),
        DST_UUID,
        DST_HKEY,
        (2000, 0),
        16_384,
    )
    .unwrap();
    let d1 = receive_from_slice(&mut dst, &stream, None).unwrap();
    dst.select_subvol(d1).unwrap();
    assert_eq!(
        dst.getattr_ino(ROOT_INO).unwrap().nlink,
        2 + 1 + NUM_INVERTED_PAIRS as u32
    );
    assert_eq!(dst.getattr_ino(DIR_INO).unwrap().nlink, 2);
    assert_eq!(dst.getattr_ino(DIR_INO + 1).unwrap().nlink, 1);
    let sym_ref = dst.inode_ref(SYM_START).unwrap();
    assert_eq!(dst.readlink(sym_ref).unwrap(), sym_target);
    assert_eq!(dst.getattr_ino(INV_START).unwrap().nlink, 2);
    assert_eq!(dst.getattr_ino(INV_START + 1).unwrap().nlink, 3);
    assert_eq!(dst.getattr_ino(next_ino - 1).unwrap().nlink, 1);
    let rep = dst.check();
    assert!(rep.ok(), "50k receive fsck failed: {:#?}", rep.problems);

    // Also exercise a real send stream with > 256 changed files (sender Phase 5
    // batching), 150 symlinks, and 150 inverted-inode directory triples
    // (create a, b, c then `mv a b/` and `mv b c/`, so `a < b < c` and Phase 4
    // emits `LINK(b, a)` before `LINK(c, b)`).
    let mut src =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let mut files = Vec::new();
    for i in 0..320u32 {
        let f = src
            .create(root, format!("b{i:03}").as_bytes(), 0o644)
            .unwrap();
        src.write_at(f, 0, &[i as u8; 16]).unwrap();
        files.push(f);
    }
    for i in 0..150u32 {
        src.symlink(root, format!("sym{i:03}").as_bytes(), b"b000")
            .unwrap();
    }
    for i in 0..150u32 {
        let a = src
            .mkdir(root, format!("ia{i:03}").as_bytes(), 0o755)
            .unwrap();
        let b = src
            .mkdir(root, format!("ib{i:03}").as_bytes(), 0o755)
            .unwrap();
        let c = src
            .mkdir(root, format!("ic{i:03}").as_bytes(), 0o755)
            .unwrap();
        assert!(a.ino < b.ino && b.ino < c.ino);
        src.rename(root, format!("ia{i:03}").as_bytes(), b, b"child", 0)
            .unwrap();
        src.rename(root, format!("ib{i:03}").as_bytes(), c, b"mid", 0)
            .unwrap();
    }
    let s1 = src.snapshot(b"s1", true).unwrap();
    for (i, &f) in files.iter().enumerate() {
        src.write_at(f, 0, &[(i as u8).wrapping_add(1); 32])
            .unwrap();
    }
    let s2 = src.snapshot(b"s2", true).unwrap();
    let s1_stream = send_to_vec(&mut src, s1, None, false);
    let s2_stream = send_to_vec(&mut src, s2, Some(s1), false);
    let mut dst2 =
        Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    let rd1 = receive_from_slice(&mut dst2, &s1_stream, None).unwrap();
    assert_subvols_equal(&mut src, s1, &mut dst2, rd1, "sender batch S1");
    let rd2 = receive_from_slice(&mut dst2, &s2_stream, None).unwrap();
    assert_subvols_equal(&mut src, s2, &mut dst2, rd2, "sender batch S2");
}

#[test]
fn reclaim_pending_and_reclaim_handle_receiving_subvols() {
    let mut src =
        Volume::format_with(MemoryDisk::new(4096), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let f = src.create(root, b"hello", 0o644).unwrap();
    src.write_at(f, 0, &[0xabu8; 64 * 1024]).unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();
    let full = send_to_vec(&mut src, s1, None, false);
    let spans = record_spans(&full);
    assert!(spans.len() >= 6);
    let cut_with_orphan = spans[3].0; // after HEADER, SUBVOL, first INODE
    let cut_before_end = spans[spans.len() - 1].0; // after LINK+WRITE, before END

    // 1. defer_reclaim: partial receive truncated before END leaves a committed
    //    SUBVOL_RECEIVING subvolume without a mark; reclaim_pending()
    //    must still report it and reclaim() must remove it and free its blocks.
    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    assert_eq!(
        receive_from_slice(&mut dst, &full[..cut_before_end], None),
        Err(NxfsError::Corrupted)
    );
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .any(|&(_, flags)| flags & SUBVOL_RECEIVING != 0)
    );
    assert!(dst.reclaim_pending().unwrap());
    let used_with_partial = dst.statfs().1;

    let defer_opts = MountOptions {
        defer_reclaim: true,
        ..MountOptions::default()
    };
    let mut dst =
        Volume::mount_with(dst.unmount().unwrap(), false, (2100, 0), &defer_opts).unwrap();
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .any(|&(_, flags)| flags & SUBVOL_RECEIVING != 0)
    );
    assert!(dst.reclaim_pending().unwrap());
    let mut steps = 0usize;
    while dst.reclaim_pending().unwrap() {
        dst.reclaim(1).unwrap();
        steps += 1;
        assert!(steps < 256, "reclaim(1) loop failed to converge");
    }
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .all(|&(_, flags)| flags & SUBVOL_RECEIVING == 0)
    );
    assert!(
        dst.statfs().1 < used_with_partial,
        "expected space reclaimed under defer_reclaim: before={used_with_partial} after={}",
        dst.statfs().1
    );
    let rep = dst.check();
    assert!(
        rep.ok() && rep.pending.is_empty(),
        "defer_reclaim fsck: problems={:#?} pending={:#?}",
        rep.problems,
        rep.pending
    );

    // 2. reclaim_on_request: test both a partial receive with orphans and one
    //    with allocated data and no orphans.
    let on_req_opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    for (label, cut, check_space) in [
        ("with orphan", cut_with_orphan, false),
        ("data without orphan", cut_before_end, true),
    ] {
        assert_eq!(
            receive_from_slice(&mut dst, &full[..cut], None),
            Err(NxfsError::Corrupted),
            "{label}"
        );
        let used_partial = dst.statfs().1;
        dst = Volume::mount_with(dst.unmount().unwrap(), false, (2200, 0), &on_req_opts).unwrap();
        dst.sync().unwrap();
        assert!(
            dst.subvol_entries()
                .unwrap()
                .iter()
                .any(|&(_, flags)| flags & SUBVOL_RECEIVING != 0),
            "{label}: RECEIVING subvol should remain until reclaim()"
        );
        assert!(
            dst.reclaim_pending().unwrap(),
            "{label}: reclaim_pending() must report RECEIVING under reclaim_on_request"
        );
        let reclaimed = dst.reclaim(u64::MAX).unwrap();
        assert!(reclaimed >= 1, "{label}: expected >= 1 reclaimed object");
        assert!(!dst.reclaim_pending().unwrap(), "{label}");
        assert!(
            dst.subvol_entries()
                .unwrap()
                .iter()
                .all(|&(_, flags)| flags & SUBVOL_RECEIVING == 0),
            "{label}"
        );
        if check_space {
            assert!(
                dst.statfs().1 < used_partial,
                "{label}: expected data blocks freed: before={used_partial} after={}",
                dst.statfs().1
            );
        }
        let rep = dst.check();
        assert!(
            rep.ok() && rep.pending.is_empty(),
            "{label}: fsck problems={:#?} pending={:#?}",
            rep.problems,
            rep.pending
        );
    }

    // 3. Read-only mount leaves a leftover RECEIVING subvolume untouched, and
    //    a normal read-write mount removes it via mount_reclaim.
    assert_eq!(
        receive_from_slice(&mut dst, &full[..cut_with_orphan], None),
        Err(NxfsError::Corrupted)
    );
    let mut dst_ro = Volume::mount(dst.unmount().unwrap(), true, (2300, 0)).unwrap();
    assert!(
        dst_ro
            .subvol_entries()
            .unwrap()
            .iter()
            .any(|&(_, flags)| flags & SUBVOL_RECEIVING != 0)
    );
    let mut dst = Volume::mount(dst_ro.into_dev(), false, (2400, 0)).unwrap();
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .all(|&(_, flags)| flags & SUBVOL_RECEIVING == 0)
    );
    assert!(!dst.reclaim_pending().unwrap());
    let rep = dst.check();
    assert!(rep.ok(), "fsck after mount_reclaim: {:#?}", rep.problems);
    assert!(
        rep.pending.is_empty(),
        "unexpected pending: {:#?}",
        rep.pending
    );
}

#[test]
fn receive_rejects_invalid_inode_mode_and_device() {
    let cases = [
        ("extra mode bits", S_IFREG | 0o644 | (1 << 20), 0u64),
        ("no type", 0o644, 0),
        ("file with a device number", S_IFREG | 0o644, 1),
        ("device number that is too large", S_IFCHR | 0o600, 1 << 32),
    ];

    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    for (label, mode, rdev) in cases {
        let mut raw = Vec::new();
        {
            let mut w = StreamWriter::new(&mut raw, false);
            w.write_record(&Record::Header(HeaderRecord {
                volume_uuid: SRC_UUID,
                snapshot_uuid: [0x77; 16],
                snapshot_generation: 3,
                parent_uuid: [0; 16],
                parent_generation: 0,
                engine_version: String::from("1.0.0-alpha"),
            }))
            .unwrap();
            w.write_record(&Record::Subvol(SubvolRecord {
                name: b"bad".to_vec(),
                next_ino: 300,
                created: (1000, 0),
            }))
            .unwrap();
            w.write_record(&Record::Inode(InodeRecord {
                ino: 257,
                mode,
                uid: 0,
                gid: 0,
                nlink: 1,
                rdev,
                flags: 0,
                size: 0,
                atime: (1000, 0),
                mtime: (1000, 0),
                ctime: (1000, 0),
                crtime: (1000, 0),
                project: 0,
            }))
            .unwrap();
            w.finish().unwrap();
        }
        assert_eq!(
            receive_from_slice(&mut dst, &raw, None),
            Err(NxfsError::Corrupted),
            "{label}: expected Corrupted"
        );
        let rep = dst.check();
        assert!(rep.ok(), "{label}: fsck failed: {:#?}", rep.problems);
    }
}

#[test]
fn receive_refreshes_sv_last_snapshot() {
    let mut src =
        Volume::format_with(MemoryDisk::new(4096), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let f = src.create(root, b"a", 0o644).unwrap();
    src.write_at(f, 0, b"v1").unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();
    src.write_at(f, 0, b"v2").unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();

    let full = send_to_vec(&mut src, s1, None, false);
    let inc = send_to_vec(&mut src, s2, Some(s1), false);

    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    let d1 = receive_from_slice(&mut dst, &full, None).unwrap();
    dst.select_subvol(d1).unwrap();
    let before = dst.sv_last_snapshot;
    let _d2 = receive_from_slice(&mut dst, &inc, None).unwrap();
    let after_disk = dst.subvol_item(d1).unwrap().last_snapshot;
    assert!(
        after_disk > before,
        "expected base last_snapshot to advance: before={before} after={after_disk}"
    );
    assert_eq!(dst.sv_last_snapshot, after_disk);
}

#[test]
fn send_diff_decompresses_each_extent_once() {
    let mut src = Volume::format_features(
        MemoryDisk::new(4096),
        SRC_UUID,
        SRC_HKEY,
        (1000, 0),
        1024,
        WITH_LZ4,
    )
    .unwrap();
    let root = src.root().unwrap();
    let f = src.create(root, b"comp", 0o644).unwrap();
    src.set_compression(f, true).unwrap();
    src.write_at(f, 0, &vec![0x11u8; 16 * BLOCK]).unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();
    src.write_at(f, 0, &vec![0x22u8; 16 * BLOCK]).unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();

    TEST_DECOMPRESS_CALLS.with(|c| c.set(0));
    let _inc = send_to_vec(&mut src, s2, Some(s1), false);
    let calls = TEST_DECOMPRESS_CALLS.with(core::cell::Cell::get);
    assert_eq!(
        calls, 2,
        "expected one decompression per compressed extent (2), got {calls}"
    );
}

// ======================================================================
// 8. Review round 3 regression tests
// ======================================================================

#[test]
fn receive_rejects_targetless_symlink_with_and_without_final() {
    let mk_inode = |ino: u64, mode: u32, nlink: u32, size: u64| InodeRecord {
        ino,
        mode,
        uid: 0,
        gid: 0,
        nlink,
        rdev: 0,
        flags: 0,
        size,
        atime: (1000, 0),
        mtime: (1000, 0),
        ctime: (1000, 0),
        crtime: (1000, 0),
        project: 0,
    };
    let mk_hdr = |snap_gen: u64| HeaderRecord {
        volume_uuid: SRC_UUID,
        snapshot_uuid: [0x61; 16],
        snapshot_generation: snap_gen,
        parent_uuid: [0; 16],
        parent_generation: 0,
        engine_version: String::from("1.0.0-alpha"),
    };
    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();

    // Case 1: symlink created and linked, FINAL sent with size=0, no SYMLINK.
    let mut s_with_final = Vec::new();
    {
        let mut w = StreamWriter::new(&mut s_with_final, false);
        w.write_record(&Record::Header(mk_hdr(1))).unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"sym-final".to_vec(),
            next_ino: 300,
            created: (1000, 0),
        }))
        .unwrap();
        w.write_record(&Record::Inode(mk_inode(257, S_IFLNK | 0o777, 1, 0)))
            .unwrap();
        w.write_record(&Record::Link {
            dir_ino: ROOT_INO,
            target_ino: 257,
            name: b"bad".to_vec(),
        })
        .unwrap();
        w.write_inode_final(&mk_inode(257, S_IFLNK | 0o777, 1, 0))
            .unwrap();
        w.finish().unwrap();
    }
    assert_eq!(
        receive_from_slice(&mut dst, &s_with_final, None),
        Err(NxfsError::Corrupted)
    );
    assert!(dst.check().ok());

    // Case 2: symlink created and linked, BOTH SYMLINK and FINAL omitted.
    let mut s_no_final = Vec::new();
    {
        let mut w = StreamWriter::new(&mut s_no_final, false);
        w.write_record(&Record::Header(mk_hdr(2))).unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"sym-nofinal".to_vec(),
            next_ino: 300,
            created: (1000, 0),
        }))
        .unwrap();
        w.write_record(&Record::Inode(mk_inode(257, S_IFLNK | 0o777, 1, 5)))
            .unwrap();
        w.write_record(&Record::Link {
            dir_ino: ROOT_INO,
            target_ino: 257,
            name: b"bad2".to_vec(),
        })
        .unwrap();
        w.write_inode_final(&mk_inode(ROOT_INO, S_IFDIR | 0o755, 2, 0))
            .unwrap();
        w.finish().unwrap();
    }
    assert_eq!(
        receive_from_slice(&mut dst, &s_no_final, None),
        Err(NxfsError::Corrupted)
    );
    assert!(dst.check().ok());

    // Case 3: SYMLINK arrives BEFORE LINK, then FINAL -> succeeds cleanly.
    let mut s_before_link = Vec::new();
    {
        let mut w = StreamWriter::new(&mut s_before_link, false);
        w.write_record(&Record::Header(mk_hdr(3))).unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"sym-ok".to_vec(),
            next_ino: 300,
            created: (1000, 0),
        }))
        .unwrap();
        w.write_record(&Record::Inode(mk_inode(257, S_IFLNK | 0o777, 1, 7)))
            .unwrap();
        w.write_record(&Record::Symlink {
            ino: 257,
            target: b"/target".to_vec(),
        })
        .unwrap();
        w.write_record(&Record::Link {
            dir_ino: ROOT_INO,
            target_ino: 257,
            name: b"ok".to_vec(),
        })
        .unwrap();
        w.write_inode_final(&mk_inode(ROOT_INO, S_IFDIR | 0o755, 2, 0))
            .unwrap();
        w.write_inode_final(&mk_inode(257, S_IFLNK | 0o777, 1, 7))
            .unwrap();
        w.finish().unwrap();
    }
    let sv_id = receive_from_slice(&mut dst, &s_before_link, None).unwrap();
    let r = dst.root_in(sv_id).unwrap();
    let sym = dst.lookup_in(sv_id, r, b"ok").unwrap();
    assert_eq!(dst.readlink_in(sv_id, sym).unwrap(), b"/target");
    assert!(dst.check().ok());
}

#[test]
fn receive_rejects_non_final_inode_for_existing_and_final_for_new() {
    let mut src =
        Volume::format_with(MemoryDisk::new(4096), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let f = src.create(root, b"existing", 0o644).unwrap();
    src.write_at(f, 0, b"hello").unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();
    let s1_sv = src.subvol_item(s1).unwrap();
    let f_item = src.getattr_in(s1, f).unwrap();
    let full_s1 = send_to_vec(&mut src, s1, None, false);

    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    receive_from_slice(&mut dst, &full_s1, None).unwrap();

    let from_item = |ino: u64, i: &InodeItem, nlink: u32, size: u64| InodeRecord {
        ino,
        mode: i.mode,
        uid: i.uid,
        gid: i.gid,
        nlink,
        rdev: i.rdev,
        flags: i.flags,
        size,
        atime: i.atime,
        mtime: i.mtime,
        ctime: i.ctime,
        crtime: i.crtime,
        project: i.project,
    };

    // 1. Incremental stream sends a non-final INODE for an inode that already
    //    exists in the base clone (both with mismatched and matching nlink/size).
    for (idx, (nlink, size)) in [(99, 9999), (f_item.nlink, f_item.size)]
        .into_iter()
        .enumerate()
    {
        let mut raw = Vec::new();
        {
            let mut w = StreamWriter::new(&mut raw, false);
            w.write_record(&Record::Header(HeaderRecord {
                volume_uuid: SRC_UUID,
                snapshot_uuid: [0x62; 16],
                snapshot_generation: 10 + idx as u64,
                parent_uuid: s1_sv.uuid,
                parent_generation: s1_sv.parent_generation,
                engine_version: String::from("1.0.0-alpha"),
            }))
            .unwrap();
            w.write_record(&Record::Subvol(SubvolRecord {
                name: format!("nonfinal-base-{idx}").into_bytes(),
                next_ino: s1_sv.next_ino,
                created: (1100, 0),
            }))
            .unwrap();
            w.write_record(&Record::Inode(from_item(f.ino, &f_item, nlink, size)))
                .unwrap();
            w.finish().unwrap();
        }
        assert_eq!(
            receive_from_slice(&mut dst, &raw, None),
            Err(NxfsError::Corrupted),
            "non-final INODE on existing base inode (case {idx}) must be rejected"
        );
        assert!(dst.check().ok());
    }

    // 2. Full stream sends a non-final INODE for ROOT_INO (already exists).
    let mut raw_root = Vec::new();
    {
        let mut w = StreamWriter::new(&mut raw_root, false);
        w.write_record(&Record::Header(HeaderRecord {
            volume_uuid: SRC_UUID,
            snapshot_uuid: [0x63; 16],
            snapshot_generation: 20,
            parent_uuid: [0; 16],
            parent_generation: 0,
            engine_version: String::from("1.0.0-alpha"),
        }))
        .unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"nonfinal-root".to_vec(),
            next_ino: 300,
            created: (1100, 0),
        }))
        .unwrap();
        w.write_record(&Record::Inode(InodeRecord {
            ino: ROOT_INO,
            mode: S_IFDIR | 0o755,
            uid: 0,
            gid: 0,
            nlink: 2,
            rdev: 0,
            flags: 0,
            size: 0,
            atime: (1000, 0),
            mtime: (1000, 0),
            ctime: (1000, 0),
            crtime: (1000, 0),
            project: 0,
        }))
        .unwrap();
        w.finish().unwrap();
    }
    assert_eq!(
        receive_from_slice(&mut dst, &raw_root, None),
        Err(NxfsError::Corrupted)
    );
    assert!(dst.check().ok());

    // 3. Full stream sends a second non-final INODE for a newly created inode.
    let mut raw_dup = Vec::new();
    {
        let mut w = StreamWriter::new(&mut raw_dup, false);
        w.write_record(&Record::Header(HeaderRecord {
            volume_uuid: SRC_UUID,
            snapshot_uuid: [0x64; 16],
            snapshot_generation: 21,
            parent_uuid: [0; 16],
            parent_generation: 0,
            engine_version: String::from("1.0.0-alpha"),
        }))
        .unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"nonfinal-dup".to_vec(),
            next_ino: 300,
            created: (1100, 0),
        }))
        .unwrap();
        let rec = InodeRecord {
            ino: 257,
            mode: S_IFREG | 0o644,
            uid: 0,
            gid: 0,
            nlink: 1,
            rdev: 0,
            flags: 0,
            size: 0,
            atime: (1000, 0),
            mtime: (1000, 0),
            ctime: (1000, 0),
            crtime: (1000, 0),
            project: 0,
        };
        w.write_record(&Record::Inode(rec)).unwrap();
        w.write_record(&Record::Link {
            dir_ino: ROOT_INO,
            target_ino: 257,
            name: b"x".to_vec(),
        })
        .unwrap();
        w.write_record(&Record::Inode(rec)).unwrap();
        w.finish().unwrap();
    }
    assert_eq!(
        receive_from_slice(&mut dst, &raw_dup, None),
        Err(NxfsError::Corrupted)
    );
    assert!(dst.check().ok());

    // 4. Full stream sends FLAG_FINAL for a non-existent inode.
    let mut raw_final_new = Vec::new();
    {
        let mut w = StreamWriter::new(&mut raw_final_new, false);
        w.write_record(&Record::Header(HeaderRecord {
            volume_uuid: SRC_UUID,
            snapshot_uuid: [0x65; 16],
            snapshot_generation: 22,
            parent_uuid: [0; 16],
            parent_generation: 0,
            engine_version: String::from("1.0.0-alpha"),
        }))
        .unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"final-new".to_vec(),
            next_ino: 300,
            created: (1100, 0),
        }))
        .unwrap();
        w.write_inode_final(&InodeRecord {
            ino: 257,
            mode: S_IFREG | 0o644,
            uid: 0,
            gid: 0,
            nlink: 0,
            rdev: 0,
            flags: 0,
            size: 0,
            atime: (1000, 0),
            mtime: (1000, 0),
            ctime: (1000, 0),
            crtime: (1000, 0),
            project: 0,
        })
        .unwrap();
        w.write_record(&Record::Delete { ino: 257 }).unwrap();
        w.finish().unwrap();
    }
    assert_eq!(
        receive_from_slice(&mut dst, &raw_final_new, None),
        Err(NxfsError::Corrupted)
    );
    assert!(dst.check().ok());
}

/// Folders can be nested as deep as there is room (an earlier limit of
/// 65,536 was only in the receiver, so there were backups that nobody could restore).
#[test]
fn receive_takes_folders_of_any_depth() {
    const DEEP_CHAIN: usize = 65_530;
    const SUBTREE_DEPTH: usize = 10;

    let mut vol = Volume::format_with(
        MemoryDisk::new(49_152),
        SRC_UUID,
        SRC_HKEY,
        (1000, 0),
        16_384,
    )
    .unwrap();
    vol.set_durability(Durability::Batched {
        max_dirty_nodes: 512,
    })
    .unwrap();

    // Build a 65,530-deep directory chain ROOT -> d_1 -> ... -> d_65530.
    let root = vol.root().unwrap();
    let mut deep_ref = root;
    for _ in 0..DEEP_CHAIN {
        deep_ref = vol.mkdir(deep_ref, b"d", 0o755).unwrap();
    }
    // Build a 10-deep subtree ROOT -> s_1 -> s_2 -> ... -> s_10.
    let s1_ref = vol.mkdir(root, b"s1", 0o755).unwrap();
    let mut sub_cur = s1_ref;
    for _ in 1..SUBTREE_DEPTH {
        sub_cur = vol.mkdir(sub_cur, b"s", 0o755).unwrap();
    }

    let base = vol.snapshot(b"base", true).unwrap();
    let base_sv = vol.subvol_item(base).unwrap();
    let root_item = vol.getattr_in(base, root).unwrap();
    let deep_item = vol.getattr_in(base, deep_ref).unwrap();
    let s1_item = vol.getattr_in(base, s1_ref).unwrap();

    let to_rec = |ino: u64, i: &InodeItem, nlink: u32| InodeRecord {
        ino,
        mode: i.mode,
        uid: i.uid,
        gid: i.gid,
        nlink,
        rdev: i.rdev,
        flags: i.flags,
        size: i.size,
        atime: i.atime,
        mtime: i.mtime,
        ctime: i.ctime,
        crtime: i.crtime,
        project: i.project,
    };

    // Craft an incremental stream that unlinks s_1 from ROOT and relinks it
    // under d_65530, which puts s_6..s_10 at depths 65,536..65,540.
    let mut stream = Vec::new();
    {
        let mut w = StreamWriter::new(&mut stream, false);
        w.write_record(&Record::Header(HeaderRecord {
            volume_uuid: SRC_UUID,
            snapshot_uuid: [0x66; 16],
            snapshot_generation: base_sv.parent_generation + 1,
            parent_uuid: base_sv.uuid,
            parent_generation: base_sv.parent_generation,
            engine_version: String::from("1.0.0-alpha"),
        }))
        .unwrap();
        w.write_record(&Record::Subvol(SubvolRecord {
            name: b"too-deep".to_vec(),
            next_ino: base_sv.next_ino,
            created: (1100, 0),
        }))
        .unwrap();
        w.write_record(&Record::Unlink {
            dir_ino: ROOT_INO,
            name: b"s1".to_vec(),
        })
        .unwrap();
        w.write_record(&Record::Link {
            dir_ino: deep_ref.ino,
            target_ino: s1_ref.ino,
            name: b"s1".to_vec(),
        })
        .unwrap();
        w.write_inode_final(&to_rec(ROOT_INO, &root_item, root_item.nlink - 1))
            .unwrap();
        w.write_inode_final(&to_rec(deep_ref.ino, &deep_item, deep_item.nlink + 1))
            .unwrap();
        w.write_inode_final(&to_rec(s1_ref.ino, &s1_item, s1_item.nlink))
            .unwrap();
        w.finish().unwrap();
    }

    let got = receive_from_slice(&mut vol, &stream, None).unwrap();
    let moved = vol.getattr_in(got, s1_ref).unwrap();
    assert_eq!(moved.nlink, s1_item.nlink);
    let rep = vol.check();
    assert!(rep.ok() && rep.pending.is_empty(), "{:#?}", rep.problems);
    // Down there a folder can be moved as anywhere, but not into itself.
    let mut last = sub_cur;
    for name in [b"a", b"b"] {
        last = vol.mkdir(sub_cur, name, 0o755).unwrap();
    }
    let a = vol.lookup(sub_cur, b"a").unwrap();
    vol.rename(sub_cur, b"b", a, b"b", 0).unwrap();
    vol.rename(root, b"s1", deep_ref, b"s1", 0).unwrap();
    assert_eq!(
        vol.rename(sub_cur, b"a", last, b"a", 0),
        Err(NxfsError::Invalid)
    );
    vol.sync().unwrap();
    let rep = vol.check();
    assert!(rep.ok(), "{:#?}", rep.problems);
}

#[test]
fn finalize_receive_rejects_remaining_inode_at_or_above_next_ino() {
    let mut src =
        Volume::format_with(MemoryDisk::new(4096), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    let f1 = src.create(root, b"f1", 0o644).unwrap();
    src.write_at(f1, 0, b"keep").unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();

    let f2 = src.create(root, b"f2", 0o644).unwrap();
    src.write_at(f2, 0, b"drop-ok").unwrap();
    let f3 = src.create(root, b"f3", 0o644).unwrap();
    src.write_at(f3, 0, b"left-above-next-ino").unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();

    let s1_next = src.subvol_item(s1).unwrap().next_ino;
    let s2_next = src.subvol_item(s2).unwrap().next_ino;
    assert!(
        s1_next < s2_next && f3.ino >= s1_next,
        "expected smaller stream next_ino ({s1_next}) < base ({s2_next}) with f3 ({}) >= stream next_ino",
        f3.ino
    );

    let full_s2 = send_to_vec(&mut src, s2, None, false);
    // Incremental stream from s2 -> s1 has stream next_ino < base next_ino
    // and deletes f2 and f3.
    let inc_good = send_to_vec(&mut src, s1, Some(s2), false);

    // Drop UNLINK(f3) and DELETE(f3) so f3 remains linked (>= stream next_ino)
    // without a mark at END, then re-CRC every record and END's
    // chained CRC so only finalize_receive's next_ino bound rejects the stream.
    let mut inc_bad = Vec::new();
    let mut dropped_unlink = 0usize;
    let mut dropped_delete = 0usize;
    {
        let mut slice = inc_good.as_slice();
        let mut reader = StreamReader::new(&mut slice);
        let mut writer = StreamWriter::new(&mut inc_bad, false);
        while let Some((rec, flags)) = reader.next_record_with_flags().unwrap() {
            match &rec {
                Record::Unlink { dir_ino, name }
                    if *dir_ino == ROOT_INO && name.as_slice() == b"f3" =>
                {
                    dropped_unlink += 1;
                }
                Record::Delete { ino } if *ino == f3.ino => {
                    dropped_delete += 1;
                }
                Record::Inode(irec) if flags & FLAG_FINAL != 0 => {
                    writer.write_inode_final(irec).unwrap();
                }
                Record::End(_) => break,
                other => writer.write_record(other).unwrap(),
            }
        }
        writer.finish().unwrap();
    }
    assert_eq!(dropped_unlink, 1);
    assert_eq!(dropped_delete, 1);

    // Confirm the rebuilt stream has valid per-record CRCs and END chained CRC.
    {
        let mut check_slice = inc_bad.as_slice();
        let mut check_reader = StreamReader::new(&mut check_slice);
        let mut saw_end = false;
        while let Some(rec) = check_reader.next_record().unwrap() {
            if matches!(rec, Record::End(_)) {
                saw_end = true;
                break;
            }
        }
        assert!(saw_end);
    }

    let mut dst =
        Volume::format_with(MemoryDisk::new(4096), DST_UUID, DST_HKEY, (2000, 0), 1024).unwrap();
    receive_from_slice(&mut dst, &full_s2, None).unwrap();
    let visible_before = dst.list_subvols().unwrap();

    assert_eq!(
        receive_from_slice(&mut dst, &inc_bad, Some(b"bad-next-ino")),
        Err(NxfsError::Corrupted)
    );
    assert_eq!(dst.list_subvols().unwrap(), visible_before);
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .any(|&(_, flags)| flags & SUBVOL_RECEIVING != 0)
    );
    let rep = dst.check();
    assert!(
        rep.ok(),
        "fsck after finalize rejection: {:#?}",
        rep.problems
    );
    assert!(
        rep.pending.iter().any(|p| p.contains("incomplete receive")),
        "expected incomplete receive pending: {:#?}",
        rep.pending
    );

    // Reclaim removes the leftover RECEIVING subvolume cleanly.
    assert!(dst.reclaim_pending().unwrap());
    dst.reclaim(u64::MAX).unwrap();
    assert!(
        dst.subvol_entries()
            .unwrap()
            .iter()
            .all(|&(_, flags)| flags & SUBVOL_RECEIVING == 0)
    );
    let rep = dst.check();
    assert!(
        rep.ok() && rep.pending.is_empty(),
        "fsck after reclaim: problems={:#?} pending={:#?}",
        rep.problems,
        rep.pending
    );

    // The unmodified incremental stream still succeeds and matches s1.
    let d_s1 = receive_from_slice(&mut dst, &inc_good, Some(b"ok-next-ino")).unwrap();
    assert_subvols_equal(&mut src, s1, &mut dst, d_s1, "smaller next_ino incremental");
}

// ======================================================================
// 9. Phase 3: resumable step-wise send, interleaving, and pinning
// ======================================================================

fn send_stepwise<D: BlockDevice>(
    v: &mut Volume<D>,
    snap: u64,
    parent: Option<u64>,
    lz4: bool,
    budget: usize,
) -> (Vec<u8>, usize) {
    let opts = SendOptions::new().with_lz4(lz4);
    let mut cur = v.send_begin(snap, parent, &opts).unwrap();
    let mut out = Vec::new();
    let mut steps = 0usize;
    loop {
        steps += 1;
        let done = v.send_step(&mut cur, &mut out, budget).unwrap();
        if done {
            break;
        }
        assert!(steps < 500_000, "send_step did not converge");
    }
    // Calling send_step again after completion is a no-op returning Ok(true).
    let len_after = out.len();
    assert!(v.send_step(&mut cur, &mut out, budget).unwrap());
    assert_eq!(out.len(), len_after);
    v.send_end(cur);
    (out, steps)
}

/// Two snapshots with a lot between them that is the same in the end, or gives few records:
/// no step does much, and the stream is that of `send`.
#[test]
fn a_step_ends_also_if_there_is_nothing_to_send() {
    let features = WITH_LZ4 | WITH_INLINE;
    let disk = MemoryDisk::new(16_384);
    let mut v =
        Volume::format_features(disk, SRC_UUID, SRC_HKEY, (1000, 0), 1024, features).unwrap();
    // (Chains of items for the attributes.)
    v.set_hash_mask_for_tests(3);
    let root = v.root().unwrap();
    let plain = v.create(root, b"plain", 0o644).unwrap();
    let packed = v.create(root, b"packed", 0o644).unwrap();
    v.set_compression(packed, true).unwrap();
    let reserved = v.create(root, b"reserved", 0o644).unwrap();
    let marked = v.create(root, b"marked", 0o644).unwrap();
    let data: Vec<u8> = (0..300 * BLOCK).map(|i| (i / 97 % 251) as u8).collect();
    let xattr = |i: usize| format!("user.{}{i}", "n".repeat(i % 90)).into_bytes();
    v.write_at(plain, 0, &data).unwrap();
    v.write_at(packed, 0, &data).unwrap();
    v.write_at(reserved, 0, b"x").unwrap();
    for i in 0..200 {
        let value = vec![i as u8; if i % 20 == 0 { 9000 } else { i }];
        v.set_xattr(marked, &xattr(i), &value, 0).unwrap();
    }
    for i in 0..200u32 {
        v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap();
    }
    let one = v.snapshot(b"one", true).unwrap();

    // The same data again, in other places.
    v.write_at(plain, 0, &data).unwrap();
    v.write_at(packed, 0, &data).unwrap();
    // Extents without data, each of its own.
    for i in 0..1500u64 {
        let at = (2 * i + 1) * BLOCK as u64;
        v.fallocate(reserved, 0, at, BLOCK as u64).unwrap();
    }
    v.write_at(reserved, 3000 * BLOCK as u64, b"y").unwrap();
    for i in (0..200).rev() {
        let value = vec![i as u8; if i % 20 == 0 { 9000 } else { i }];
        match i % 10 {
            3 => v.remove_xattr(marked, &xattr(i)).unwrap(),
            4 => v.set_xattr(marked, &xattr(i), b"other", 0).unwrap(),
            _ => {
                v.remove_xattr(marked, &xattr(i)).unwrap();
                v.set_xattr(marked, &xattr(i), &value, 0).unwrap();
            }
        }
    }
    v.set_xattr(marked, b"user.new", &[7; 5000], 0).unwrap();
    for i in 0..200u32 {
        let f = v.lookup(root, format!("f{i}").as_bytes()).unwrap();
        v.link(f, root, b"again").unwrap();
        v.unlink(root, b"again").unwrap();
    }
    let two = v.snapshot(b"two", true).unwrap();

    let mut dst = Volume::format_features(
        MemoryDisk::new(16_384),
        DST_UUID,
        DST_HKEY,
        (1000, 0),
        1024,
        features,
    )
    .unwrap();
    for (snap, parent, name) in [(one, None, b"one"), (two, Some(one), b"two")] {
        for lz4 in [false, true] {
            let whole = send_to_vec(&mut v, snap, parent, lz4);
            let (steps, n) = send_stepwise(&mut v, snap, parent, lz4, 1 << 30);
            assert!(steps == whole, "{name:?} {lz4}");
            // Each block that was written again is compared, some in one step.
            if parent.is_some() {
                assert!(n > 200, "{n} steps");
                assert!(whole.len() < 100_000, "{} bytes", whole.len());
            }
        }
        let stream = send_to_vec(&mut v, snap, parent, false);
        let got = receive_from_slice(&mut dst, &stream, Some(name)).unwrap();
        assert_subvols_equal(&mut v, snap, &mut dst, got, "received");
    }
}

/// One kind of work at a time, none of which gives a record until the end.
#[test]
fn each_kind_of_work_without_a_record_is_done_in_steps() {
    let data: Vec<u8> = (0..300 * BLOCK).map(|i| (i / 97 % 251) as u8).collect();
    for (kind, least) in [("data", 150), ("attributes", 150), ("reserved", 300)] {
        let mut v = Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024)
            .unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let mut write = |v: &mut Volume<MemoryDisk>, again: bool| match kind {
            "data" => {
                v.write_at(f, 0, &data).unwrap();
            }
            "attributes" => {
                for i in 0..150 {
                    let name = format!("user.{i}").into_bytes();
                    if again {
                        v.remove_xattr(f, &name).unwrap();
                    }
                    v.set_xattr(f, &name, b"value", 0).unwrap();
                }
            }
            _ if again => {
                for i in 0..900 {
                    v.fallocate(f, 0, 2 * i * BLOCK as u64, BLOCK as u64)
                        .unwrap();
                }
                v.truncate(f, 0).unwrap();
                for i in 0..900 {
                    v.fallocate(f, FALLOC_KEEP_SIZE, 2 * i * BLOCK as u64, BLOCK as u64)
                        .unwrap();
                }
            }
            _ => {}
        };
        write(&mut v, false);
        let one = v.snapshot(b"one", true).unwrap();
        write(&mut v, true);
        let two = v.snapshot(b"two", true).unwrap();
        let whole = send_to_vec(&mut v, two, Some(one), false);
        let (steps, n) = send_stepwise(&mut v, two, Some(one), false, 1 << 30);
        assert_eq!(steps, whole);
        assert!(whole.len() < 1000, "{kind}: {} bytes", whole.len());
        assert!(n >= least, "{kind}: {n} steps");
    }
}

#[test]
fn send_stepwise_byte_identical_across_budgets_on_lineage_and_model_chain() {
    // 1. Lineage mismatch scenario (full, type-swap incremental, same-type
    //    different-gen incremental, both uncompressed and LZ4).
    {
        let mut src =
            Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024)
                .unwrap();
        let s1 = src.snapshot(b"s1", true).unwrap();

        let root = src.root().unwrap();
        let x_file = src.create(root, b"slot", 0o644).unwrap();
        src.write_at(x_file, 0, &[0x41u8; 70_000]).unwrap();
        src.set_xattr(x_file, b"user.same", b"yes", 0).unwrap();
        src.set_xattr(x_file, b"user.k", b"v1", 0).unwrap();
        src.set_xattr(x_file, b"user.drop", b"bye", 0).unwrap();
        let y_dir = src.mkdir(root, b"dslot", 0o755).unwrap();
        let y_child = src.create(y_dir, b"c", 0o600).unwrap();
        src.write_at(y_child, 0, b"child-in-y").unwrap();
        let s2 = src.snapshot(b"s2", true).unwrap();

        src.select_subvol(s1).unwrap();
        let w2 = src.snapshot(b"w2", false).unwrap();
        src.select_subvol(w2).unwrap();
        src.set_now((1100, 0)).unwrap();
        let r2 = src.root().unwrap();
        let x_dir = src.mkdir(r2, b"slot", 0o750).unwrap();
        let y_file = src.create(r2, b"dslot", 0o640).unwrap();
        src.write_at(y_file, 0, &[0x42u8; 80_000]).unwrap();
        src.set_xattr(y_file, b"user.k", b"v2", 0).unwrap();
        let inner = src.create(x_dir, b"inside", 0o644).unwrap();
        src.write_at(inner, 0, b"inside-new-dir").unwrap();
        let s3 = src.snapshot(b"s3", true).unwrap();

        src.select_subvol(s1).unwrap();
        let w3 = src.snapshot(b"w3", false).unwrap();
        src.select_subvol(w3).unwrap();
        src.set_now((1200, 0)).unwrap();
        let r3 = src.root().unwrap();
        let x_file3 = src.create(r3, b"slot", 0o644).unwrap();
        src.write_at(x_file3, 0, b"from-W3").unwrap();
        src.set_xattr(x_file3, b"user.same", b"yes", 0).unwrap();
        let s4 = src.snapshot(b"s4", true).unwrap();

        for (label, snap, parent) in [
            ("lineage s2 full", s2, None),
            ("lineage s3 inc", s3, Some(s2)),
            ("lineage s4 inc", s4, Some(s2)),
        ] {
            for lz4 in [false, true] {
                let reference = send_to_vec(&mut src, snap, parent, lz4);
                let (s_max, steps_max) = send_stepwise(&mut src, snap, parent, lz4, usize::MAX);
                let (s_4k, steps_4k) = send_stepwise(&mut src, snap, parent, lz4, 4096);
                let (s_1, steps_1) = send_stepwise(&mut src, snap, parent, lz4, 1);
                assert_eq!(steps_max, 1, "{label} lz4={lz4}: usize::MAX took >1 step");
                assert!(
                    steps_1 >= steps_4k && steps_1 > 5,
                    "{label} lz4={lz4}: expected many steps for budget=1 (got {steps_1}, 4k={steps_4k})"
                );
                assert_eq!(s_max, reference, "{label} lz4={lz4}: usize::MAX != send()");
                assert_eq!(s_4k, reference, "{label} lz4={lz4}: 4096 != send()");
                assert_eq!(s_1, reference, "{label} lz4={lz4}: 1 != send()");
            }
        }
    }

    // 2. Seeded model chain across feature combinations (plain, inline, lz4+inline).
    for seed_idx in 1..=8u64 {
        let seed = seed_idx.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut rng = Rng(seed);
        let incompat = match seed_idx % 3 {
            0 => 0,
            1 => WITH_INLINE,
            _ => WITH_LZ4 | WITH_INLINE,
        };
        let mut src = Volume::format_features(
            MemoryDisk::new(8192),
            SRC_UUID,
            SRC_HKEY,
            (10_000, 0),
            1024,
            incompat,
        )
        .unwrap();

        let mut dirs: Vec<u64> = vec![ROOT_INO];
        let mut files: Vec<u64> = Vec::new();
        let mut specials: Vec<u64> = Vec::new();
        let mut names_in: NamesIn = BTreeMap::new();
        names_in.insert(ROOT_INO, Vec::new());
        let xnames: [&[u8]; 4] = [b"user.a", b"nex.emb", b"user.b", b"trusted.k"];
        let mut tick = 10_001u64;
        let mut prev: Option<u64> = None;

        for snap_idx in 0..4usize {
            for step in 0..30usize {
                tick += 1;
                src.set_now((tick, (rng.next() % 1_000_000_000) as u32))
                    .unwrap();
                let op = rng.below(16);
                let name = format!("m{snap_idx}_{step}_{:x}", rng.next() & 0xffff).into_bytes();
                let dir = dirs[rng.below(dirs.len() as u64) as usize];
                let dir_ref = src.inode_ref(dir).unwrap();
                match op {
                    0 | 1 => {
                        if let Ok(r) = src.create(dir_ref, &name, 0o644) {
                            if incompat & WITH_LZ4 != 0 && rng.below(3) == 0 {
                                let _ = src.set_compression(r, true);
                            }
                            files.push(r.ino);
                            names_in.entry(dir).or_default().push((name, r.ino, false));
                        }
                    }
                    2 if dirs.len() < 8 => {
                        if let Ok(r) = src.mkdir(dir_ref, &name, 0o755) {
                            dirs.push(r.ino);
                            names_in.insert(r.ino, Vec::new());
                            names_in.entry(dir).or_default().push((name, r.ino, true));
                        }
                    }
                    3 => {
                        let target = if rng.below(3) == 0 {
                            vec![b'z'; MAX_INLINE + 64]
                        } else {
                            b"rel/target".to_vec()
                        };
                        if let Ok(r) = src.symlink(dir_ref, &name, &target) {
                            specials.push(r.ino);
                            names_in.entry(dir).or_default().push((name, r.ino, false));
                        }
                    }
                    4 if !files.is_empty() => {
                        let ino = files[rng.below(files.len() as u64) as usize];
                        if let Ok(r) = src.inode_ref(ino)
                            && src.link(r, dir_ref, &name).is_ok()
                        {
                            names_in.entry(dir).or_default().push((name, ino, false));
                        }
                    }
                    5..=8 if !files.is_empty() => {
                        let ino = files[rng.below(files.len() as u64) as usize];
                        if let Ok(r) = src.inode_ref(ino) {
                            let off = rng.below(8) * 4096 + rng.below(500);
                            let len = 1 + rng.below(8000) as usize;
                            let byte = (rng.next() & 0xff) as u8;
                            let _ = src.write_at(r, off, &vec![byte; len]);
                        }
                    }
                    9 if !files.is_empty() => {
                        let ino = files[rng.below(files.len() as u64) as usize];
                        if let Ok(r) = src.inode_ref(ino) {
                            let _ = src.truncate(r, rng.below(32 * 1024));
                        }
                    }
                    10 if !files.is_empty() => {
                        let ino = files[rng.below(files.len() as u64) as usize];
                        if let Ok(r) = src.inode_ref(ino) {
                            let off = rng.below(5) * 4096;
                            let len = 1 + rng.below(8192);
                            let _ =
                                src.fallocate(r, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, off, len);
                        }
                    }
                    11 | 12 => {
                        let mut all: Vec<u64> = dirs.clone();
                        all.extend_from_slice(&files);
                        all.extend_from_slice(&specials);
                        let ino = all[rng.below(all.len() as u64) as usize];
                        if let Ok(r) = src.inode_ref(ino) {
                            let xn = xnames[rng.below(xnames.len() as u64) as usize];
                            if op == 11 {
                                let len = if rng.below(4) == 0 { 2048 } else { 16 };
                                let _ =
                                    src.set_xattr(r, xn, &vec![(rng.next() & 0xff) as u8; len], 0);
                            } else {
                                let _ = src.remove_xattr(r, xn);
                            }
                        }
                    }
                    13 => {
                        let all_ents: Vec<(u64, Vec<u8>, bool)> = names_in
                            .iter()
                            .flat_map(|(&d, list)| {
                                list.iter().map(move |(n, _, is_d)| (d, n.clone(), *is_d))
                            })
                            .collect();
                        if all_ents.len() >= 2 {
                            let (sd, sn, _) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                            let (dd, dn, _) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                            let sd_ref = src.inode_ref(*sd).unwrap();
                            let dd_ref = src.inode_ref(*dd).unwrap();
                            let flags = if rng.below(2) == 0 {
                                RENAME_EXCHANGE
                            } else {
                                0
                            };
                            if src.rename(sd_ref, sn, dd_ref, dn, flags).is_ok() {
                                rebuild_tracking(
                                    &mut src,
                                    &mut dirs,
                                    &mut files,
                                    &mut specials,
                                    &mut names_in,
                                );
                            }
                        }
                    }
                    _ => {
                        let all_ents: Vec<(u64, Vec<u8>, bool)> = names_in
                            .iter()
                            .flat_map(|(&d, list)| {
                                list.iter().map(move |(n, _, is_d)| (d, n.clone(), *is_d))
                            })
                            .collect();
                        if !all_ents.is_empty() {
                            let (d, n, is_d) = &all_ents[rng.below(all_ents.len() as u64) as usize];
                            let d_ref = src.inode_ref(*d).unwrap();
                            let ok = if *is_d {
                                src.rmdir(d_ref, n).is_ok()
                            } else {
                                src.unlink(d_ref, n).is_ok()
                            };
                            if ok {
                                rebuild_tracking(
                                    &mut src,
                                    &mut dirs,
                                    &mut files,
                                    &mut specials,
                                    &mut names_in,
                                );
                            }
                        }
                    }
                }
            }

            let snap_id = src
                .snapshot(format!("ms-{snap_idx}").as_bytes(), true)
                .unwrap();
            let lz4 = (snap_idx as u64 ^ seed_idx) & 1 == 0;
            let (s_max, _) = send_stepwise(&mut src, snap_id, prev, lz4, usize::MAX);
            let (s_4k, _) = send_stepwise(&mut src, snap_id, prev, lz4, 4096);
            let (s_1, _) = send_stepwise(&mut src, snap_id, prev, lz4, 1);
            assert_eq!(
                s_4k, s_max,
                "seed={seed_idx} snap={snap_idx}: budget 4096 != usize::MAX"
            );
            assert_eq!(
                s_1, s_max,
                "seed={seed_idx} snap={snap_idx}: budget 1 != usize::MAX"
            );
            prev = Some(snap_id);
        }
    }
}

#[test]
fn send_stepwise_interleaved_with_writes_snapshots_commits_and_reclaim() {
    for (mode_label, durability) in [
        ("per-call", Durability::PerCall),
        (
            "batched",
            Durability::Batched {
                max_dirty_nodes: 64,
            },
        ),
    ] {
        let mut src = Volume::format_features(
            MemoryDisk::new(16_384),
            SRC_UUID,
            SRC_HKEY,
            (10_000, 0),
            2048,
            WITH_LZ4 | WITH_INLINE,
        )
        .unwrap();
        src.set_durability(durability).unwrap();

        // Populate a non-trivial tree with multi-chunk (>64 KiB) files,
        // compressed files, inline files, dirs, symlinks, hardlinks, xattrs.
        let root = src.root().unwrap();
        let d1 = src.mkdir(root, b"d1", 0o755).unwrap();
        let d2 = src.mkdir(d1, b"d2", 0o750).unwrap();
        let big = src.create(d1, b"big.bin", 0o644).unwrap();
        let big_payload: Vec<u8> = (0..180 * 1024)
            .map(|i| ((i * 29 + 7) & 0xff) as u8)
            .collect();
        src.write_at(big, 0, &big_payload).unwrap();
        src.set_xattr(big, b"user.a", b"val-a", 0).unwrap();
        src.set_xattr(big, b"nex.big", &[0x5bu8; 6000], 0).unwrap();
        let comp = src.create(d2, b"comp.bin", 0o644).unwrap();
        src.set_compression(comp, true).unwrap();
        src.write_at(comp, 0, &vec![0x77u8; 96 * 1024]).unwrap();
        let tiny = src.create(root, b"tiny.txt", 0o644).unwrap();
        src.write_at(tiny, 0, b"inline-v1").unwrap();
        src.link(tiny, d2, b"tiny-hl").unwrap();
        src.symlink(root, b"sym", b"d1/big.bin").unwrap();

        let s1 = src.snapshot(b"s1", true).unwrap();

        // Mutate for s2.
        src.write_at(big, 65_536, &[0xeeu8; 70_000]).unwrap();
        src.fallocate(big, FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE, 0, 8192)
            .unwrap();
        src.write_at(tiny, 0, b"inline-v2-longer").unwrap();
        src.set_xattr(big, b"user.a", b"val-a2", 0).unwrap();
        src.remove_xattr(big, b"nex.big").unwrap();
        let added = src.create(d2, b"added", 0o600).unwrap();
        src.write_at(added, 0, &[0x33u8; 40_000]).unwrap();
        let s2 = src.snapshot(b"s2", true).unwrap();

        // Capture reference uninterrupted streams before heavy interleaved churn.
        let ref_full = send_to_vec(&mut src, s1, None, false);
        let ref_inc = send_to_vec(&mut src, s2, Some(s1), true);

        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut tick = 20_000u64;
        let mut temp_snaps: Vec<u64> = Vec::new();
        let mut live_files: Vec<Vec<u8>> = Vec::new();
        let mut snap_seq = 0u64;

        let mut run_interleaved = |snap: u64, parent: Option<u64>, lz4: bool, budget: usize| {
            let mut cur = src
                .send_begin(snap, parent, &SendOptions::new().with_lz4(lz4))
                .unwrap();
            let mut out = Vec::new();
            let mut step = 0usize;
            loop {
                let done = src.send_step(&mut cur, &mut out, budget).unwrap();
                step += 1;
                if done {
                    break;
                }
                // Interleave mutations on the WRITABLE source subvolume, unrelated
                // snapshots, deletes, commits, and reclamation between every step!
                tick += 1;
                src.set_now((tick, 0)).unwrap();
                let r = src.root().unwrap();
                let fname = format!("churn_{step}_{:x}", rng.next() & 0xffff).into_bytes();
                match rng.below(5) {
                    0 | 1 => {
                        if let Ok(f) = src.create(r, &fname, 0o644) {
                            let data =
                                vec![(rng.next() & 0xff) as u8; 1024 + rng.below(12_000) as usize];
                            let _ = src.write_at(f, 0, &data);
                            live_files.push(fname);
                        }
                    }
                    2 if !live_files.is_empty() => {
                        let idx = rng.below(live_files.len() as u64) as usize;
                        let old = live_files[idx].clone();
                        if src.rename(r, &old, r, &fname, 0).is_ok() {
                            live_files[idx] = fname;
                        }
                    }
                    3 if !live_files.is_empty() => {
                        let idx = rng.below(live_files.len() as u64) as usize;
                        let old = live_files.swap_remove(idx);
                        let _ = src.unlink(r, &old);
                    }
                    _ => {
                        // Also overwrite a file shared with s1/s2 to exercise CoW.
                        if let Ok(d) = src.lookup(r, b"d1")
                            && let Ok(bf) = src.lookup(d, b"big.bin")
                        {
                            let off = rng.below(20) * 4096;
                            let _ = src.write_at(bf, off, &[0x99u8; 4096]);
                        }
                    }
                }
                if step.is_multiple_of(3) {
                    snap_seq += 1;
                    if let Ok(tid) = src.snapshot(format!("tmp-{snap_seq}").as_bytes(), true) {
                        temp_snaps.push(tid);
                    }
                    if temp_snaps.len() > 2 {
                        let victim = temp_snaps.remove(0);
                        src.delete_subvol(victim).unwrap();
                    }
                }
                if step.is_multiple_of(4) {
                    let _ = src.commit_batch();
                    let _ = src.reclaim(16);
                }
            }
            assert!(
                step >= 4,
                "{mode_label}: expected multiple interleaved steps"
            );
            src.send_end(cur);
            out
        };

        let interleaved_full = run_interleaved(s1, None, false, 4096);
        // The lz4 incremental stream is ~1.7 KiB: a small budget keeps it multi-step.
        let interleaved_inc = run_interleaved(s2, Some(s1), true, 128);

        assert_eq!(
            interleaved_full, ref_full,
            "{mode_label}: interleaved full send differed from uninterrupted send"
        );
        assert_eq!(
            interleaved_inc, ref_inc,
            "{mode_label}: interleaved incremental send differed from uninterrupted send"
        );

        // Receive both into a fresh destination and verify full equality + fsck.
        let mut dst = Volume::format_with(
            MemoryDisk::new(16_384),
            DST_UUID,
            DST_HKEY,
            (30_000, 0),
            2048,
        )
        .unwrap();
        let d_s1 = receive_from_slice(&mut dst, &interleaved_full, None).unwrap();
        assert_subvols_equal(&mut src, s1, &mut dst, d_s1, mode_label);
        let d_s2 = receive_from_slice(&mut dst, &interleaved_inc, None).unwrap();
        assert_subvols_equal(&mut src, s2, &mut dst, d_s2, mode_label);

        src.sync().unwrap();
        let sr = src.check();
        assert!(sr.ok(), "{mode_label}: src fsck failed: {:#?}", sr.problems);
    }
}

#[test]
fn send_cursor_pins_snapshot_and_parent_until_send_end() {
    let mut v =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[0x11u8; 32 * 1024]).unwrap();
    let s1 = v.snapshot(b"s1", true).unwrap();
    v.write_at(f, 0, &[0x22u8; 32 * 1024]).unwrap();
    let s2 = v.snapshot(b"s2", true).unwrap();
    let s_other = v.snapshot(b"other", true).unwrap();
    let s_self = v.snapshot(b"self", true).unwrap();

    let opts = SendOptions::new();
    let mut cur1 = v.send_begin(s2, Some(s1), &opts).unwrap();
    assert!(v.is_subvol_pinned(s1));
    assert!(v.is_subvol_pinned(s2));
    assert!(!v.is_subvol_pinned(s_other));

    // Pinned snapshot and parent cannot be deleted while cursor is live.
    assert_eq!(v.delete_subvol(s1), Err(NxfsError::Invalid));
    assert_eq!(v.delete_subvol(s2), Err(NxfsError::Invalid));
    // Unrelated snapshot can still be deleted.
    v.delete_subvol(s_other).unwrap();

    // Overlapping second cursor pins s2 again (refcount = 2).
    let cur2 = v.send_begin(s2, None, &opts).unwrap();
    let mut sink = Vec::new();
    assert!(!v.send_step(&mut cur1, &mut sink, 1024).unwrap());
    assert_eq!(v.delete_subvol(s1), Err(NxfsError::Invalid));
    assert_eq!(v.delete_subvol(s2), Err(NxfsError::Invalid));

    // Finishing and ending cur1 unpins s1 completely, while s2 stays pinned by cur2.
    while !v.send_step(&mut cur1, &mut sink, 4096).unwrap() {}
    v.send_end(cur1);
    assert!(!v.is_subvol_pinned(s1));
    assert!(v.is_subvol_pinned(s2));
    v.delete_subvol(s1).unwrap();
    assert_eq!(v.delete_subvol(s2), Err(NxfsError::Invalid));

    // Aborting cur2 early and calling send_end unpins s2 so deletion succeeds.
    v.send_end(cur2);
    assert!(!v.is_subvol_pinned(s2));
    v.delete_subvol(s2).unwrap();

    // Self-parent cursor pins s_self twice and releases both on send_end.
    let cur3 = v.send_begin(s_self, Some(s_self), &opts).unwrap();
    assert_eq!(v.delete_subvol(s_self), Err(NxfsError::Invalid));
    v.send_end(cur3);
    assert!(!v.is_subvol_pinned(s_self));
    v.delete_subvol(s_self).unwrap();

    let rep = v.check();
    assert!(
        rep.ok(),
        "fsck after pin/unpin deletes: {:#?}",
        rep.problems
    );
}

/// A step that fails leaves the cursor failed: a retry must not report a
/// truncated stream as complete.
#[test]
fn send_step_error_is_sticky() {
    struct FailAfter(usize);
    impl super::send::StreamSink for FailAfter {
        fn write_all(&mut self, buf: &[u8]) -> crate::error::Result<()> {
            if buf.len() > self.0 {
                return Err(NxfsError::Io);
            }
            self.0 -= buf.len();
            Ok(())
        }
    }
    let mut v =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[0x11u8; 64 * 1024]).unwrap();
    let s1 = v.snapshot(b"s1", true).unwrap();
    let mut cur = v.send_begin(s1, None, &SendOptions::new()).unwrap();
    let mut sink = FailAfter(200);
    let mut saw_err = false;
    for _ in 0..100 {
        match v.send_step(&mut cur, &mut sink, 64) {
            Ok(false) => continue,
            Ok(true) => panic!("send finished despite a failing sink"),
            Err(_) => {
                saw_err = true;
                break;
            }
        }
    }
    assert!(saw_err);
    let mut good = Vec::new();
    assert_eq!(
        v.send_step(&mut cur, &mut good, usize::MAX),
        Err(NxfsError::Invalid)
    );
    assert_eq!(v.send_step(&mut cur, &mut good, 1), Err(NxfsError::Invalid));
    assert!(good.is_empty());
    v.send_end(cur);
    assert!(!v.is_subvol_pinned(s1));
}

/// Two copies of one volume (an image copied or restored from a backup) keep
/// the volume uuid and go on with the same subvolume ids and generations.
/// Their snapshots must not be taken for each other: an incremental stream of
/// one copy does not apply to the base received from the other.
#[test]
fn snapshots_of_two_copies_of_a_volume_are_not_mixed_up() {
    let mut v =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let disk = v.unmount().unwrap();
    let mut copies = [(5000, 1), (5000, 2)].map(|now| {
        let mut c = Volume::mount(disk.clone(), false, now).unwrap();
        c.write_at(f, 0, alloc::format!("copy {}", now.1).as_bytes())
            .unwrap();
        let base = c.snapshot(b"base", true).unwrap();
        (c, base)
    });
    let mut dst =
        Volume::format_with(MemoryDisk::new(8192), [9; 16], SRC_HKEY, (1000, 0), 1024).unwrap();
    let [(a, base_a), (b, base_b)] = &mut copies;
    assert_eq!(base_a, base_b, "same id in both copies");
    let full = send_to_vec(a, *base_a, None, false);
    receive_from_slice(&mut dst, &full, None).unwrap();
    for (c, base, ok) in [(b, base_b, false), (a, base_a, true)] {
        c.set_xattr(f, b"user.k", b"v", 0).unwrap();
        let next = c.snapshot(b"next", true).unwrap();
        let inc = send_to_vec(c, next, Some(*base), false);
        let r = receive_from_slice(&mut dst, &inc, None);
        assert_eq!(r.is_ok(), ok, "{r:?}");
    }
    assert!(dst.check().ok());
}

/// A subvolume that counts as encrypted by one item is no parent: another copy is taken,
/// and without one nothing is changed.
#[test]
fn what_counts_as_encrypted_is_no_base() {
    let mut src =
        Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024).unwrap();
    let root = src.root().unwrap();
    src.create(root, b"a", 0o644).unwrap();
    let s1 = src.snapshot(b"s1", true).unwrap();
    src.create(root, b"b", 0o644).unwrap();
    let s2 = src.snapshot(b"s2", true).unwrap();
    let full = send_to_vec(&mut src, s1, None, false);
    let next = send_to_vec(&mut src, s2, Some(s1), false);
    for copies in [1, 2] {
        let mut dst =
            Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (1000, 0), 1024)
                .unwrap();
        let first = receive_from_slice(&mut dst, &full, Some(b"one")).unwrap();
        if copies == 2 {
            receive_from_slice(&mut dst, &full, Some(b"two")).unwrap();
        }
        super::crypt_store_tests::tamper(&mut dst, |v| {
            let k = Key::new(first, super::format::T_CRYPT_ROOT, 0);
            v.store.insert(ROOT_TREE, k, &[0; 64]).unwrap();
        });
        let before = dst.store.committed.generation;
        let r = receive_from_slice(&mut dst, &next, None);
        if copies == 2 {
            r.unwrap();
        } else {
            assert_eq!(r, Err(NxfsError::NotFound));
            assert_eq!(dst.store.committed.generation, before);
        }
    }
}

/// A repair changed a snapshot: what was lost in it would be missing in every
/// copy made from it, so no incremental stream starts from it any more, on either
/// side. Untouched snapshots go on as before.
#[test]
fn a_repaired_snapshot_is_no_base() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Hurt {
        Leaf,
        Name,
        Checksum,
        Nothing,
    }
    let salvage = RepairOptions {
        salvage: true,
        ..RepairOptions::default()
    };
    let trust = RepairOptions {
        trust_data: true,
        ..RepairOptions::default()
    };
    for hurt in [Hurt::Leaf, Hurt::Name, Hurt::Checksum, Hurt::Nothing] {
        for sender in [false, true] {
            let ctx = format!("{hurt:?}, on the sender: {sender}");
            let mut src =
                Volume::format_with(MemoryDisk::new(8192), SRC_UUID, SRC_HKEY, (1000, 0), 1024)
                    .unwrap();
            let f = super::repair_lost_tests::scattered(&mut src, "database", 300);
            let root = src.root().unwrap();
            let day = |v: &mut Volume<MemoryDisk>, n: u8| {
                v.create(root, format!("note{n}").as_bytes(), 0o644)
                    .unwrap();
                v.snapshot(format!("day{n}").as_bytes(), true).unwrap()
            };
            let s1 = day(&mut src, 1);
            let mut dst =
                Volume::format_with(MemoryDisk::new(8192), DST_UUID, DST_HKEY, (1000, 0), 1024)
                    .unwrap();
            let full = send_to_vec(&mut src, s1, None, false);
            let r1 = receive_from_slice(&mut dst, &full, None).unwrap();
            // All blocks get new ones, so that only `s1` has the old leaves.
            src.setattr(f, Some(0o600), None, None, None, None).unwrap();
            for i in 0..300u64 {
                src.write_at(f, 2 * i * BLOCK as u64, &[7; BLOCK]).unwrap();
            }
            let s2 = day(&mut src, 2);
            let before = send_to_vec(&mut src, s2, Some(s1), false);

            let (v, id) = if sender {
                (&mut src, s1)
            } else {
                (&mut dst, r1)
            };
            let all = v.store.range(id, Key::MIN, Key::MAX, usize::MAX).unwrap();
            let name = |v: &[u8]| super::fs::decode_index(v).is_ok_and(|e| e.2 == b"note1");
            let mut opts = RepairOptions::default();
            let disk = match hurt {
                Hurt::Leaf => {
                    let leaf = super::repair_lost_tests::extent_leaves(v, id, f.ino)[0].0;
                    let mut d = v.store.dev.clone();
                    d.write_block(leaf, &[0; BLOCK]).unwrap();
                    opts = salvage;
                    d
                }
                Hurt::Name => {
                    // The inode of the note is lost.
                    let index = |(k, v): &&(Key, Vec<u8>)| k.ty == T_DIR_INDEX && name(v);
                    let ino = super::fs::decode_index(&all.iter().find(index).unwrap().1)
                        .unwrap()
                        .0;
                    v.store.begin().unwrap();
                    assert!(v.store.delete(id, &Key::new(ino, T_INODE, 0)).unwrap());
                    v.store.commit((1, 0)).unwrap();
                    opts = salvage;
                    v.store.dev.clone()
                }
                Hurt::Checksum => {
                    let e = all.iter().find(|(k, _)| k.ty == T_EXTENT_DATA).unwrap();
                    let b = super::fs::FileExtent::decode(&e.1).unwrap().disk_start;
                    v.store.begin().unwrap();
                    v.store.csum_clear(b, 1).unwrap();
                    v.store.commit((1, 0)).unwrap();
                    opts = trust;
                    v.store.dev.clone()
                }
                Hurt::Nothing => v.store.dev.clone(),
            };
            *v = Volume::mount(disk, false, (2000, 0)).unwrap();
            let log = v.repair(opts).unwrap();
            assert_eq!(log.after.ok(), hurt != Hurt::Leaf, "{ctx}: {log:#?}");
            let told = log
                .actions
                .iter()
                .any(|a| a.contains("new identity") && a.contains(&format!("(subvolume {id})")));
            assert_eq!(told, hurt != Hurt::Nothing, "{ctx}: {log:#?}");

            // Streams made before and after the repair.
            let after = send_to_vec(&mut src, s2, Some(s1), false);
            let whole = send_to_vec(&mut src, s2, None, false);
            for (inc, stale) in [(&after, true), (&before, !sender)] {
                let r = receive_from_slice(&mut dst, inc, Some(b"inc"));
                if stale && hurt != Hurt::Nothing {
                    assert_eq!(r, Err(NxfsError::NotFound), "{ctx}");
                    continue;
                }
                let id = r.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                let (a, b) = (capture_subvol(&mut src, s2), capture_subvol(&mut dst, id));
                assert_eq!(a, b, "{ctx}");
                dst.delete_subvol(id).unwrap();
                dst.reclaim(u64::MAX).unwrap();
            }
            // A full one always works, and the chain goes on from there. (What
            // stands for lost data goes with the snapshot.)
            let v = if sender { &mut src } else { &mut dst };
            v.delete_subvol(id).unwrap();
            v.reclaim(u64::MAX).unwrap();
            let r2 = receive_from_slice(&mut dst, &whole, None).unwrap();
            assert_subvols_equal(&mut src, s2, &mut dst, r2, &ctx);
            let s3 = day(&mut src, 3);
            let inc = send_to_vec(&mut src, s3, Some(s2), false);
            let r3 = receive_from_slice(&mut dst, &inc, None).unwrap();
            assert_subvols_equal(&mut src, s3, &mut dst, r3, &ctx);
        }
    }
}

#[test]
fn numbers_in_names_are_decimal() {
    for n in [0, 7, 10, 256, 1 << 40, u64::MAX] {
        assert_eq!(
            super::send::with_number("subvolume-", n),
            format!("subvolume-{n}")
        );
    }
}
