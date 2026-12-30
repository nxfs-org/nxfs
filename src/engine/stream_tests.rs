// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The stream against its text (docs/v1/STREAM.md): what a later version may put into
//! one, what a receiver keeps, and what a sender must not leave out in silence.

use alloc::string::String;
use alloc::vec::Vec;

use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::relink::change_slots;
use super::send::stream::StreamWriter;
use super::send::*;
use super::send_tests::{assert_subvols_equal, receive_from_slice, send_to_vec};
use crate::error::NxfsError;
use crate::format::items::subvol::{SubvolMut, SubvolRef};
use crate::format::stream::HeaderRef;
use crate::format::{END_INODE, MAX_GENERATION};
use crate::storage::{BlockDevice, MemoryDisk};

type Vol = Volume<MemoryDisk>;

const TOTAL: usize = 8192;

/// One record: type, flags, fixed part, and what follows it.
type Raw = (u16, u16, Vec<u8>, Vec<u8>);

fn records(stream: &[u8]) -> Vec<Raw> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < stream.len() {
        let len = get_u32(stream, at + 4) as usize;
        let fixed = usize::from(get_u16(stream, at + 8));
        let payload = &stream[at + RECORD_HEADER_LEN..][..len];
        out.push((
            get_u16(stream, at),
            get_u16(stream, at + 2),
            payload[..fixed].to_vec(),
            payload[fixed..].to_vec(),
        ));
        at += RECORD_HEADER_LEN + len + RECORD_CRC_LEN;
    }
    assert_eq!(out.last().unwrap().0, REC_END);
    out
}

/// A stream with right CRCs and a right `END`, whose fixed part gets `tail`.
fn stream_of(records: &[Raw], tail: &[u8]) -> Vec<u8> {
    let records = records.iter().filter(|r| r.0 != REC_END);
    let mut raw = Vec::new();
    let mut w = StreamWriter::new(&mut raw, false);
    for (ty, flags, fixed, rest) in records {
        w.write_raw(*ty, *flags, fixed, &[rest]).unwrap();
    }
    let end = w.finish_in_place().unwrap();
    let mut fixed = Vec::new();
    fixed.extend_from_slice(&end.record_count.to_le_bytes());
    fixed.extend_from_slice(&end.total_payload_bytes.to_le_bytes());
    fixed.extend_from_slice(&end.chained_crc.to_le_bytes());
    fixed.extend_from_slice(&[0; 4]);
    fixed.extend_from_slice(tail);
    raw.truncate(raw.len() - RECORD_HEADER_LEN - 24 - RECORD_CRC_LEN);
    StreamWriter::new(&mut raw, false)
        .write_raw(REC_END, 0, &fixed, &[])
        .unwrap();
    raw
}

