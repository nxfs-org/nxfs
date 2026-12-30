// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a later version has put into an item stays when this one changes the
//! item, and goes into each part of it (COMPATIBILITY 4). A number outside its
//! range that hides nothing does not cost the file.

use alloc::vec;
use alloc::vec::Vec;

use super::crypt::CRYPT_FLAG_LZ4;
use super::crypt_store_tests::{create_enc_root_flags, tamper, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::clean;
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;
const B: u64 = BLOCK as u64;

/// A volume of which the selected subvolume is plain or encrypted.
fn volume(encrypted: bool) -> Vol {
    let mut v = vol_features(16_384, 4096, WITH_INLINE | WITH_LZ4);
    if encrypted {
        let (id, key) = create_enc_root_flags(&mut v, b"enc", 0x31, 0x32, CRYPT_FLAG_LZ4);
        v.crypt_unlock(id, &key).unwrap();
        v.select_subvol(id).unwrap();
    }
    v
}

fn raw_extents(v: &mut Vol, f: InodeRef) -> Vec<(Key, Vec<u8>)> {
    let (lo, hi) = (
        Key::new(f.ino, T_EXTENT_DATA, 0),
        Key::new(f.ino, T_EXTENT_DATA + 1, 0),
    );
    v.store.range(SV, lo, hi, usize::MAX).unwrap()
}

/// Give each extent item of `f` what a later version could have there.
fn mark(v: &mut Vol, f: InodeRef) {
    let items = raw_extents(v, f);
    tamper(v, |v| {
        for (k, mut b) in items {
            b[2] = 56;
            b[4..8].copy_from_slice(b"resv");
            b.splice(48..48, *b"eight by");
            if b[0] != EXT_INLINE {
                b.extend_from_slice(b"end");
            }
            v.store.insert(SV, k, &b).unwrap();
        }
    });
}

/// The extents of `f`: file block, kind, blocks, generation. Each has the marks.
fn marked(v: &mut Vol, f: InodeRef) -> Vec<(u64, u8, u64, u64)> {
    let check = |(k, b): (Key, Vec<u8>)| {
        let e = FileExtent::decode(&b).unwrap();
        assert_eq!((b[2], b[3]), (56, 0), "{k:?}");
        assert_eq!((&b[4..8], &b[48..56]), (&b"resv"[..], &b"eight by"[..]));
        assert_eq!(e.encode(), b);
        if e.kind != EXT_INLINE {
            assert_eq!(e.kept.rest, b"end");
        }
        (k.offset / B, e.kind, e.lblocks(), e.generation)
    };
    raw_extents(v, f).into_iter().map(check).collect()
}

fn read(v: &mut Vol, f: InodeRef) -> Vec<u8> {
    let mut b = vec![0; v.getattr(f).unwrap().size as usize];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), b.len());
    b
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let step = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    };
    (0..len).map(step).collect()
}

