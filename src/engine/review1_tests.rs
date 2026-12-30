// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Faults that an independent review found: each test has the reported case and
//! asserts what the specification requires.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::{BackRef, ExtentItem, Store};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

/// Remount without running the store's cache (crafted on-disk edits).
fn remount_ro_safe(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    Volume::mount(v.into_dev(), false, (5000, 0)).unwrap()
}

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    Volume::mount(v.into_dev(), false, (5000, 0)).unwrap()
}

/// Free blocks as the commit slot sees them, and what calls of `class` leave.
fn free_and_floor(v: &Volume<MemoryDisk>, class: Class) -> (u64, u64) {
    let (total, used, _) = v.statfs();
    (total - used, v.store.test_floor(class))
}

/// Raw store edit in one committed transaction (crafting images).
fn raw(v: &mut Volume<MemoryDisk>, f: impl FnOnce(&mut Store<MemoryDisk>)) {
    v.store.begin().unwrap();
    f(&mut v.store);
    v.store.commit((6000, 0)).unwrap();
}

fn expect_problem(v: &mut Volume<MemoryDisk>, needle: &str) {
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains(needle)),
        "expected a problem containing {needle:?}, got {:#?}",
        r.problems
    );
}

fn hash_key(v: &Volume<MemoryDisk>, dir: u64, name: &[u8]) -> Key {
    let h = siphash24(&v.store.dir_hash_key_for_selected().unwrap(), name) & (u64::MAX >> 1);
    Key::new(dir, T_DIR_HASH, h)
}

// ---------------------------------------------------------------------
// Ordinary operations must never use what deletions need
// ---------------------------------------------------------------------

/// Fill a volume with single-block writes until ordinary allocation stops.
fn fill(v: &mut Volume<MemoryDisk>, f: InodeRef) -> u64 {
    let mut i = 0u64;
    loop {
        match v.write_at(f, i * 8192, &[1u8; 4096]) {
            Ok(_) => i += 1,
            Err(NxfsError::NoSpace) => return i,
            Err(e) => panic!("{e:?}"),
        }
        let (free, reserve) = free_and_floor(v, Class::Adding);
        assert!(
            free >= reserve,
            "fill write {i} left {free} free < reserve {reserve}"
        );
    }
}

#[test]
fn multirun_write_never_breaches_reserve() {
    let mut v = vol(1024, 256);
    let root = v.root().unwrap();
    let f = v.create(root, b"fill", 0o644).unwrap();
    let g = v.create(root, b"big", 0o644).unwrap();
    let n = fill(&mut v, f);
    // Free a few blocks (the last written ones) so a large multi-run write
    // can start just above the reserve, then try to write far more than the
    // remaining non-reserve space.
    v.truncate(f, (n - 4) * 8192).unwrap();
    let (free, reserve) = free_and_floor(&v, Class::Adding);
    // Since G1 an ordinary write is refused up front when its worst case
    // would reach into the reserve, so filling stops a reservation margin
    // above it.
    assert!(
        free > reserve && free - reserve < 128,
        "setup: free {free}, reserve {reserve}"
    );
    let r = v.write_at(g, 4096, &vec![7u8; 47 * 4096]);
    assert!(matches!(r, Ok(_) | Err(NxfsError::NoSpace)), "{r:?}");
    let (free, reserve) = free_and_floor(&v, Class::Adding);
    assert!(
        free >= reserve,
        "write left {free} free < reserve {reserve}"
    );
    v.unlink(root, b"big").unwrap();
    v.unlink(root, b"fill").unwrap();
    clean(&mut v);
}