/// A volume with two snapshots, between which something of each kind has changed.
fn source() -> (Vol, u64, u64) {
    let mut v = vol(TOTAL, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let a = v.create(d, b"a", 0o644).unwrap();
    v.write_at(a, 0, &[1; 3 * BLOCK]).unwrap();
    v.set_xattr(a, b"user.x", b"1", 0).unwrap();
    v.set_xattr(a, b"user.gone", b"1", 0).unwrap();
    let gone = v.create(root, b"gone", 0o644).unwrap();
    v.write_at(gone, 0, b"g").unwrap();
    v.symlink(root, b"s", b"d/a").unwrap();
    let one = v.snapshot(b"one", true).unwrap();
    v.unlink(root, b"gone").unwrap();
    v.truncate(a, 5000).unwrap();
    v.remove_xattr(a, b"user.gone").unwrap();
    v.set_xattr(d, b"user.y", &[7; 3000], 0).unwrap();
    let b = v.create(root, b"b", 0o600).unwrap();
    v.write_at(b, 5 * BLOCK as u64, &[2; 100]).unwrap();
    let two = v.snapshot(b"two", true).unwrap();
    clean(&mut v);
    (v, one, two)
}

fn all_blocks(v: &Vol) -> Vec<[u8; BLOCK]> {
    let mut out = alloc::vec![[0; BLOCK]; TOTAL];
    for (i, b) in out.iter_mut().enumerate() {
        v.store.dev.read_block(i as u64, b).unwrap();
    }
    out
}

/// Refused, and not a byte of the volume is another one.
fn refused_at_once(v: &mut Vol, stream: &[u8], e: NxfsError, ctx: &str) {
    let before = all_blocks(v);
    assert_eq!(receive_from_slice(v, stream, None), Err(e), "{ctx}");
    assert!(before == all_blocks(v), "{ctx}: the volume was changed");
}

/// Refused on the way: nothing of it can be seen.
fn refused(v: &mut Vol, stream: &[u8], e: NxfsError, ctx: &str) {
    let before = v.list_subvols().unwrap();
    assert_eq!(receive_from_slice(v, stream, None), Err(e), "{ctx}");
    assert_eq!(v.list_subvols().unwrap(), before, "{ctx}");
    clean(v);
}

#[test]
fn longer_records_and_optional_ones_are_received() {
    let (mut src, one, two) = source();
    let mut dst = vol(TOTAL, 1024);
    for (snap, parent) in [(one, None), (two, Some(one))] {
        let mut rs = records(&send_to_vec(&mut src, snap, parent, true));
        for (i, r) in rs.iter_mut().enumerate() {
            r.2.extend_from_slice(&[0xe5; 9][..i % 9 + 1]);
        }
        for at in [2, 5, rs.len() - 1] {
            rs.insert(at, (900, FLAG_OPTIONAL, b"new".to_vec(), Vec::new()));
        }
        let stream = stream_of(&rs, b"later");
        let mut from = stream.as_slice();
        let mut reader = StreamReader::new(&mut from);
        let id = dst
            .receive_from(&mut reader, &ReceiveOptions::new())
            .unwrap();
        assert_eq!(reader.skipped_optional(), 3);
        assert_subvols_equal(&mut src, snap, &mut dst, id, "longer");
    }
}

#[test]
fn a_shorter_fixed_part_is_damage() {
    let (mut src, one, two) = source();
    let mut dst = vol(TOTAL, 1024);
    receive_from_slice(&mut dst, &send_to_vec(&mut src, one, None, false), None).unwrap();
    let rs = records(&send_to_vec(&mut src, two, Some(one), false));
    let mut kinds = 0;
    for i in 0..rs.len() - 1 {
        if rs[..i].iter().any(|r| r.0 == rs[i].0) {
            continue;
        }
        kinds += 1;
        let mut bad = rs.clone();
        let last = bad[i].2.pop().unwrap();
        bad[i].3.insert(0, last);
        let ctx = alloc::format!("record {}", rs[i].0);
        refused(&mut dst, &stream_of(&bad, b""), NxfsError::Corrupted, &ctx);
    }
    assert!(kinds >= 10, "{kinds}");
}

#[test]
fn what_a_receiver_must_know_is_refused() {
    let (mut src, one, _) = source();
    let mut dst = vol(TOTAL, 1024);
    let rs = records(&send_to_vec(&mut src, one, None, false));

    let mut feature = rs.clone();
    feature[0].2[10] = 2;
    feature[0].3 = b"\x05first\x06second".to_vec();
    let stream = stream_of(&feature, b"");
    refused_at_once(&mut dst, &stream, NxfsError::NotSupported, "features");
    let mut from = stream.as_slice();
    let mut reader = StreamReader::new(&mut from);
    assert_eq!(reader.next_record(), Err(NxfsError::NotSupported));
    assert_eq!(reader.unknown_features(), ["first", "second"]);

    // (Of a later version, only the first 10 bytes are known.)
    let mut version = rs.clone();
    version[0].2 = b"NXFSSEND\x02\x00???".to_vec();
    let stream = stream_of(&version, b"");
    refused_at_once(&mut dst, &stream, NxfsError::NotSupported, "version");

    for at in [2, rs.len() - 1] {
        let mut record = rs.clone();
        record.insert(at, (900, 0, b"new".to_vec(), Vec::new()));
        let stream = stream_of(&record, b"");
        refused(&mut dst, &stream, NxfsError::NotSupported, "record");
        let mut flag = rs.clone();
        flag[at - 1].1 |= 1 << 3;
        let stream = stream_of(&flag, b"");
        let ctx = "flag of a record";
        refused(&mut dst, &stream, NxfsError::NotSupported, ctx);
    }
    // A flag of an inode without which nobody can understand what is in it.
    let of_inodes = (0..rs.len()).filter(|&i| rs[i].0 == REC_INODE);
    for i in of_inodes {
        let mut flag = rs.clone();
        flag[i].2[32 + 4] = 1;
        let stream = stream_of(&flag, b"");
        let ctx = "flag of an inode";
        refused(&mut dst, &stream, NxfsError::NotSupported, ctx);
    }
    receive_from_slice(&mut dst, &stream_of(&rs, b""), None).unwrap();
}

#[test]
fn numbers_out_of_their_range_change_nothing() {
    let (mut src, one, _) = source();
    let mut dst = vol(TOTAL, 1024);
    let rs = records(&send_to_vec(&mut src, one, None, false));
    let mut bad: Vec<(&str, usize, usize, u64)> = Vec::new();
    for n in [0, 256, END_INODE + 1] {
        bad.push(("next inode", 1, 0, n));
    }
    for n in [0, MAX_GENERATION + 1, u64::MAX] {
        bad.push(("number of birth", 0, 48, n));
    }
    for n in [1, MAX_GENERATION] {
        bad.push(("birth of no parent", 0, 72, n));
    }
    bad.push(("uuid without a birth", 0, 56, 5));
    bad.push(("nanoseconds", 1, 16, 1_000_000_000 | 3 << 32));
    for (what, record, off, n) in bad {
        let mut r = rs.clone();
        put_u64(&mut r[record].2, off, n);
        let ctx = alloc::format!("{what} {n}");
        refused_at_once(&mut dst, &stream_of(&r, b""), NxfsError::Corrupted, &ctx);
    }
    let mut r = rs.clone();
    put_u64(&mut r[1].2, 0, END_INODE);
    let id = receive_from_slice(&mut dst, &stream_of(&r, b""), None).unwrap();
    assert_eq!(dst.subvol_item(id).unwrap().next_ino, END_INODE);
    clean(&mut dst);
}

/// Two snapshots of one origin can get inodes with the same numbers, and in one commit
/// with the same generation as well (here a subvolume is changed with a commit, so the
/// test does it). All that differs is sent for the inode that is there.
#[test]
fn siblings_with_equal_numbers_are_told_apart() {
    let mut src = vol(TOTAL, 1024);
    let base = src.snapshot(b"base", true).unwrap();
    let mut left = src.snapshot(b"left", false).unwrap();
    let mut right = src.snapshot(b"right", false).unwrap();
    for (id, n) in [(left, 1), (right, 2)] {
        src.select_subvol(id).unwrap();
        let root = src.root().unwrap();
        let long = [b'0' + n; 3000];
        src.symlink(root, b"short", &long[..7]).unwrap();
        src.symlink(root, b"long", &long).unwrap();
        // One has its target in a block, the other one in the item, and the reverse.
        let len = |a| if n == a { 3000 } else { 9 };
        src.symlink(root, b"out", &long[..len(1)]).unwrap();
        src.symlink(root, b"in", &long[..len(2)]).unwrap();
        let mode = S_IFCHR | 0o600;
        src.mknod(root, b"dev", mode, u64::from(n)).unwrap();
        let f = src.create(root, b"file", 0o644).unwrap();
        src.write_at(f, 0, &long).unwrap();
        src.set_xattr(f, b"user.n", &[n], 0).unwrap();
    }
    for id in [&mut left, &mut right] {
        src.select_subvol(*id).unwrap();
        let next_ino = src.subvol_item(*id).unwrap().next_ino;
        tamper(&mut src, |v| {
            for ino in ROOT_INO + 1..next_ino {
                let mut i = v.inode(ino).unwrap();
                i.generation = 3;
                v.put_inode(ino, &mut i).unwrap();
            }
        });
        let name = alloc::format!("of-{id}");
        *id = src.snapshot(name.as_bytes(), true).unwrap();
    }
    for (one, two) in [(left, right), (right, left)] {
        let mut dst = vol(TOTAL, 1024);
        for (snap, parent) in [(base, None), (one, Some(base)), (two, Some(one))] {
            let stream = send_to_vec(&mut src, snap, parent, false);
            let id = receive_from_slice(&mut dst, &stream, None).unwrap();
            assert_subvols_equal(&mut src, snap, &mut dst, id, "sibling");
            clean(&mut dst);
        }
    }
}

/// Unknown flags of an inode, and the project number, go with the file.
#[test]
fn a_copy_has_what_has_no_effect_here() {
    let (mut src, _, _) = source();
    let root = src.root().unwrap();
    let d = src.lookup(root, b"d").unwrap();
    let a = src.lookup(d, b"a").unwrap();
    let s = src.lookup(root, b"s").unwrap();
    let set = |src: &mut Vol, n: u64| {
        for (ino, flags) in [
            (ROOT_INO, 1 << 31),
            (d.ino, INODE_COMPRESS | n),
            (a.ino, 1 << 20 | n),
            (s.ino, INODE_COMPRESS),
        ] {
            tamper(src, |v| {
                let mut i = v.inode(ino).unwrap();
                (i.flags, i.project) = (flags, n as u32 + ino as u32);
                v.put_inode(ino, &mut i).unwrap();
            });
        }
    };
    set(&mut src, 1);
    let one = src.snapshot(b"1", true).unwrap();
    set(&mut src, 2);
    let two = src.snapshot(b"2", true).unwrap();
    let mut dst = vol(TOTAL, 1024);
    for (snap, parent) in [(one, None), (two, Some(one))] {
        let stream = send_to_vec(&mut src, snap, parent, false);
        let id = receive_from_slice(&mut dst, &stream, None).unwrap();
        assert_subvols_equal(&mut src, snap, &mut dst, id, "flags");
        dst.select_subvol(id).unwrap();
        let i = dst.inode(a.ino).unwrap();
        let n = 1 + u64::from(parent.is_some());
        assert_eq!((i.flags, i.project), (1 << 20 | n, (n + a.ino) as u32));
        dst.select_subvol(FIRST_SUBVOL).unwrap();
    }
}

/// An item that an old version may leave out is left out; any other stops the sender.
#[test]
fn a_sender_leaves_out_nothing_that_matters() {
    let (v, _, _) = source();
    let disk = v.into_dev();
    for (ty, right) in [(100, false), (150, false), (200, true)] {
        for later in [false, true] {
            let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
            let base = v.snapshot(b"base", true).unwrap();
            tamper(&mut v, |v| {
                let key = Key::new(ROOT_INO, ty, 0);
                v.store.insert(FIRST_SUBVOL, key, b"later").unwrap();
            });
            let snap = v.snapshot(b"snap", true).unwrap();
            let parent = later.then_some(base);
            let r = v.send(snap, parent, &SendOptions::new(), &mut Vec::new());
            let want = if right {
                None
            } else {
                Some(NxfsError::NotSupported)
            };
            assert_eq!(r.err(), want, "type {ty}, later {later}");
        }
    }
    let mut dev = disk;
    // (Where a slot has the features that only a reader may not know.)
    change_slots(&mut dev, TOTAL as u64, &|b| b[80] |= 1);
    let mut v = Volume::mount(dev, false, (5, 0)).unwrap();
    assert!(v.store.is_read_only());
    let one = v.list_subvols().unwrap();
    let one = one.iter().find(|s| s.name == b"one").unwrap().id;
    let r = v.send(one, None, &SendOptions::new(), &mut Vec::new());
    assert_eq!(r.err(), Some(NxfsError::NotSupported));
}

#[test]
fn a_basic_copy_can_be_read_by_small_readers() {
    let options = WITH_LZ4 | WITH_INLINE;
    let disk = MemoryDisk::new(TOTAL);
    let mut src = Volume::format_features(disk, [1; 16], [2; 16], (1, 0), 1024, options).unwrap();
    let root = src.root().unwrap();
    let f = src.create(root, b"kernel", 0o644).unwrap();
    src.set_compression(f, true).unwrap();
    src.write_at(f, 0, &[5; 100_000]).unwrap();
    let small = src.create(root, b"small", 0o644).unwrap();
    src.write_at(small, 0, b"small").unwrap();
    let one = src.snapshot(b"one", true).unwrap();
    src.write_at(f, 50_000, &[6; 100_000]).unwrap();
    src.write_at(small, 0, b"other").unwrap();
    let two = src.snapshot(b"two", true).unwrap();
    let full = send_to_vec(&mut src, one, None, true);
    let more = send_to_vec(&mut src, two, Some(one), true);

    for basic in [true, false] {
        let disk = MemoryDisk::new(TOTAL);
        let mut dst =
            Volume::format_features(disk, [3; 16], [4; 16], (1, 0), 1024, options).unwrap();
        let opts = ReceiveOptions::new().with_basic(basic);
        let a = dst.receive(&mut &full[..], &opts).unwrap();
        if !basic {
            let r = dst.receive(&mut &more[..], &opts.clone().with_basic(true));
            assert_eq!(r, Err(NxfsError::Invalid));
            // With a second copy of the parent the right one is taken.
            let again = opts.clone().with_basic(true).with_name(b"small".to_vec());
            let small = dst.receive(&mut &full[..], &again).unwrap();
            let again = again.with_name(b"small 2".to_vec());
            let small = [small, dst.receive(&mut &more[..], &again).unwrap()];
            for id in small {
                assert_eq!(
                    dst.subvol_item(id).unwrap().flags & SUBVOL_BASIC,
                    SUBVOL_BASIC
                );
            }
        }
        let b = dst.receive(&mut &more[..], &ReceiveOptions::new()).unwrap();
        for (id, snap) in [(a, one), (b, two)] {
            let flags = dst.subvol_item(id).unwrap().flags;
            assert_eq!(flags & SUBVOL_BASIC != 0, basic);
            assert_subvols_equal(&mut src, snap, &mut dst, id, "basic");
            let extents = dst.store.range(id, Key::MIN, Key::MAX, usize::MAX).unwrap();
            let plain = extents
                .iter()
                .filter(|(k, _)| k.ty == T_EXTENT_DATA)
                .all(|(_, v)| FileExtent::decode(v).unwrap().compression == 0);
            assert_eq!(plain, basic);
        }
        // The subvolume in use is written as before.
        let root = dst.root().unwrap();
        let f = dst.create(root, b"f", 0o644).unwrap();
        dst.write_at(f, 0, b"small").unwrap();
        let key = Key::new(f.ino, T_EXTENT_DATA, 0);
        let e = dst.store.get(FIRST_SUBVOL, &key).unwrap().unwrap();
        assert_eq!(FileExtent::decode(&e).unwrap().kind, EXT_INLINE);
    }
}

/// An item RECEIVED that says nothing stops no other receive.
#[test]
fn a_damaged_identity_is_no_parent() {
    let (mut src, one, two) = source();
    let mut dst = vol(TOTAL, 1024);
    let other = dst.snapshot(b"other", true).unwrap();
    let full = send_to_vec(&mut src, one, None, false);
    let id = receive_from_slice(&mut dst, &full, None).unwrap();
    assert!(other < id);
    tamper(&mut dst, |v| {
        let key = Key::new(other, T_RECEIVED, 0);
        v.store.insert(ROOT_TREE, key, b"junk").unwrap();
    });
    let more = send_to_vec(&mut src, two, Some(one), false);
    receive_from_slice(&mut dst, &more, None).unwrap();
    assert_eq!(dst.list_subvols().unwrap().len(), 4);
}

/// The first subvolume of a volume has no name, and a stream must have one.
#[test]
fn a_subvolume_without_a_name_gets_one() {
    let (mut src, _, _) = source();
    let key = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
    tamper(&mut src, |v| {
        let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
        let mut m = SubvolMut::over(&mut raw).unwrap();
        m.set_flags(SUBVOL_READ_ONLY);
        v.store.insert(ROOT_TREE, key, &raw).unwrap();
    });
    let stream = send_to_vec(&mut src, FIRST_SUBVOL, None, false);
    let mut dst = vol(TOTAL, 1024);
    let id = receive_from_slice(&mut dst, &stream, None).unwrap();
    let name = String::from_utf8(dst.subvol_item(id).unwrap().name).unwrap();
    assert_eq!(name, "subvolume-256");
}

/// With one of its two items lost, an entry still counts, and its file is not lost.
#[test]
fn a_folder_with_half_an_entry_is_not_empty() {
    for ty in [T_DIR_INDEX, T_DIR_HASH] {
        let mut v = vol(TOTAL, 1024);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        let f = v.create(d, b"precious", 0o644).unwrap();
        v.write_at(f, 0, &[7; 5000]).unwrap();
        let (from, to) = (Key::new(d.ino, ty, 0), Key::new(d.ino, ty + 1, 0));
        let found = v.store.range(FIRST_SUBVOL, from, to, 9).unwrap();
        assert_eq!(found.len(), 1);
        tamper(&mut v, |v| {
            assert!(v.store.delete(FIRST_SUBVOL, &found[0].0).unwrap());
        });
        assert_eq!(v.rmdir(root, b"d"), Err(NxfsError::NotEmp));
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok() && log.lost.is_empty(), "{log:#?}");
        let f = v.lookup(d, b"precious").unwrap();
        assert_eq!(v.getattr(f).unwrap().size, 5000);
    }
}