#[test]
fn each_part_of_an_extent_has_what_a_later_version_put_there() {
    for encrypted in [false, true] {
        let mut v = volume(encrypted);
        let root = v.root().unwrap();

        // Written: a hole in the middle, and one at the beginning.
        let f = v.create(root, b"written", 0o644).unwrap();
        let mut data = noise(8 * BLOCK);
        v.write_at(f, 0, &data).unwrap();
        mark(&mut v, f);
        let punch = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
        v.fallocate(f, punch, 3 * B, 2 * B).unwrap();
        v.fallocate(f, punch, 0, B).unwrap();
        data[..BLOCK].fill(0);
        data[3 * BLOCK..5 * BLOCK].fill(0);
        let parts: Vec<_> = marked(&mut v, f).iter().map(|p| (p.0, p.2)).collect();
        assert_eq!(parts, [(1, 2), (5, 3)]);
        assert_eq!(read(&mut v, f), data);

        // Compressed: both parts still lead to the whole extent.
        let f = v.create(root, b"compressed", 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        let mut data = vec![7; 16 * BLOCK];
        v.write_at(f, 0, &data).unwrap();
        assert_eq!(
            FileExtent::decode(&raw_extents(&mut v, f)[0].1)
                .unwrap()
                .compression,
            COMPRESS_LZ4
        );
        mark(&mut v, f);
        v.fallocate(f, punch, 6 * B, B).unwrap();
        data[6 * BLOCK..7 * BLOCK].fill(0);
        let parts: Vec<_> = marked(&mut v, f).iter().map(|p| (p.0, p.2)).collect();
        assert_eq!(parts, [(0, 6), (7, 9)]);
        assert_eq!(read(&mut v, f), data);
        clean(&mut v);
    }
}

/// A write into preallocated blocks gives the written part the generation of
/// the write. The parts that stay as they were keep theirs.
#[test]
fn preallocated_parts_keep_their_generation() {
    for encrypted in [false, true] {
        let mut v = volume(encrypted);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.fallocate(f, 0, 0, 8 * B).unwrap();
        mark(&mut v, f);
        let old = marked(&mut v, f)[0].3;
        v.setattr(f, Some(0o600), None, None, None, None).unwrap();
        v.write_at(f, 3 * B, &noise(2 * BLOCK)).unwrap();
        let now = v.store.generation();
        assert!(now > old);
        assert_eq!(
            marked(&mut v, f),
            [
                (0, EXT_PREALLOC, 3, old),
                (3, EXT_REGULAR, 2, now),
                (5, EXT_PREALLOC, 3, old)
            ]
        );
        let mut want = vec![0; 8 * BLOCK];
        want[3 * BLOCK..5 * BLOCK].copy_from_slice(&noise(2 * BLOCK));
        assert_eq!(read(&mut v, f), want);
        clean(&mut v);
    }
}

#[test]
fn an_inline_file_keeps_what_a_later_version_put_there() {
    for encrypted in [false, true] {
        let mut v = volume(encrypted);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, b"hello").unwrap();
        mark(&mut v, f);
        assert_eq!(read(&mut v, f), b"hello");
        v.write_at(f, 5, b" world").unwrap();
        assert_eq!(marked(&mut v, f)[0].1, EXT_INLINE);
        assert_eq!(read(&mut v, f), b"hello world");
        v.truncate(f, 4).unwrap();
        assert_eq!(marked(&mut v, f)[0].1, EXT_INLINE);
        assert_eq!(read(&mut v, f), b"hell");
        // Its longer fixed part leaves less room for the content.
        let most = MAX_INLINE - 8;
        let data = noise(most + 1);
        v.write_at(f, 0, &data[..most]).unwrap();
        assert_eq!(marked(&mut v, f)[0].1, EXT_INLINE);
        assert_eq!(read(&mut v, f), &data[..most]);
        v.write_at(f, 0, &data).unwrap();
        assert_eq!(raw_extents(&mut v, f)[0].1[0], EXT_REGULAR);
        assert_eq!(read(&mut v, f), data);
        // A truncate that makes it longer moves the content to a block.
        let g = v.create(root, b"g", 0o644).unwrap();
        v.write_at(g, 0, b"x").unwrap();
        mark(&mut v, g);
        v.truncate(g, most as u64 + 1).unwrap();
        let kind = FileExtent::decode(&raw_extents(&mut v, g)[0].1)
            .unwrap()
            .kind;
        assert_eq!(kind, EXT_REGULAR);
        let mut want = vec![0; most + 1];
        want[0] = b'x';
        assert_eq!(read(&mut v, g), want);
        clean(&mut v);
    }
}

#[test]
fn a_clone_has_what_a_later_version_put_there() {
    let mut v = volume(false);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let data = noise(8 * BLOCK);
    v.write_at(f, 0, &data).unwrap();
    mark(&mut v, f);
    let g = v.create(root, b"g", 0o644).unwrap();
    assert_eq!(v.clone_range(f, 2 * B, g, 0, 4 * B).unwrap(), 4 * B);
    let parts = marked(&mut v, g);
    assert_eq!(parts, [(0, EXT_REGULAR, 4, v.store.generation())]);
    assert_eq!(read(&mut v, g), &data[2 * BLOCK..6 * BLOCK]);
    clean(&mut v);
}

fn raw_inode(v: &mut Vol, ino: u64) -> Vec<u8> {
    v.store
        .get(SV, &Key::new(ino, T_INODE, 0))
        .unwrap()
        .unwrap()
}

#[test]
fn an_inode_keeps_what_a_later_version_put_there() {
    for encrypted in [false, true] {
        let mut v = volume(encrypted);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let rest: Vec<u8> = (1..=40).collect();
        let mut b = raw_inode(&mut v, f.ino);
        assert_eq!(b.len(), INODE_LEN);
        assert!(b[INODE_KNOWN..].iter().all(|&x| x == 0));
        b.truncate(INODE_KNOWN);
        b.extend_from_slice(&rest);
        tamper(&mut v, |v| {
            v.store.insert(SV, Key::new(f.ino, T_INODE, 0), &b).unwrap();
        });
        v.setattr(f, Some(0o600), Some(5), None, None, None)
            .unwrap();
        v.write_at(f, 0, &noise(3 * BLOCK)).unwrap();
        v.truncate(f, 100).unwrap();
        v.link(f, root, b"g").unwrap();
        v.unlink(root, b"f").unwrap();
        let now = raw_inode(&mut v, f.ino);
        assert_eq!(&now[INODE_KNOWN..], rest);
        let i = v.getattr(f).unwrap();
        assert_eq!(
            (i.mode & 0o7777, i.uid, i.size, i.nlink),
            (0o600, 5, 100, 1)
        );
        assert_eq!(i.encode()[..INODE_KNOWN], now[..INODE_KNOWN]);
        clean(&mut v);
        // It goes with the file.
        v.unlink(root, b"g").unwrap();
        assert_eq!(v.getattr(f), Err(NxfsError::Stale));
        clean(&mut v);
    }
}