#[test]
fn non_deleting_rename_and_extending_truncate_keep_the_reserve() {
    let mut v = vol(1024, 256);
    let root = v.root().unwrap();
    let mut names = Vec::new();
    for i in 0..40 {
        let n = alloc::format!("f{i}");
        v.create(root, n.as_bytes(), 0o644).unwrap();
        names.push(n);
    }
    let f = v.create(root, b"fill", 0o644).unwrap();
    let vic = v.create(root, b"victim", 0o644).unwrap();
    v.write_at(vic, 0, &[3u8; 3 * 4096]).unwrap();
    fill(&mut v, f);
    // Renames to long names force leaf splits but delete nothing.
    for (i, n) in names.iter().enumerate() {
        let long = alloc::format!("{i:03}{}", "x".repeat(240));
        let r = v.rename(root, n.as_bytes(), root, long.as_bytes(), 0);
        assert!(matches!(r, Ok(()) | Err(NxfsError::NoSpace)), "{r:?}");
        // (It may use more than an ordinary call, but not what deletions need.)
        let (free, reserve) = free_and_floor(&v, Class::Giving);
        assert!(
            free >= reserve,
            "rename {i} left {free} free < reserve {reserve}"
        );
    }
    // Extending truncate is not a deletion either.
    let r = v.truncate(vic, 1 << 30);
    assert!(matches!(r, Ok(()) | Err(NxfsError::NoSpace)), "{r:?}");
    let (free, reserve) = free_and_floor(&v, Class::Giving);
    assert!(free >= reserve);
    // Deletions on the full volume all succeed. (Not a size inside a block: that
    // writes one.)
    let r = v.truncate(vic, 100);
    assert!(matches!(r, Ok(()) | Err(NxfsError::NoSpace)), "{r:?}");
    v.truncate(vic, 0).unwrap();
    v.unlink(root, b"victim").unwrap();
    v.unlink(root, b"fill").unwrap();
    clean(&mut v);
}

// ---------------------------------------------------------------------
// Invalid nanoseconds are refused, never committed
// ---------------------------------------------------------------------

#[test]
fn setattr_rejects_invalid_nanoseconds() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let r = v.setattr(root, None, None, None, Some((1000, 1_000_000_000)), None);
    assert_eq!(r.unwrap_err(), NxfsError::Invalid);
    let r = v.setattr(root, None, None, None, None, Some((1000, u32::MAX)));
    assert_eq!(r.unwrap_err(), NxfsError::Invalid);
    assert!(v.getattr(root).is_ok());
    clean(&mut v);
    let mut v = remount(v);
    assert!(v.root().is_ok());
}

#[test]
fn clock_rejects_invalid_nanoseconds() {
    let mut v = vol(2048, 1024);
    assert_eq!(v.set_now((10, 1_000_000_000)), Err(NxfsError::Invalid));
    let dev = MemoryDisk::new(2048);
    assert!(matches!(
        Volume::format(dev, UUID, HKEY, (1, 2_000_000_000)),
        Err(NxfsError::Invalid)
    ));
    v.set_now((10, 999_999_999)).unwrap();
    let root = v.root().unwrap();
    v.create(root, b"ok", 0o644).unwrap();
    // The store refuses a commit time with invalid nanoseconds too.
    v.store.begin().unwrap();
    v.store
        .insert(FIRST_SUBVOL, Key::new(1 << 40, 200, 0), b"x")
        .unwrap();
    assert_eq!(v.store.commit((1, 1_000_000_000)), Err(NxfsError::Invalid));
    clean(&mut v);
}

// ---------------------------------------------------------------------
// Crafted values are corruption, never a panic or a hang
// ---------------------------------------------------------------------

#[test]
fn crafted_group_overflow_is_corruption_not_a_hang() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    // Rewrite the (single-leaf) group tree on disk so that its only group
    // ends past u64::MAX.
    let p = v.store.root_of(GROUP_TREE).unwrap();
    assert_eq!(p.level, 0);
    let mut n = super::node::Node::new_leaf(GROUP_TREE, Key::MIN, None);
    n.body = super::node::Body::Leaf(vec![(Key::new(u64::MAX - 1, T_GROUP, 7), vec![0; 64])]);
    let uuid = v.store.label.volume_uuid;
    let enc = n.encode(&uuid, p.block, p.generation).unwrap();
    v.store.dev.write_block(p.block, &enc).unwrap();
    super::relink::relink_disk(&mut v.store.dev, 2048);
    let mut v = remount_ro_safe(v);
    let r = v.write_at(f, 0, b"data");
    assert!(
        matches!(r, Err(NxfsError::Corrupted) | Err(NxfsError::NoSpace)),
        "{r:?}"
    );
    assert!(!v.check().ok());
}

#[test]
fn crafted_groups_do_not_panic_fsck() {
    let mut v = vol(2048, 1024);
    raw(&mut v, |s| {
        for (start, len) in [(10, 5), (15, 5), (u64::MAX - 1, 9)] {
            s.insert(GROUP_TREE, Key::new(start, T_GROUP, len), &[0; 64])
                .unwrap();
        }
    });
    expect_problem(&mut v, "block group");
}