/// The header has the program version as text of a fixed size.
#[test]
fn a_long_program_version_is_cut() {
    let (mut src, one, _) = source();
    let rs = records(&send_to_vec(&mut src, one, None, false));
    assert_eq!(rs[0].2.len(), HeaderRef::LEN);
    let mut from = &stream_of(&rs, b"")[..];
    let Some(Record::Header(mut h)) = StreamReader::new(&mut from).next_record().unwrap() else {
        panic!("no header");
    };
    assert_eq!(h.engine_version, env!("CARGO_PKG_VERSION"));
    h.engine_version = "1.0.0-alpha.1+0123456789\u{e4}".into();
    let mut raw = Vec::new();
    let mut w = StreamWriter::new(&mut raw, false);
    w.write_record(&Record::Header(h.clone())).unwrap();
    let mut from = raw.as_slice();
    let got = StreamReader::new(&mut from).next_record().unwrap();
    h.engine_version.truncate(24);
    assert_eq!(got, Some(Record::Header(h)));
}

#[test]
fn a_stream_begins_with_its_header() {
    let (mut src, one, _) = source();
    let stream = send_to_vec(&mut src, one, None, false);
    let mut dst = vol(TOTAL, 1024);
    for at in [0, 1] {
        let mut rs = records(&stream);
        rs.insert(at, (900, FLAG_OPTIONAL, b"new".to_vec(), Vec::new()));
        let stream = stream_of(&rs, b"");
        refused_at_once(&mut dst, &stream, NxfsError::Corrupted, "not the first");
    }
}