/// A shorter item, or a type or a size that nobody knows, is damage.
#[test]
fn what_an_inode_cannot_do_without() {
    let good = InodeItem::new(1, S_IFREG | 0o644, 1, (1, 0)).encode();
    assert!(InodeItem::decode(&good).is_ok());
    assert_eq!(InodeItem::decode(&good[..159]), Err(NxfsError::Corrupted));
    for (at, byte) in [(33, 0x31), (23, 0x80)] {
        let mut b = good.clone();
        b[at] = byte;
        assert_eq!(InodeItem::decode(&b), Err(NxfsError::Corrupted), "{at}");
    }
}

/// One number of an inode is outside its range: the file can be used, `check`
/// names the number, and `repair` corrects it.
#[test]
fn a_wrong_number_does_not_cost_the_file() {
    // Offset, bytes, and what `check` calls it.
    let of_file: [(usize, &[u8], &str); 10] = [
        (0, &[0; 8], "generation"),
        (6, &[1], "generation"),
        (112, &[0; 8], "generation"),
        (118, &[1], "generation"),
        (8, &[0xff; 8], "change counter"),
        (34, &[1], "mode"),
        (48, &[9], "device number"),
        (72, &[0xff; 4], "time"),
        (108, &[0, 0xca, 0x9a, 0x3b], "time"),
        (128, &[3], "next index"),
    ];
    let of_folder: [(usize, &[u8], &str); 3] = [
        (16, &[1], "size"),
        (48, &[9], "device number"),
        (128, &[0], "next index"),
    ];
    let cases = (of_file.iter().map(|c| (false, c))).chain(of_folder.iter().map(|c| (true, c)));
    for (folder, &(at, bytes, name)) in cases {
        let mut v = volume(false);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, b"content").unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        let ino = if folder { d.ino } else { f.ino };
        let mut b = raw_inode(&mut v, ino);
        b[at..at + bytes.len()].copy_from_slice(bytes);
        tamper(&mut v, |v| {
            v.store.insert(SV, Key::new(ino, T_INODE, 0), &b).unwrap();
        });
        // (The generation is a part of what the file is called.)
        let f = v.lookup(root, b"f").unwrap();
        assert_eq!(read(&mut v, f), b"content");
        let r = v.check();
        assert_eq!(r.problems.len(), 1, "{name}: {:#?}", r.problems);
        assert!(r.problems[0].contains(name), "{name}: {:#?}", r.problems);
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{name}: {log:#?}");
        let corrected = |a: &alloc::string::String| a.contains("outside their range");
        assert!(log.actions.iter().any(corrected), "{name}: {log:#?}");
        let f = v.lookup(root, b"f").unwrap();
        assert_eq!(read(&mut v, f), b"content");
        v.create(d, b"new", 0o644).unwrap();
        clean(&mut v);
    }
}

/// A counter that is too low never takes the place of an entry.
#[test]
fn a_folder_with_a_low_counter_loses_no_name() {
    let mut v = volume(false);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"first", 0o644).unwrap();
    let mut b = raw_inode(&mut v, d.ino);
    b[128..136].fill(0);
    tamper(&mut v, |v| {
        v.store.insert(SV, Key::new(d.ino, T_INODE, 0), &b).unwrap();
    });
    assert_eq!(v.create(d, b"second", 0o644), Err(NxfsError::Corrupted));
    assert_eq!(v.lookup(d, b"first").unwrap(), f);
    assert_eq!(v.readdir(d, 0, 10).unwrap().len(), 1);
}

fn raw_attributes(v: &mut Vol, f: InodeRef) -> Vec<(Key, Vec<u8>)> {
    let (lo, hi) = (Key::new(f.ino, T_XATTR, 0), Key::new(f.ino, T_XATTR + 1, 0));
    v.store.range(SV, lo, hi, usize::MAX).unwrap()
}