#[test]
fn crafted_checksum_item_does_not_panic_fsck() {
    let mut v = vol(2048, 1024);
    raw(&mut v, |s| {
        s.insert(CSUM_TREE, Key::new(u64::MAX - 1, T_CSUM, 0), &[0u8; 8])
            .unwrap();
    });
    assert!(!v.check().ok());
}

#[test]
fn commit_generation_at_u64_max_is_refused() {
    let v = vol(2048, 1024);
    let mut s = v.store.committed;
    let mut dev = v.into_dev();
    s.generation = u64::MAX;
    let enc = s.encode(UUID);
    for b in slot_blocks(s.total_blocks, u64::MAX % RING_SLOTS) {
        dev.write_block(b, &enc).unwrap();
    }
    // Either the slot is rejected (older slot used) or the mount refuses
    // to start a transaction; never a wrap to generation 0 or a panic.
    if let Ok(mut st) = Store::mount(dev, false) {
        assert_ne!(st.generation(), u64::MAX);
        assert!(st.begin().is_ok());
    }
}

#[test]
fn crafted_orphan_at_max_ino_terminates() {
    let mut v = vol(2048, 1024);
    raw(&mut v, |s| {
        s.mark_set(FIRST_SUBVOL, u64::MAX).unwrap();
    });
    let _ = v.reclaim(10); // must return (error or not), never loop
}

// ---------------------------------------------------------------------
// Fsck blind spots
// ---------------------------------------------------------------------

fn setup_tree() -> (Volume<MemoryDisk>, InodeRef, InodeRef, InodeRef) {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let a = v.mkdir(root, b"A", 0o755).unwrap();
    let b = v.mkdir(a, b"B", 0o755).unwrap();
    let f = v.create(root, b"file", 0o644).unwrap();
    v.write_at(f, 0, &[5u8; 3 * 4096]).unwrap();
    clean(&mut v);
    let _ = b;
    (v, root, a, f)
}

fn add_entry_raw(v: &mut Volume<MemoryDisk>, dir: u64, name: &[u8], ino: u64, ty: u8, index: u64) {
    let hk = hash_key(v, dir, name);
    let (cont, mut list) = match v.store.get(SV, &hk).unwrap() {
        Some(b) => decode_hash(&b).unwrap(),
        None => (Chain::default(), Vec::new()),
    };
    list.push(HashEntry {
        ino,
        ty,
        index,
        name: name.to_vec(),
    });
    v.store.insert(SV, hk, &encode_hash(cont, &list)).unwrap();
    v.store
        .insert(
            SV,
            Key::new(dir, T_DIR_INDEX, index),
            &encode_index(ino, ty, name),
        )
        .unwrap();
    let rk = Key::new(ino, T_INODE_REF, dir);
    let mut refs = match v.store.get(SV, &rk).unwrap() {
        Some(b) => decode_refs(&b).unwrap(),
        None => Vec::new(),
    };
    refs.push((index, name.to_vec()));
    v.store.insert(SV, rk, &encode_refs(&refs)).unwrap();
}

fn inode_raw(v: &mut Volume<MemoryDisk>, ino: u64) -> InodeItem {
    InodeItem::decode(
        &v.store
            .get(SV, &Key::new(ino, T_INODE, 0))
            .unwrap()
            .unwrap(),
    )
    .unwrap()
}

fn put_inode_raw(v: &mut Volume<MemoryDisk>, ino: u64, i: &InodeItem) {
    v.store
        .insert(SV, Key::new(ino, T_INODE, 0), &i.encode())
        .unwrap();
}

#[test]
fn root_linked_inside_itself_is_reported() {
    let (mut v, root, _, _) = setup_tree();
    v.store.begin().unwrap();
    let mut r = inode_raw(&mut v, ROOT_INO);
    let idx = r.next_index;
    r.next_index += 1;
    r.nlink += 1;
    put_inode_raw(&mut v, ROOT_INO, &r);
    add_entry_raw(&mut v, ROOT_INO, b"self", ROOT_INO, 4, idx);
    v.store.commit((7000, 0)).unwrap();
    let _ = root;
    expect_problem(&mut v, "root directory");
}