/// Like every snapshot, a copy made on top of another one keeps what a later version has
/// put into the item of its origin.
#[test]
fn a_copy_on_a_parent_keeps_what_a_later_version_wrote() {
    let (mut src, one, two) = source();
    let mut dst = vol(TOTAL, 1024);
    let stream = send_to_vec(&mut src, one, None, false);
    let base = receive_from_slice(&mut dst, &stream, None).unwrap();
    let key = |id| Key::new(id, T_SUBVOL, 0);
    let fixed = SubvolRef::LEN;
    tamper(&mut dst, |v| {
        let raw = v.store.get(ROOT_TREE, &key(base)).unwrap().unwrap();
        let mut raw = [&raw[..fixed], &[0xe5; 12], &raw[fixed..]].concat();
        let mut m = SubvolMut::over(&mut raw).unwrap();
        m.set_fixed_len(fixed as u16 + 12);
        let flags = SubvolRef::over(&raw).unwrap().flags();
        SubvolMut::over(&mut raw)
            .unwrap()
            .set_flags(flags | 1 << 15);
        v.store.insert(ROOT_TREE, key(base), &raw).unwrap();
    });
    let stream = send_to_vec(&mut src, two, Some(one), false);
    let id = receive_from_slice(&mut dst, &stream, None).unwrap();
    let raw = dst.store.get(ROOT_TREE, &key(id)).unwrap().unwrap();
    assert_eq!(raw[fixed..fixed + 12], [0xe5; 12]);
    let item = dst.subvol_item(id).unwrap();
    assert_eq!((item.flags >> 15, item.name.as_slice()), (1, &b"two"[..]));
    assert_subvols_equal(&mut src, two, &mut dst, id, "later");
}