/// An attribute with a value of a kind that is not known: it is listed and
/// stays, whatever happens to the others in its item, and nothing takes it away.
#[test]
fn an_attribute_of_an_unknown_kind_stays() {
    for encrypted in [false, true] {
        let mut v = volume(encrypted);
        v.set_hash_mask_for_tests(0);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.set_xattr(f, b"user.a", b"1", 0).unwrap();
        v.set_xattr(f, b"user.later", b"2", 0).unwrap();
        let (k, mut b) = raw_attributes(&mut v, f).remove(0);
        // Name, kind 9, a length that this version does not have to
        // understand, and three bytes; an unknown flag of the item.
        let entry = b"\x0auser.later\x09\xff\xff\xff\xff\x03\x00abc";
        let at = b.len() - 1 - 7 - 11;
        b.splice(at.., entry.iter().copied());
        b[0] |= 0x40;
        tamper(&mut v, |v| v.store.insert(SV, k, &b).unwrap());

        let refused = Err(NxfsError::NotSupported);
        assert_eq!(v.get_xattr(f, b"user.later").map(|_| ()), refused);
        assert_eq!(v.set_xattr(f, b"user.later", b"3", 0), refused);
        assert_eq!(v.remove_xattr(f, b"user.later"), refused);
        assert_eq!(v.get_xattr(f, b"user.a").unwrap(), b"1");
        let long = noise(3 * BLOCK + 5);
        v.set_xattr(f, b"user.a", &long, 0).unwrap();
        v.set_xattr(f, b"user.c", b"4", 0).unwrap();
        assert_eq!(v.get_xattr(f, b"user.a").unwrap(), long);
        v.remove_xattr(f, b"user.a").unwrap();
        let mut names = v.list_xattr(f).unwrap();
        names.sort();
        assert_eq!(names, [&b"user.c"[..], b"user.later"]);
        let (_, now) = raw_attributes(&mut v, f).remove(0);
        assert_eq!(now[0], 0x40);
        assert!(now.windows(entry.len()).any(|w| w == entry));
        assert!(!v.check().ok());

        // The file is not freed; all others are.
        let g = v.create(root, b"g", 0o644).unwrap();
        v.write_at(g, 0, &long).unwrap();
        let _ = v.unlink(root, b"f");
        assert_eq!(v.lookup(root, b"f"), Err(NxfsError::NotFound));
        v.unlink(root, b"g").unwrap();
        v.create(root, b"h", 0o644).unwrap();
        v.sync().unwrap();
        assert!(
            raw_attributes(&mut v, f)[0].1.ends_with(entry) || {
                let b = &raw_attributes(&mut v, f)[0].1;
                b.windows(entry.len()).any(|w| w == entry)
            }
        );
        assert!(raw_extents(&mut v, g).is_empty());
    }
}

/// The value in an entry of plain and encrypted subvolumes looks the same, and
/// has the generation in which it was written.
#[test]
fn a_long_attribute_has_the_generation_of_its_blocks() {
    for encrypted in [false, true] {
        let mut v = volume(encrypted);
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let long = noise(BLOCK + 1);
        v.set_xattr(f, b"user.long", &long, 0).unwrap();
        let written = v.store.generation();
        v.set_xattr(f, b"user.other", b"x", 0).unwrap();
        for (_, b) in raw_attributes(&mut v, f) {
            for e in decode_xattrs(&b).unwrap().1 {
                if let XValue::Extent {
                    len,
                    generation,
                    runs,
                } = e.value
                {
                    assert_eq!(e.name, b"user.long");
                    assert_eq!((len as usize, generation), (long.len(), written));
                    assert_eq!(runs.iter().map(|r| r.1).sum::<u64>(), 2);
                }
            }
        }
        assert_eq!(v.get_xattr(f, b"user.long").unwrap(), long);
        clean(&mut v);
    }
}

/// An item of a folder keeps a flag that is not known, and an empty item
/// without the flag "goes on" is no damage.
#[test]
fn the_items_of_a_folder_keep_unknown_flags() {
    let mut v = volume(false);
    v.set_hash_mask_for_tests(0);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"a", 0o644).unwrap();
    let k = Key::new(d.ino, T_DIR_HASH, 0);
    let mut b = v.store.get(SV, &k).unwrap().unwrap();
    b[0] |= 0x20;
    tamper(&mut v, |v| v.store.insert(SV, k, &b).unwrap());
    let g = v.create(d, b"b", 0o644).unwrap();
    assert_eq!((v.lookup(d, b"a"), v.lookup(d, b"b")), (Ok(f), Ok(g)));
    v.unlink(d, b"a").unwrap();
    assert_eq!(v.store.get(SV, &k).unwrap().unwrap()[0], 0x20);
    clean(&mut v);
    v.unlink(d, b"b").unwrap();
    assert_eq!(v.store.get(SV, &k).unwrap(), None);
    tamper(&mut v, |v| v.store.insert(SV, k, &[0]).unwrap());
    assert_eq!(v.lookup(d, b"a"), Err(NxfsError::NotFound));
    v.create(d, b"c", 0o644).unwrap();
    v.unlink(d, b"c").unwrap();
    v.rmdir(root, b"d").unwrap();
    clean(&mut v);
}