#[test]
fn duplicate_names_in_a_directory_are_reported() {
    let (mut v, root, _, f) = setup_tree();
    v.store.begin().unwrap();
    let mut r = inode_raw(&mut v, ROOT_INO);
    let idx = r.next_index;
    r.next_index += 1;
    put_inode_raw(&mut v, ROOT_INO, &r);
    let mut fi = inode_raw(&mut v, f.ino);
    fi.nlink += 1;
    put_inode_raw(&mut v, f.ino, &fi);
    add_entry_raw(&mut v, root.ino, b"file", f.ino, 8, idx);
    v.store.commit((7000, 0)).unwrap();
    expect_problem(&mut v, "duplicate name");
}

#[test]
fn data_backref_offset_is_historical_after_cloning() {
    let (mut v, _, _, f) = setup_tree();
    let (_, val) = v
        .store
        .seek_ge(SV, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    raw(&mut v, |s| {
        let (k, ev) = s.extent_containing(e.disk_start).unwrap();
        let mut item = ExtentItem::decode(&k, &ev).unwrap();
        item.backref = BackRef::Data {
            subvol: FIRST_SUBVOL,
            ino: f.ino,
            offset: 0xdead_beef_0000,
        };
        s.insert(EXTENT_TREE, k, &item.encode()).unwrap();
    });
    assert!(v.check().ok());
}

#[test]
fn duplicate_inode_item_is_reported() {
    let (mut v, _, _, f) = setup_tree();
    let i = v.getattr(f).unwrap();
    raw(&mut v, |s| {
        s.insert(SV, Key::new(f.ino, T_INODE, 1), &i.encode())
            .unwrap();
    });
    expect_problem(&mut v, "inode: key");
}

#[test]
fn detached_directory_cycle_is_reported() {
    let (mut v, root, a, _) = setup_tree();
    // Move A under its own child B by editing items directly.
    let b = v.lookup(a, b"B").unwrap();
    v.store.begin().unwrap();
    let ri = inode_raw(&mut v, ROOT_INO);
    let e = v
        .store
        .range(
            SV,
            Key::new(ROOT_INO, T_DIR_INDEX, 0),
            Key::new(ROOT_INO, T_DIR_INDEX + 1, 0),
            10,
        )
        .unwrap()
        .into_iter()
        .find(|(_, val)| decode_index(val).unwrap().2 == b"A")
        .unwrap();
    v.store.delete(SV, &e.0).unwrap();
    v.store.delete(SV, &hash_key(&v, ROOT_INO, b"A")).unwrap();
    v.store
        .delete(SV, &Key::new(a.ino, T_INODE_REF, ROOT_INO))
        .unwrap();
    let mut ri2 = ri;
    ri2.nlink -= 1;
    put_inode_raw(&mut v, ROOT_INO, &ri2);
    let mut bi = inode_raw(&mut v, b.ino);
    let idx = bi.next_index;
    bi.next_index += 1;
    bi.nlink += 1;
    put_inode_raw(&mut v, b.ino, &bi);
    add_entry_raw(&mut v, b.ino, b"A", a.ino, 4, idx);
    v.store.commit((7000, 0)).unwrap();
    let _ = root;
    expect_problem(&mut v, "unreachable");
}

#[test]
fn structural_fields_are_checked() {
    // Bad block-group payload (of a group that this commit does not change).
    let (mut v, _, _, _) = setup_tree();
    let (start, len) = *v.store.block_groups().unwrap().last().unwrap();
    raw(&mut v, |s| {
        s.insert(GROUP_TREE, Key::new(start, T_GROUP, len), &[9u8; 24])
            .unwrap();
    });
    expect_problem(&mut v, "block group");
    // Checksum item with a non-zero key offset.
    let (mut v, _, _, _) = setup_tree();
    raw(&mut v, |s| {
        let (k, val) = s.seek_ge(CSUM_TREE, &Key::MIN).unwrap().unwrap();
        s.delete(CSUM_TREE, &k).unwrap();
        s.insert(CSUM_TREE, Key::new(k.objectid, T_CSUM, 3), &val)
            .unwrap();
    });
    expect_problem(&mut v, "csum item");
    // Unexpected root-tree item.
    let (mut v, _, _, _) = setup_tree();
    raw(&mut v, |s| {
        s.insert(ROOT_TREE, Key::new(77, 99, 0), b"junk").unwrap();
    });
    expect_problem(&mut v, "root tree");
    // Inode generation from the future.
    let (mut v, _, _, f) = setup_tree();
    let mut i = v.getattr(f).unwrap();
    i.generation = 1 << 50;
    raw(&mut v, |s| {
        s.insert(SV, Key::new(f.ino, T_INODE, 0), &i.encode())
            .unwrap();
    });
    expect_problem(&mut v, "generation");
}

#[test]
fn unknown_inode_type_is_rejected_by_the_decoder() {
    let mut i = InodeItem::new(1, S_IFREG | 0o644, 1, (1, 0));
    i.mode = 0o170000 | 0o644; // not a POSIX file type
    assert_eq!(InodeItem::decode(&i.encode()), Err(NxfsError::Corrupted));
}

#[test]
fn backup_label_disagreement_is_reported() {
    let (v, _, _, _) = setup_tree();
    let mut label = *v.store.label;
    let mut dev = v.into_dev();
    label.format_time += 1; // still a valid label, but not the same one
    let place = label_blocks(label.format_blocks)[1];
    dev.write_block(place, &label.encode(place)).unwrap();
    let mut v = Volume::mount(dev, true, (1, 0)).unwrap();
    expect_problem(&mut v, "labels");
}

// ---------------------------------------------------------------------
// Key::MAX is reserved (it encodes the +infinity fence)
// ---------------------------------------------------------------------

#[test]
fn key_max_is_not_insertable() {
    let mut v = vol(2048, 1024);
    v.store.begin().unwrap();
    assert_eq!(
        v.store.insert(FIRST_SUBVOL, Key::MAX, b"x"),
        Err(NxfsError::Invalid)
    );
    v.store.abort();
    clean(&mut v);
}

// ---------------------------------------------------------------------
// Symlink targets up to the documented maximum work
// ---------------------------------------------------------------------

#[test]
fn symlink_lengths_round_trip_up_to_the_maximum() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for len in [1usize, 1000, MAX_INLINE, MAX_INLINE + 1, 2048, MAX_SYMLINK] {
        let name = alloc::format!("s{len}");
        let target: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
        let s = v.symlink(root, name.as_bytes(), &target).unwrap();
        assert_eq!(v.readlink(s).unwrap(), target, "len {len}");
        assert_eq!(v.getattr(s).unwrap().size, len as u64);
    }
    assert_eq!(
        v.symlink(root, b"too-long", &vec![b'a'; MAX_SYMLINK + 1])
            .unwrap_err(),
        NxfsError::Invalid
    );
    clean(&mut v);
    let mut v = remount(v);
    let s = v
        .lookup(root, alloc::format!("s{MAX_SYMLINK}").as_bytes())
        .unwrap();
    assert_eq!(v.readlink(s).unwrap().len(), MAX_SYMLINK);
    v.unlink(root, alloc::format!("s{MAX_SYMLINK}").as_bytes())
        .unwrap();
    clean(&mut v);
}