/// A wrong `next_ino` stops the sender, and does not hide from the check what else is wrong.
#[test]
fn a_wrong_next_inode_number() {
    let (v, one, two) = source();
    let disk = v.into_dev();
    let wrong = |id: u64, n: u64| {
        let mut v = Volume::mount(disk.clone(), false, (5, 0)).unwrap();
        let key = Key::new(id, T_SUBVOL, 0);
        tamper(&mut v, |v| {
            let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
            SubvolMut::over(&mut raw).unwrap().set_next_ino(n);
            v.store.insert(ROOT_TREE, key, &raw).unwrap();
        });
        v
    };
    for n in [0, 256, 257, 258, u64::MAX] {
        for parent in [None, Some(one)] {
            let mut v = wrong(two, n);
            let r = v.send(two, parent, &SendOptions::new(), &mut Vec::new());
            assert_eq!(r.err(), Some(NxfsError::Corrupted), "{n} {parent:?}");
        }
    }
    let mut v = wrong(FIRST_SUBVOL, 257);
    let a = {
        let root = v.root().unwrap();
        v.create(root, b"new", 0o644)
    };
    assert!(a.is_err() || !v.check().ok());
    let mut v = wrong(FIRST_SUBVOL, 257);
    let root = v.root().unwrap();
    let d = v.lookup(root, b"d").unwrap();
    tamper(&mut v, |v| {
        let mut i = v.inode(d.ino).unwrap();
        i.nlink += 1;
        v.put_inode(d.ino, &mut i).unwrap();
    });
    let found = v.check().problems;
    let links = |p: &String| p.contains(&format!("inode {}", d.ino)) && p.contains("link");
    assert!(found.iter().any(links), "{found:#?}");
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok(), "{log:#?}");
}