// ---------------------------------------------------------------------
// Version and feature negotiation at mount
// ---------------------------------------------------------------------

fn rewrite_labels(dev: &mut MemoryDisk, f: impl Fn(&mut [u8; BLOCK])) {
    let total = dev.total_blocks();
    for b in label_blocks(total) {
        let mut buf = [0u8; BLOCK];
        dev.read_block(b, &mut buf).unwrap();
        f(&mut buf);
        let c = crate::storage::crc32c(&buf[..BLOCK - 4]);
        put_u32(&mut buf, BLOCK - 4, c);
        dev.write_block(b, &buf).unwrap();
    }
}

#[test]
fn future_major_version_is_not_supported_not_corrupted() {
    let v = vol(2048, 1024);
    let mut dev = v.into_dev();
    rewrite_labels(&mut dev, |b| put_u16(b, 8, 13));
    assert_eq!(
        Volume::mount(dev, true, (1, 0)).err(),
        Some(NxfsError::NotSupported)
    );
}

/// What a later version has put into the labels and slots, and what may be
/// ignored: it stays where it is.
#[test]
fn unknown_compat_bits_mount_and_stay() {
    let v = vol(2048, 1024);
    let mut dev = v.into_dev();
    rewrite_labels(&mut dev, |b| b[300] = 0x5a);
    let total = dev.total_blocks();
    super::relink::change_slots(&mut dev, total, &|b| {
        let mut set = crate::format::feature::FeatureSet(b[112..144].try_into().unwrap());
        set.insert(200);
        b[112..144].copy_from_slice(&set.0);
    });
    for i in 0..3u8 {
        let mut v = Volume::mount(dev, false, (1, 0)).unwrap();
        assert!(!v.is_read_only());
        assert!(v.store.committed.compat.has(200));
        let root = v.root().unwrap();
        v.create(root, &[b'a' + i], 0o644).unwrap();
        clean(&mut v);
        dev = v.unmount().unwrap();
    }
    for place in label_blocks(total) {
        let mut b = [0; BLOCK];
        dev.read_block(place, &mut b).unwrap();
        assert_eq!(b[300], 0x5a, "label in block {place}");
    }
}

// ---------------------------------------------------------------------
// Open handles are generation-checked; open directories survive
// ---------------------------------------------------------------------

#[test]
fn release_with_forged_generation_is_stale_and_keeps_the_file() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[4u8; 10_000]).unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"f").unwrap();
    let forged = InodeRef {
        ino: f.ino,
        generation: f.generation + 777,
    };
    assert_eq!(v.release(forged), Err(NxfsError::Stale));
    let mut b = vec![0u8; 10_000];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 10_000);
    v.release(f).unwrap();
    assert_eq!(v.getattr(f), Err(NxfsError::Stale));
    clean(&mut v);
}

#[test]
fn open_directory_survives_rmdir_until_release() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"opendir", 0o755).unwrap();
    v.open(d).unwrap();
    v.rmdir(root, b"opendir").unwrap();
    assert_eq!(v.getattr(d).unwrap().nlink, 0);
    assert!(v.readdir(d, 0, 10).unwrap().is_empty());
    assert_eq!(v.create(d, b"x", 0o644), Err(NxfsError::NotFound));
    assert_eq!(v.getattr(root).unwrap().nlink, 2);
    clean(&mut v);
    // Crash with the directory open: reclaimed at mount.
    let mut v2 = remount(v);
    assert_eq!(v2.getattr(d), Err(NxfsError::Stale));
    clean(&mut v2);
    // Release path; also rename over an open directory.
    let d = v2.mkdir(root, b"a", 0o755).unwrap();
    v2.mkdir(root, b"b", 0o755).unwrap();
    v2.open(d).unwrap();
    v2.rename(root, b"b", root, b"a", 0).unwrap();
    assert_eq!(v2.getattr(d).unwrap().nlink, 0);
    clean(&mut v2);
    v2.release(d).unwrap();
    assert_eq!(v2.getattr(d), Err(NxfsError::Stale));
    clean(&mut v2);
}

#[test]
fn link_into_removed_directory_is_refused() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.open(d).unwrap();
    v.rmdir(root, b"d").unwrap();
    assert_eq!(v.link(f, d, b"l"), Err(NxfsError::NotFound));
    v.release(d).unwrap();
    clean(&mut v);
}

// ---------------------------------------------------------------------
// RENAME_NOREPLACE onto itself
// ---------------------------------------------------------------------

#[test]
fn noreplace_onto_self_is_exist() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    v.create(root, b"a", 0o644).unwrap();
    assert_eq!(
        v.rename(root, b"a", root, b"a", RENAME_NOREPLACE),
        Err(NxfsError::Exist)
    );
    assert_eq!(v.rename(root, b"a", root, b"a", 0), Ok(()));
    clean(&mut v);
}

// ---------------------------------------------------------------------
// Decoder, contract and error-mapping gaps
// ---------------------------------------------------------------------

#[test]
fn errno_round_trip_includes_all_variants() {
    for e in [NxfsError::Stale, NxfsError::ReadOnly] {
        let raw: i32 = e.into();
        assert_eq!(NxfsError::from(raw), e);
    }
}