/// The copy would lack it without a word, and the check of the copy would find nothing.
#[test]
fn an_attribute_that_is_lost_stops_the_sender() {
    let (mut src, _, two) = source();
    let root = src.root().unwrap();
    let f = src.create(root, b"secret", 0o644).unwrap();
    src.set_xattr(f, b"security.capability", b"cap", 0).unwrap();
    let three = src.snapshot(b"three", true).unwrap();
    let from = Key::new(f.ino, T_XATTR, 0);
    let at = src.store.seek_ge(three, &from).unwrap().unwrap().0;
    assert_eq!((at.objectid, at.ty), (f.ino, T_XATTR));
    tamper(&mut src, |v| {
        assert!(v.store.delete(three, &at).unwrap());
    });
    for parent in [None, Some(two)] {
        let r = src.send(three, parent, &SendOptions::new(), &mut Vec::new());
        assert_eq!(r.err(), Some(NxfsError::Corrupted), "{parent:?}");
    }
}

/// #87: a commit of the running batch that finds no space has lost records. The write
/// that was next must not go on as if only its own space were short.
#[test]
fn a_lost_batch_ends_the_receive() {
    let mut src = vol(TOTAL, 1024);
    let root = src.root().unwrap();
    for i in 0..2500u32 {
        let name = std::format!("f{i}");
        let f = src.create(root, name.as_bytes(), 0o644).unwrap();
        src.write_at(f, 0, &[i as u8; 4096]).unwrap();
    }
    let one = src.snapshot(b"one", true).unwrap();
    let full = send_to_vec(&mut src, one, None, true);
    let mut commits = 0;
    for n in 1.. {
        let mut dst = vol(TOTAL, 1024);
        TEST_LOST_COMMIT.set(n);
        let r = receive_from_slice(&mut dst, &full, None);
        if TEST_LOST_COMMIT.take() != 0 {
            r.unwrap();
            break;
        }
        assert_eq!(r, Err(NxfsError::NoSpace), "commit {n}");
        commits = n;
        // The next one is whole again.
        let id = receive_from_slice(&mut dst, &full, None).unwrap();
        assert_subvols_equal(&mut src, one, &mut dst, id, "again");
    }
    assert!(commits > 2, "{commits} commits");
}