#[test]
fn commit_slot_rejects_invalid_fields() {
    let v = vol(2048, 1024);
    let good = v.store.committed;
    let data = good.total_blocks - FIRST_DATA_BLOCK - TAIL_BLOCKS;
    let cases: Vec<(&str, CommitSlot)> = vec![
        (
            "next_subvol",
            CommitSlot {
                next_subvol_id: FIRST_SUBVOL,
                ..good
            },
        ),
        (
            "reserve",
            CommitSlot {
                reserve_blocks: data + 1,
                ..good
            },
        ),
        (
            "used",
            CommitSlot {
                total_used_blocks: data + 1,
                ..good
            },
        ),
        (
            "no extent tree",
            CommitSlot {
                extent_tree: TreePtr::default(),
                ..good
            },
        ),
        (
            "group tree outside",
            CommitSlot {
                group_tree: TreePtr {
                    block: good.total_blocks,
                    ..good.group_tree
                },
                ..good
            },
        ),
        (
            "generation",
            CommitSlot {
                generation: u64::MAX,
                ..good
            },
        ),
        (
            "root gen",
            CommitSlot {
                root_tree: TreePtr {
                    generation: 0,
                    ..good.root_tree
                },
                ..good
            },
        ),
    ];
    for (what, s) in cases {
        assert!(
            CommitSlot::decode(&s.encode(UUID), &UUID).is_err(),
            "{what}"
        );
    }
    // A wrong time and a flag of a later version hide nothing.
    let odd = CommitSlot {
        commit_time_nsec: 1_000_000_000,
        flags: 1 << 7,
        ..good
    };
    for s in [good, odd] {
        assert!(CommitSlot::decode(&s.encode(UUID), &UUID).is_ok());
    }
}

#[test]
fn failed_store_operation_poisons_the_transaction() {
    let mut v = vol(2048, 1024);
    let g0 = v.store.generation();
    v.store.begin().unwrap();
    v.store
        .insert(FIRST_SUBVOL, Key::new(1 << 40, 200, 0), b"ok")
        .unwrap();
    assert!(v.store.insert(FIRST_SUBVOL, Key::MAX, b"bad").is_err());
    assert_eq!(v.store.commit((1, 0)), Err(NxfsError::Invalid));
    assert_eq!(v.store.generation(), g0);
    assert!(!v.store.in_txn());
    clean(&mut v);
}

#[test]
fn volume_exposes_needs_remount() {
    let v = vol(2048, 1024);
    assert!(!v.needs_remount());
}

// ---------------------------------------------------------------------
// I/O errors around a commit
// ---------------------------------------------------------------------

/// Device that fails the n-th write or flush (counted from arming).
struct FailDisk {
    inner: MemoryDisk,
    fail_at: Option<u64>,
    count: u64,
}

impl FailDisk {
    fn tick(&mut self) -> core::result::Result<(), i32> {
        if let Some(n) = self.fail_at {
            let c = self.count;
            self.count += 1;
            if c == n {
                return Err(5);
            }
        }
        Ok(())
    }
}

impl BlockDevice for FailDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK]) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK]) -> core::result::Result<(), i32> {
        self.tick()?;
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.tick()?;
        self.inner.flush()
    }
}

#[test]
fn io_error_at_every_point_of_a_commit_is_handled() {
    // Count the device events of one operation, then fail each in turn.
    let mut base = vol(2048, 1024);
    let root = base.root().unwrap();
    let base_dev = base.into_dev();
    let mount = |fail_at: Option<u64>| {
        let dev = FailDisk {
            inner: base_dev.clone(),
            fail_at,
            count: 0,
        };
        Volume::mount(dev, false, (1, 0)).unwrap()
    };
    // The mount flushes what may be in a cache; if that fails, it must change nothing.
    // Then it writes both copies of the slot again, each with a flush; a copy that
    // cannot be written makes it write the next slot.
    let events = mount(Some(u64::MAX)).store.dev.count;
    assert_eq!(events, 5);
    for n in 0..events {
        let mut v = mount(Some(n));
        assert_eq!(v.is_read_only(), n == 0, "event {n} of the mount");
        assert_eq!(v.store.bad_slot_places().len(), usize::from(n > 0));
        assert!(v.check().ok(), "event {n} of the mount");
        let m = Volume::mount(v.into_dev().inner, false, (2, 0)).unwrap();
        assert!(!m.is_read_only(), "event {n} of the mount");
    }
    let probe = |fail_at: Option<u64>| {
        let mut v = mount(None);
        v.store.dev.fail_at = fail_at;
        let r = v.create(root, b"new", 0o644);
        let count = v.store.dev.count;
        (v, r, count)
    };
    let (_, ok, events) = probe(Some(u64::MAX));
    assert!(ok.is_ok());
    assert!(
        events >= 4,
        "a commit writes nodes, flushes, writes 2 slots, flushes"
    );
    let mut done = 0;
    for n in 0..events {
        let (mut v, r, _) = probe(Some(n));
        if r.is_ok() {
            // One copy of the slot: the next slot is in both rings (FORMAT 8, 9).
            assert_eq!(v.store.bad_slot_places().len(), 1, "event {n}");
            done += 1;
            let mut dev = v.into_dev();
            dev.fail_at = None;
            let mut m = Volume::mount(dev, false, (2, 0)).unwrap();
            assert!(!m.is_read_only() && m.lookup(root, b"new").is_ok());
            assert!(m.check().ok(), "event {n}");
            continue;
        }
        assert_eq!(r.unwrap_err(), NxfsError::Io, "event {n}");
        // Steps 1-3 (before the first slot write lands) leave the engine
        // usable; failures in steps 4-5 require a remount.
        let usable = !v.needs_remount();
        if usable {
            assert_eq!(v.lookup(root, b"new"), Err(NxfsError::NotFound));
            v.store.dev.fail_at = None;
            v.create(root, b"after", 0o644).unwrap();
        } else {
            assert_eq!(v.create(root, b"x", 0o644).unwrap_err(), NxfsError::Io);
        }
        // Remount always yields a consistent old or new state.
        let mut dev = v.into_dev();
        dev.fail_at = None;
        let mut m = Volume::mount(dev, false, (2, 0)).unwrap();
        let r = m.check();
        assert!(r.ok(), "event {n}: {:#?}", r.problems);
        if !usable {
            let has = m.lookup(root, b"new").is_ok();
            let _ = has; // old or new: both are valid outcomes
        }
    }
    assert_eq!(done, 2, "one for each copy of the slot");
}

#[test]
fn ordinary_allocation_is_capped_at_free_minus_reserve() {
    let mut v = vol(1024, 256);
    // No ordinary transaction takes what it has to leave, however much it asks for.
    let mut want = 512;
    while want > 0 {
        let (free, _) = free_and_floor(&v, Class::Adding);
        let r = v.txn_now(Class::Adding, |v| {
            let backref = BackRef::Data {
                subvol: FIRST_SUBVOL,
                ino: 999,
                offset: 0,
            };
            v.store.alloc_data_contig(want, None, backref)
        });
        let (now, floor) = free_and_floor(&v, Class::Adding);
        match r {
            Ok(_) => assert!(now >= floor, "{want}: {now} of {free} free, floor {floor}"),
            Err(NxfsError::NoSpace) => {
                assert_eq!(now, free);
                want /= 2;
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    let (free, floor) = free_and_floor(&v, Class::Adding);
    assert!(free < floor + 40, "{free} free, floor {floor}");
}

/// A device that refuses a write of a repair's rebuild commit: the blocks the
/// rebuild had taken off the held-back sets are held back again.
#[test]
fn failed_rebuild_commit_holds_the_same_blocks_back_again() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..12u8 {
        let f = v.create(root, &[b'a' + i], 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 4 * BLOCK]).unwrap();
    }
    let mut data = Vec::new();
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    for (k, val) in items.unwrap() {
        if k.ty == T_EXTENT
            && matches!(
                ExtentItem::decode(&k, &val).unwrap().backref,
                BackRef::Data { .. }
            )
        {
            data.push((k.objectid, k.offset));
        }
    }
    v.store.test_mark(&data, false).unwrap();
    let dev = FailDisk {
        inner: v.into_dev(),
        fail_at: None,
        count: 0,
    };
    let mut v = Volume::mount(dev, false, (3, 0)).unwrap();
    let held = v.store.test_held_ranges().clone();
    assert!(held.blocks() > 40);
    v.store.dev.count = 0;
    v.store.dev.fail_at = Some(1); // (Before the flush.)
    assert!(v.repair(super::fs::RepairOptions::default()).is_err());
    v.store.dev.fail_at = None;
    assert!(!v.needs_remount());
    assert!(v.store.test_held_ranges().iter().eq(held.iter()));
}
