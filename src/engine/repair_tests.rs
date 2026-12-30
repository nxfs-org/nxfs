// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Fsck repair. Each test injects one fault class, checks that fsck
//! reports it, repairs, and requires a clean check afterwards.

use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::store::{BackRef, ExtentItem};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

fn repaired(v: &mut Volume<MemoryDisk>, opts: RepairOptions) -> RepairLog {
    assert!(!v.check().ok(), "the injected fault must be detected first");
    let log = v.repair(opts).unwrap();
    assert!(
        log.after.ok(),
        "after repair: {:#?}\nlog: {:#?}",
        log.after.problems,
        log.actions
    );
    clean(v);
    log
}

fn sample() -> (Volume<MemoryDisk>, InodeRef, InodeRef) {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let f = v.create(d, b"f", 0o644).unwrap();
    v.write_at(f, 0, &vec![3u8; 30_000]).unwrap();
    v.set_xattr(f, b"user.big", &vec![1u8; 9000], 0).unwrap();
    clean(&mut v);
    (v, d, f)
}

#[test]
fn repair_on_a_clean_volume_changes_nothing_visible() {
    let (mut v, d, f) = sample();
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok());
    assert!(log.refused.is_empty());
    assert_eq!(
        log.actions.len(),
        1,
        "only the free-space rebuild: {:#?}",
        log.actions
    );
    let mut b = vec![0u8; 30_000];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 3));
    assert_eq!(v.lookup(d, b"f").unwrap(), f);
}

#[test]
fn repair_rebuilds_damaged_bitmaps_and_counters() {
    let (mut v, _, _) = sample();
    // Lose a free run (a leak of free space) and corrupt a group counter.
    let run = v.store.free_runs().unwrap()[0];
    v.store.test_mark(&[run], true).unwrap();
    let group = v.store.block_groups().unwrap()[1].0;
    v.store.test_count(&[(group, 7)]).unwrap();
    repaired(&mut v, RepairOptions::default());
}

#[test]
fn repair_frees_leaked_extents() {
    let (mut v, _, f) = sample();
    v.store.begin().unwrap();
    let (b, _) = v
        .store
        .alloc_data(
            5,
            None,
            BackRef::Data {
                subvol: FIRST_SUBVOL,
                ino: f.ino,
                offset: 1 << 30,
            },
        )
        .unwrap();
    v.store.write_data(b, &[0u8; BLOCK]).unwrap();
    v.store.commit((1, 0)).unwrap();
    let used = v.statfs().1;
    let log = repaired(&mut v, RepairOptions::default());
    assert!(
        log.actions
            .iter()
            .any(|a| a.contains("freed leaked extent"))
    );
    assert!(v.statfs().1 < used);
}

#[test]
fn repair_lowers_refcounts_and_raises_only_by_option() {
    let (mut v, _, _) = sample();
    let r = v.extent_maps();
    let (&start, _) = r.data_extents.iter().next().unwrap();
    let set_rc = |v: &mut Volume<MemoryDisk>, rc: u64| {
        v.store.begin().unwrap();
        let (k, val) = v.store.extent_containing(start).unwrap();
        let mut it = ExtentItem::decode(&k, &val).unwrap();
        it.refcount = rc;
        v.store.insert(EXTENT_TREE, k, &it.encode()).unwrap();
        v.store.commit((1, 0)).unwrap();
    };
    set_rc(&mut v, 5);
    repaired(&mut v, RepairOptions::default());
    // Too low: refused by default, fixed with the option.
    let snap = v.snapshot(b"s", true).unwrap();
    let _ = snap;
    let r = v.extent_maps();
    let (&start2, _) = r
        .data_extents
        .iter()
        .find(|(s, _)| r.data_refcounts.get(s) == Some(&2))
        .expect("a shared extent");
    v.store.begin().unwrap();
    let (k, val) = v.store.extent_containing(start2).unwrap();
    let mut it = ExtentItem::decode(&k, &val).unwrap();
    it.refcount = 1;
    v.store.insert(EXTENT_TREE, k, &it.encode()).unwrap();
    v.store.commit((2, 0)).unwrap();
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(!log.refused.is_empty() && !log.after.ok());
    repaired(
        &mut v,
        RepairOptions {
            raise_refcounts: true,
            trust_data: false,
            salvage: false,
            drop_tree: None,
        },
    );
}

#[test]
fn repair_fixes_link_counts_dangling_entries_and_unreachable_inodes() {
    // nlink and xattr_count wrong.
    let (mut v, _, f) = sample();
    let mut i = v.getattr(f).unwrap();
    i.nlink = 4;
    i.xattr_count = 9;
    v.store.begin().unwrap();
    v.store
        .insert(FIRST_SUBVOL, Key::new(f.ino, T_INODE, 0), &i.encode())
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    repaired(&mut v, RepairOptions::default());
    // Dangling entry: the child is gone, with all its items.
    let (mut v, d, f) = sample();
    v.store.begin().unwrap();
    let all = v.store.range(FIRST_SUBVOL, Key::MIN, Key::MAX, usize::MAX);
    for (k, _) in all.unwrap().iter().filter(|(k, _)| k.objectid == f.ino) {
        v.store.delete(FIRST_SUBVOL, k).unwrap();
    }
    v.store.commit((1, 0)).unwrap();
    let log = repaired(&mut v, RepairOptions::default());
    assert!(log.actions.iter().any(|a| a.contains("dangling entry")));
    assert!(v.lookup(d, b"f").is_err());
    // Unreachable inode with links: its only entry removed by hand.
    let (mut v, d, f) = sample();
    v.store.begin().unwrap();
    let e = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(d.ino, T_DIR_INDEX, 0))
        .unwrap()
        .unwrap();
    v.store.delete(FIRST_SUBVOL, &e.0).unwrap();
    let h = siphash24(&v.store.dir_hash_key_for_selected().unwrap(), b"f") & (u64::MAX >> 1);
    v.store
        .delete(FIRST_SUBVOL, &Key::new(d.ino, T_DIR_HASH, h))
        .unwrap();
    v.store
        .delete(FIRST_SUBVOL, &Key::new(f.ino, T_INODE_REF, d.ino))
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    repaired(&mut v, RepairOptions::default());
    let root = v.root().unwrap();
    let lf = v.lookup(root, b"lost+found").unwrap();
    let back = v
        .lookup(lf, alloc::format!("{}", f.ino).as_bytes())
        .unwrap();
    assert_eq!(back, f);
    let mut b = vec![0u8; 100];
    v.read_at(back, 0, &mut b).unwrap();
    assert_eq!(b, vec![3u8; 100]);
}

#[test]
fn repair_recomputes_missing_checksums_only_when_trusted() {
    let (mut v, _, f) = sample();
    let (_, val) = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    v.store.begin().unwrap();
    v.store.csum_clear(e.disk_start, 1).unwrap();
    v.store.commit((1, 0)).unwrap();
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.refused.iter().any(|r| r.contains("missing checksum")));
    assert!(!log.after.ok());
    repaired(
        &mut v,
        RepairOptions {
            raise_refcounts: false,
            trust_data: true,
            salvage: false,
            drop_tree: None,
        },
    );
}

#[test]
fn fsck_reports_pending_work_and_older_slots() {
    let (mut v, d, f) = sample();
    v.open(f).unwrap();
    v.unlink(d, b"f").unwrap();
    let r = v.check();
    assert!(r.ok());
    assert!(
        r.pending.iter().any(|p| p.contains("orphan")),
        "{:#?}",
        r.pending
    );
    assert!(!r.older_slots.is_empty());
}

/// The data extents mapped by `ino`, as (start, len).
fn extents_of(v: &mut Volume<MemoryDisk>, ino: u64) -> vec::Vec<(u64, u64)> {
    v.extent_maps()
        .data_extents
        .iter()
        .filter(|(_, (_, br))| matches!(br, BackRef::Data { ino: i, .. } if *i == ino))
        .map(|(&s, &(l, _))| (s, l))
        .collect()
}

fn assert_data(v: &mut Volume<MemoryDisk>, f: InodeRef, len: usize, byte: u8) {
    let mut b = vec![0u8; len];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == byte), "file data changed");
}

/// Fill most free space with a new file, so a block wrongly left free would
/// be reallocated and overwritten.
fn fill(v: &mut Volume<MemoryDisk>) {
    let root = v.root().unwrap();
    let g = v.create(root, b"filler", 0o644).unwrap();
    let mut off = 0u64;
    while v.write_at(g, off, &vec![0xeeu8; 64 * BLOCK]).is_ok() {
        off += 64 * BLOCK as u64;
    }
}

#[test]
fn repair_recreates_a_missing_data_extent_item_instead_of_freeing_its_blocks() {
    // Found by a fuzzer: rebuilding free space from the extent tree
    // alone freed blocks a file still mapped.
    let (mut v, _, f) = sample();
    let ext = extents_of(&mut v, f.ino);
    assert!(!ext.is_empty());
    v.store.begin().unwrap();
    for &(s, l) in &ext {
        v.store
            .delete(EXTENT_TREE, &Key::new(s, T_EXTENT, l))
            .unwrap();
    }
    v.store.commit((1, 0)).unwrap();
    let log = repaired(&mut v, RepairOptions::default());
    assert!(
        log.actions
            .iter()
            .any(|a| a.contains("recreated data extent")),
        "{:#?}",
        log.actions
    );
    assert!(v.in_use_but_free().unwrap().is_empty());
    assert_eq!(extents_of(&mut v, f.ino).len(), ext.len());
    fill(&mut v);
    assert_data(&mut v, f, 30_000, 3);
    clean(&mut v);
}

#[test]
fn repair_recreates_a_shared_data_extent_with_its_reference_count() {
    // A snapshot whose leaf diverged: the file's first extent is mapped
    // from two distinct leaves (refcount 2).
    let (mut v, _, f) = sample();
    v.snapshot(b"s", true).unwrap();
    v.write_at(f, 0, &[5u8; 100]).unwrap();
    clean(&mut v);
    let r = v.extent_maps();
    let shared: vec::Vec<(u64, u64)> = r
        .data_extents
        .iter()
        .filter(|(s, _)| r.data_refcounts.get(s).copied().unwrap_or(0) > 1)
        .map(|(&s, &(l, _))| (s, l))
        .collect();
    assert!(!shared.is_empty(), "the snapshot shares an extent");
    v.store.begin().unwrap();
    for &(s, l) in &shared {
        v.store
            .delete(EXTENT_TREE, &Key::new(s, T_EXTENT, l))
            .unwrap();
    }
    v.store.commit((1, 0)).unwrap();
    let log = repaired(&mut v, RepairOptions::default());
    assert!(
        log.actions.iter().any(|a| a.contains("refcount 2")),
        "{:#?}",
        log.actions
    );
    let mut b = vec![0u8; 100];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 5));
}

#[test]
fn repair_recreates_a_missing_metadata_extent_item_of_a_live_node() {
    let (mut v, _, f) = sample();
    let mut node = 0;
    v.store
        .walk(FIRST_SUBVOL, &mut |b, _| {
            node = b;
            Ok(())
        })
        .unwrap();
    v.store.begin().unwrap();
    v.store
        .delete(EXTENT_TREE, &Key::new(node, T_EXTENT, 1))
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    let log = repaired(&mut v, RepairOptions::default());
    assert!(
        log.actions
            .iter()
            .any(|a| a.contains("recreated metadata extent")),
        "{:#?}",
        log.actions
    );
    fill(&mut v);
    assert_data(&mut v, f, 30_000, 3);
    clean(&mut v);
}

#[test]
fn repair_never_frees_a_data_extent_whose_item_says_metadata() {
    // Found by a fuzzer: such an extent looked like a leaked
    // metadata extent, and repair freed blocks a file still mapped.
    let (mut v, _, f) = sample();
    let (s, l) = extents_of(&mut v, f.ino)[0];
    v.store.begin().unwrap();
    let item = ExtentItem {
        refcount: 1,
        crc: 0,
        flags: super::store::EXT_META,
        generation: 1,
        backref: BackRef::Meta {
            owner: FIRST_SUBVOL,
            level: 0,
        },
    };
    v.store
        .insert(EXTENT_TREE, Key::new(s, T_EXTENT, l), &item.encode())
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    assert!(!v.check().ok());
    let log = v.repair(RepairOptions::default()).unwrap();
    // The tree is right (REPAIR 3, step 3).
    assert!(
        log.actions.iter().any(|a| a.contains("was made again")),
        "{log:#?}"
    );
    assert!(log.after.ok(), "{log:#?}");
    assert!(v.in_use_but_free().unwrap().is_empty());
    fill(&mut v);
    assert_data(&mut v, f, 30_000, 3);
}

#[test]
fn range_set_ignores_empty_ranges() {
    // Found by a fuzzer: a zero-length mapping stored an empty range
    // that `first_overlap` returned forever without advancing.
    let mut s = super::store::RangeSet::default();
    s.insert(5, 0);
    assert_eq!(s.first_overlap(0, 10), None);
    s.insert(5, 2);
    s.insert(6, 0);
    assert_eq!(s.first_overlap(0, 10), Some((5, 7)));
    assert_eq!(s.first_overlap(7, 10), None);
    // An empty query overlaps nothing, even inside a range.
    assert_eq!(s.first_overlap(6, 6), None);
}

#[test]
fn repair_writes_nothing_when_extent_items_overlap() {
    // Found by a fuzzer: with free space untrustworthy, the repair's
    // own allocations landed on blocks in use.
    let (mut v, _, f) = sample();
    let (s, l) = extents_of(&mut v, f.ino)[0];
    assert!(l >= 2);
    v.store.begin().unwrap();
    let item = ExtentItem {
        refcount: 1,
        crc: 0,
        flags: super::store::EXT_DATA,
        generation: 1,
        backref: BackRef::Data {
            subvol: FIRST_SUBVOL,
            ino: f.ino,
            offset: 0,
        },
    };
    v.store
        .insert(EXTENT_TREE, Key::new(s + 1, T_EXTENT, 1), &item.encode())
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    let generation = v.store.committed.generation;
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.refused.iter().any(|r| r.contains("repair stopped")),
        "{:#?}",
        log.refused
    );
    assert!(log.actions.is_empty(), "{:#?}", log.actions);
    assert_eq!(
        v.store.committed.generation, generation,
        "nothing committed"
    );
    assert!(!log.after.ok());
    assert_data(&mut v, f, 30_000, 3);
}

#[test]
fn repair_writes_nothing_when_block_group_items_are_damaged() {
    // Found by a fuzzer: a group item below the data region
    // underflowed the rebuild's group arithmetic.
    let (mut v, _, f) = sample();
    v.store.begin().unwrap();
    v.store
        .insert(GROUP_TREE, Key::new(2, T_GROUP, 8), &[0; 64])
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    let generation = v.store.committed.generation;
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.refused
            .iter()
            .any(|r| r.contains("damaged block-group items")),
        "{:#?}",
        log.refused
    );
    assert!(log.actions.is_empty(), "{:#?}", log.actions);
    assert_eq!(
        v.store.committed.generation, generation,
        "nothing committed"
    );
    assert_data(&mut v, f, 30_000, 3);
}

#[test]
fn fsck_windows_agree_on_an_extent_crossing_a_group_boundary() {
    // Allocations never cross a block group, so only damage
    // makes an extent span two verification windows. The structural pass
    // reports it (REPAIR 2) under any window size, and the data pass then
    // does not run, so it never sees an extent spanning two windows.
    let mut v = vol(4096, 256);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 4096]).unwrap();
    clean(&mut v);
    let g = u64::from(v.store.label.block_group_blocks);
    let boundary = 8 * g;
    assert!(boundary + 2 < v.store.data_end());
    let s = boundary - 2;
    v.store.begin().unwrap();
    let item = ExtentItem {
        refcount: 1,
        crc: 0,
        flags: super::store::EXT_DATA,
        generation: 1,
        backref: BackRef::Data {
            subvol: FIRST_SUBVOL,
            ino: f.ino,
            offset: 1 << 20,
        },
    };
    v.store
        .insert(EXTENT_TREE, Key::new(s, T_EXTENT, 4), &item.encode())
        .unwrap();
    let fe = FileExtent::written(s, 4, 1);
    v.store
        .insert(
            FIRST_SUBVOL,
            Key::new(f.ino, T_EXTENT_DATA, 1 << 20),
            &fe.encode(),
        )
        .unwrap();
    // (The next group starts with its bitmaps: they stay as they are.)
    let mut crcs = vec::Vec::new();
    for b in s..s + 4 {
        let mut now = [0u8; BLOCK];
        v.store.dev.read_block(b, &mut now).unwrap();
        crcs.push(crate::storage::crc32c(&now));
    }
    v.csum_insert(s, &crcs).unwrap();
    v.store.commit((1, 0)).unwrap();

    let one = v.check_with(&super::fsck::CheckOptions { window_blocks: g });
    let whole = v.check_with(&super::fsck::CheckOptions {
        window_blocks: u64::MAX,
    });
    for r in [&one, &whole] {
        assert!(
            r.problems
                .iter()
                .any(|p| p == &alloc::format!("extent ({s},4) crosses a block group")),
            "{:#?}",
            r.problems
        );
    }
    assert_eq!(
        super::crash_tests::per_block_findings(&one),
        super::crash_tests::per_block_findings(&whole)
    );
}

/// When `/lost+found` exists but is not a directory, an
/// unreachable inode goes to `/lost+found.1`, and the file is left alone.
#[test]
fn repair_uses_another_lost_found_when_the_name_is_a_file() {
    let (mut v, d, f) = sample();
    let root = v.root().unwrap();
    let blocker = v.create(root, b"lost+found", 0o644).unwrap();
    v.write_at(blocker, 0, b"not a directory").unwrap();
    v.store.begin().unwrap();
    let e = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(d.ino, T_DIR_INDEX, 0))
        .unwrap()
        .unwrap();
    v.store.delete(FIRST_SUBVOL, &e.0).unwrap();
    let h = siphash24(&v.store.dir_hash_key_for_selected().unwrap(), b"f") & (u64::MAX >> 1);
    v.store
        .delete(FIRST_SUBVOL, &Key::new(d.ino, T_DIR_HASH, h))
        .unwrap();
    v.store
        .delete(FIRST_SUBVOL, &Key::new(f.ino, T_INODE_REF, d.ino))
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    repaired(&mut v, RepairOptions::default());
    let root = v.root().unwrap();
    assert_eq!(v.lookup(root, b"lost+found").unwrap(), blocker);
    let lf = v.lookup(root, b"lost+found.1").unwrap();
    let back = v
        .lookup(lf, alloc::format!("{}", f.ino).as_bytes())
        .unwrap();
    assert_eq!(back, f);
}

/// `trust_data` recomputes missing checksums of compressed
/// extents and of extent-backed xattr values too, not only of plain
/// extents.
#[test]
fn trust_data_covers_compressed_extents_and_xattr_values() {
    let dev = MemoryDisk::new(8192);
    let mut v =
        Volume::format_lz4(dev, super::tests::UUID, super::tests::HKEY, (1000, 0), 1024).unwrap();
    let root = v.root().unwrap();
    let z = v.create(root, b"z", 0o644).unwrap();
    v.set_compression(z, true).unwrap();
    let text: Vec<u8> = b"compressible "
        .iter()
        .cycle()
        .take(40_000)
        .copied()
        .collect();
    v.write_at(z, 0, &text).unwrap();
    v.set_xattr(z, b"user.big", &vec![7u8; 9000], 0).unwrap();
    clean(&mut v);
    // Every data block's checksum goes (the compressed extent's and the
    // xattr value's).
    let runs: Vec<(u64, u64)> = extents_of(&mut v, z.ino);
    assert!(!runs.is_empty());
    v.store.begin().unwrap();
    for (s, l) in &runs {
        v.store.csum_clear(*s, *l).unwrap();
    }
    v.store.commit((1, 0)).unwrap();
    repaired(
        &mut v,
        RepairOptions {
            raise_refcounts: false,
            trust_data: true,
            salvage: false,
            drop_tree: None,
        },
    );
    let mut b = vec![0u8; text.len()];
    v.read_at(z, 0, &mut b).unwrap();
    assert!(b == text);
    assert_eq!(v.get_xattr(z, b"user.big").unwrap(), vec![7u8; 9000]);
}

#[test]
fn salvage_reconciles_dir_hash_and_index_twins() {
    use crate::error::NxfsError;
    use crate::storage::BlockDevice;
    use alloc::collections::BTreeSet;
    use alloc::vec::Vec;

    type FileSpec = (Vec<u8>, InodeRef, Vec<u8>);

    let verify_salvage = |label: &str,
                          base: &MemoryDisk,
                          zero_blocks: &[u64],
                          expected: &[FileSpec],
                          lost_inodes: &BTreeSet<u64>,
                          sub: InodeRef| {
        let mut dev = base.clone();
        for &blk in zero_blocks {
            dev.write_block(blk, &[0u8; BLOCK]).unwrap();
        }
        let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
        assert!(!v.check().ok(), "{label}: zeroed leaf must be detected");
        let log = v
            .repair(RepairOptions {
                salvage: true,
                ..RepairOptions::default()
            })
            .unwrap();
        assert!(
            log.actions.iter().any(|a| a.contains("rebuilt subvolume")),
            "{label}: expected subvolume rebuild: {:#?}",
            log.actions
        );
        // (A file whose inode is in another leaf than its data: marked.)
        let marked =
            |r: &super::fsck::Report| r.problems.iter().all(|p| p.contains(": lost data, bytes "));
        assert_eq!(
            log.after.ok(),
            !log.lost.iter().any(|l| l.contains("bytes"))
        );
        assert!(
            marked(&log.after),
            "{label}: fsck not clean after salvage: {:#?}\nactions: {:#?}",
            log.after.problems,
            log.actions
        );

        let root = v.root().unwrap();
        let mut surviving = 0usize;
        for (name, orig_ref, content) in expected {
            if lost_inodes.contains(&orig_ref.ino) {
                assert_eq!(
                    v.lookup(root, name),
                    Err(NxfsError::NotFound),
                    "{label}: missing target inode {} must not be invented",
                    orig_ref.ino
                );
            } else {
                surviving += 1;
                let got = v.lookup(root, name).unwrap_or_else(|err| {
                    panic!(
                        "{label}: surviving name {:?} failed lookup: {err:?}",
                        alloc::string::String::from_utf8_lossy(name)
                    )
                });
                assert_eq!(got, *orig_ref, "{label}: inode mismatch for {name:?}");
                let mut buf = vec![0u8; content.len()];
                let n = v.read_at(got, 0, &mut buf).unwrap();
                assert_eq!(&buf[..n], content.as_slice(), "{label}: content mismatch");
            }
        }
        assert!(surviving > 0, "{label}: expected surviving files");
        assert_eq!(v.lookup(root, b"sub").unwrap(), sub, "{label}: sub dir");
        assert_eq!(v.getattr(root).unwrap().nlink, 3, "{label}: root nlink");

        // Directory listing matches surviving entries and creating a new
        // entry allocates a fresh index above every surviving index.
        let listed: BTreeSet<Vec<u8>> = v
            .readdir(root, 0, usize::MAX)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        for (name, orig_ref, _) in expected {
            assert_eq!(
                listed.contains(name),
                !lost_inodes.contains(&orig_ref.ino),
                "{label}: readdir mismatch for {name:?}"
            );
        }
        assert!(listed.contains(b"sub".as_slice()), "{label}: readdir sub");
        let extra = v.create(root, b"after-salvage", 0o644).unwrap();
        v.write_at(extra, 0, b"ok").unwrap();
        let r = v.check();
        assert!(marked(&r), "{label}: {:#?}", r.problems);
    };

    // Fixture 1: large directory spanning multiple hash-only, index-only and
    // child-inode leaves.
    let mut v = vol(8192, 1024);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 4096,
    })
    .unwrap();
    let root = v.root().unwrap();
    let mut expected_big: Vec<FileSpec> = Vec::new();
    for i in 0..260u32 {
        let name = alloc::format!("entry-name-{i:04}-file").into_bytes();
        let data = alloc::format!("payload-{i:04}-content").into_bytes();
        let f = v.create(root, &name, 0o644).unwrap();
        v.write_at(f, 0, &data).unwrap();
        expected_big.push((name, f, data));
    }
    let big_sub = v.mkdir(root, b"sub", 0o755).unwrap();
    let sub_file = v.create(big_sub, b"inside", 0o644).unwrap();
    v.write_at(sub_file, 0, b"sub-data").unwrap();
    v.sync().unwrap();
    clean(&mut v);

    let big_root_block = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    let mut hash_only_leaf = None;
    let mut index_only_leaf = None;
    let mut child_leaf = None;
    let mut child_lost = BTreeSet::new();
    // Inodes with any item in the child leaf: those whose INODE item is
    // elsewhere survive with lost data (holes), so content is not compared.
    let mut child_touched = BTreeSet::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |blk, node| {
            if blk == big_root_block {
                return Ok(());
            }
            let super::node::Body::Leaf(items) = &node.body else {
                return Ok(());
            };
            if items.is_empty() {
                return Ok(());
            }
            let has_hash = items
                .iter()
                .any(|(k, _)| k.objectid == ROOT_INO && k.ty == T_DIR_HASH);
            let has_index = items
                .iter()
                .any(|(k, _)| k.objectid == ROOT_INO && k.ty == T_DIR_INDEX);
            let has_other = items
                .iter()
                .any(|(k, _)| k.objectid != ROOT_INO || !matches!(k.ty, T_DIR_HASH | T_DIR_INDEX));
            if has_hash && !has_index && !has_other && hash_only_leaf.is_none() {
                hash_only_leaf = Some(blk);
            }
            if has_index && !has_hash && !has_other && index_only_leaf.is_none() {
                index_only_leaf = Some(blk);
            }
            if child_leaf.is_none()
                && !has_hash
                && !has_index
                && !items
                    .iter()
                    .any(|(k, _)| k.objectid == ROOT_INO || k.objectid == big_sub.ino)
                && items.iter().any(|(k, _)| k.ty == T_INODE)
            {
                child_leaf = Some(blk);
                for (k, _) in items {
                    child_touched.insert(k.objectid);
                    if k.ty == T_INODE {
                        child_lost.insert(k.objectid);
                    }
                }
            }
            Ok(())
        })
        .unwrap();
    let hash_only_leaf = hash_only_leaf.expect("a leaf holding only DIR_HASH items");
    let index_only_leaf = index_only_leaf.expect("a leaf holding only DIR_INDEX items");
    let child_leaf = child_leaf.expect("a leaf holding child inodes");
    assert!(!child_lost.is_empty());
    let big_disk = v.unmount().unwrap();

    let none_lost = BTreeSet::new();
    verify_salvage(
        "hash-only leaf",
        &big_disk,
        &[hash_only_leaf],
        &expected_big,
        &none_lost,
        big_sub,
    );
    verify_salvage(
        "index-only leaf",
        &big_disk,
        &[index_only_leaf],
        &expected_big,
        &none_lost,
        big_sub,
    );
    verify_salvage(
        "hash-only and index-only leaves together",
        &big_disk,
        &[hash_only_leaf, index_only_leaf],
        &expected_big,
        &none_lost,
        big_sub,
    );
    let expected_child: Vec<_> = expected_big
        .iter()
        .filter(|(_, r, _)| child_lost.contains(&r.ino) || !child_touched.contains(&r.ino))
        .cloned()
        .collect();
    verify_salvage(
        "child-inode leaf (dangling entries dropped)",
        &big_disk,
        &[child_leaf],
        &expected_child,
        &child_lost,
        big_sub,
    );

    // Fixture 2: single leaf holding BOTH DIR_HASH and DIR_INDEX items (and
    // the root inode, so salvage recreates ROOT_INO with next_index = 2 and
    // nlink = 2); surviving entries must be recovered from INODE_REF items.
    let mut v = vol(4096, 1024);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 4096,
    })
    .unwrap();
    let root = v.root().unwrap();
    let mut expected_small: Vec<FileSpec> = Vec::new();
    for i in 0..25u32 {
        let name = alloc::format!("b{i:02}").into_bytes();
        let data = alloc::format!("small-body-{i:02}").into_bytes();
        let f = v.create(root, &name, 0o644).unwrap();
        v.write_at(f, 0, &data).unwrap();
        expected_small.push((name, f, data));
    }
    let small_sub = v.mkdir(root, b"sub", 0o755).unwrap();
    v.sync().unwrap();
    clean(&mut v);

    let small_root_block = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    let mut both_leaf = None;
    let mut both_lost = BTreeSet::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |blk, node| {
            if blk == small_root_block {
                return Ok(());
            }
            let super::node::Body::Leaf(items) = &node.body else {
                return Ok(());
            };
            let has_hash = items
                .iter()
                .any(|(k, _)| k.objectid == ROOT_INO && k.ty == T_DIR_HASH);
            let has_index = items
                .iter()
                .any(|(k, _)| k.objectid == ROOT_INO && k.ty == T_DIR_INDEX);
            if has_hash && has_index && both_leaf.is_none() {
                both_leaf = Some(blk);
                for (k, _) in items {
                    if k.ty == T_INODE && k.objectid != ROOT_INO {
                        both_lost.insert(k.objectid);
                    }
                }
            }
            Ok(())
        })
        .unwrap();
    let both_leaf = both_leaf.expect("a leaf holding both DIR_HASH and DIR_INDEX items");
    assert!(
        !both_lost.contains(&small_sub.ino),
        "sub dir should live in a later leaf"
    );
    assert!(
        expected_small.len() - both_lost.len() >= 15,
        "most files should survive outside leaf 0"
    );
    let small_disk = v.unmount().unwrap();

    verify_salvage(
        "single leaf with both DIR_HASH and DIR_INDEX",
        &small_disk,
        &[both_leaf],
        &expected_small,
        &both_lost,
        small_sub,
    );
}

#[test]
fn repair_with_open_batch_and_salvage_commits_batch_before_planning() {
    use crate::storage::BlockDevice;

    // Plain repair with an open batched transaction: committing the batch
    // first prevents plan_missing_extents() from double-counting pending
    // batch allocations during rebuild_free_space().
    let (mut v, _, f) = sample();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let root = v.root().unwrap();
    let g = v.create(root, b"batched", 0o644).unwrap();
    v.write_at(g, 0, &vec![9u8; 2 * BLOCK]).unwrap();
    assert!(v.batch_pending());
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.after.ok(),
        "after repair: {:#?}\nactions: {:#?}",
        log.after.problems,
        log.actions
    );
    assert_data(&mut v, f, 30_000, 3);
    assert_data(&mut v, g, 2 * BLOCK, 9);
    clean(&mut v);

    // Salvage with an open batched transaction: committing the batch first
    // avoids Store::begin failing with Invalid inside salvage_one_subvolume().
    let mut v = vol(4096, 1024);
    let snap = v.snapshot(b"s", false).unwrap();
    v.select_subvol(snap).unwrap();
    let sroot = v.root().unwrap();
    for i in 0..80u32 {
        v.create(sroot, alloc::format!("sf{i:03}").as_bytes(), 0o644)
            .unwrap();
    }
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let mut default_nodes = alloc::collections::BTreeSet::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |b, _| {
            default_nodes.insert(b);
            Ok(())
        })
        .unwrap();
    let snap_root = v.store.root_of(snap).unwrap().block;
    let mut victim = None;
    v.store
        .walk(snap, &mut |b, node| {
            if b != snap_root
                && !default_nodes.contains(&b)
                && matches!(node.body, super::node::Body::Leaf(_))
            {
                victim = Some(b);
            }
            Ok(())
        })
        .unwrap();
    let victim = victim.expect("an unshared leaf in the snapshot subvolume");
    let mut dev = v.unmount().unwrap();
    dev.write_block(victim, &[0u8; BLOCK]).unwrap();

    let mut v = Volume::mount(dev, false, (5000, 0)).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    let root = v.root().unwrap();
    v.create(root, b"pending", 0o644).unwrap();
    assert!(v.batch_pending());
    let log = v
        .repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap();
    // Salvage of a lost directory leaf leaves DIR_HASH/DIR_INDEX mismatches
    // today with or without a batch (known salvage limit, tracked
    // separately), so this test only pins the batch behaviour: repair
    // proceeds (no Invalid from Store::begin) and the batch is kept.
    assert!(
        log.actions.iter().any(|a| a.contains("rebuilt subvolume")),
        "{:#?}",
        log.actions
    );
    assert!(v.lookup(root, b"pending").is_ok());
}

#[test]
fn repair_rebuilds_free_space_before_reclaiming_pending_orphans() {
    // Pending orphan whose data extent item is missing: step 1 must recreate
    // the missing extent and rebuild free space before step 2 reclaims it.
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"orphan", 0o644).unwrap();
    v.write_at(f, 0, &vec![4u8; 2 * BLOCK]).unwrap();
    let (s, l) = extents_of(&mut v, f.ino)[0];
    v.open(f).unwrap();
    v.unlink(root, b"orphan").unwrap();
    let dev = v.into_dev();
    let opts = MountOptions {
        defer_reclaim: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (5000, 0), &opts).unwrap();
    assert!(v.reclaim_pending().unwrap());
    v.store.begin().unwrap();
    v.store
        .delete(EXTENT_TREE, &Key::new(s, T_EXTENT, l))
        .unwrap();
    v.store.commit((5001, 0)).unwrap();
    let log = repaired(&mut v, RepairOptions::default());
    assert!(
        log.actions
            .iter()
            .any(|a| a.contains("recreated data extent")),
        "{:#?}",
        log.actions
    );
    assert!(!v.reclaim_pending().unwrap());

    // Pending orphan alongside overlapping extent items: repair must stop
    // without running reclamation or committing anything.
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let live = v.create(root, b"live", 0o644).unwrap();
    v.write_at(live, 0, &vec![6u8; 2 * BLOCK]).unwrap();
    let (ls, ll) = extents_of(&mut v, live.ino)[0];
    assert!(ll >= 2);
    let orph = v.create(root, b"orph", 0o644).unwrap();
    v.write_at(orph, 0, &[7u8; BLOCK]).unwrap();
    v.open(orph).unwrap();
    v.unlink(root, b"orph").unwrap();
    let dev = v.into_dev();
    let mut v = Volume::mount_with(dev, false, (5000, 0), &opts).unwrap();
    assert!(v.reclaim_pending().unwrap());
    v.store.begin().unwrap();
    let overlap = ExtentItem {
        refcount: 1,
        crc: 0,
        flags: super::store::EXT_DATA,
        generation: 1,
        backref: BackRef::Data {
            subvol: FIRST_SUBVOL,
            ino: live.ino,
            offset: 0,
        },
    };
    v.store
        .insert(
            EXTENT_TREE,
            Key::new(ls + 1, T_EXTENT, 1),
            &overlap.encode(),
        )
        .unwrap();
    v.store.commit((5001, 0)).unwrap();
    let generation = v.store.committed.generation;
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(
        log.refused.iter().any(|r| r.contains("repair stopped")),
        "{:#?}",
        log.refused
    );
    assert_eq!(
        v.store.committed.generation, generation,
        "nothing written when extents overlap"
    );
    assert!(v.reclaim_pending().unwrap());
}

#[test]
fn repair_relinks_unreachable_inode_when_lost_found_name_collides() {
    let (mut v, d, f) = sample();
    let root = v.root().unwrap();
    let lf = v.mkdir(root, b"lost+found", 0o700).unwrap();
    let b0_name = alloc::format!("{}", f.ino);
    let b1_name = alloc::format!("{}.1", f.ino);
    let b0 = v.create(lf, b0_name.as_bytes(), 0o644).unwrap();
    v.write_at(b0, 0, b"existing0").unwrap();
    let b1 = v.create(lf, b1_name.as_bytes(), 0o644).unwrap();
    v.write_at(b1, 0, b"existing1").unwrap();

    v.store.begin().unwrap();
    let e = v
        .store
        .seek_ge(FIRST_SUBVOL, &Key::new(d.ino, T_DIR_INDEX, 0))
        .unwrap()
        .unwrap();
    v.store.delete(FIRST_SUBVOL, &e.0).unwrap();
    let h = siphash24(&v.store.dir_hash_key_for_selected().unwrap(), b"f") & (u64::MAX >> 1);
    v.store
        .delete(FIRST_SUBVOL, &Key::new(d.ino, T_DIR_HASH, h))
        .unwrap();
    v.store
        .delete(FIRST_SUBVOL, &Key::new(f.ino, T_INODE_REF, d.ino))
        .unwrap();
    v.store.commit((1, 0)).unwrap();

    repaired(&mut v, RepairOptions::default());
    let root = v.root().unwrap();
    let lf = v.lookup(root, b"lost+found").unwrap();
    assert_eq!(v.lookup(lf, b0_name.as_bytes()).unwrap(), b0);
    assert_eq!(v.lookup(lf, b1_name.as_bytes()).unwrap(), b1);
    let back = v
        .lookup(lf, alloc::format!("{}.2", f.ino).as_bytes())
        .unwrap();
    assert_eq!(back, f);
    assert_data(&mut v, back, 30_000, 3);
}

/// Files over many commits, then bitmaps that show every data block
/// of them (and the subvolume's nodes) as free, and a remount: the mount now
/// holds those blocks back as "freed since an older commit".
fn live_blocks_listed_free(files: usize) -> (Volume<MemoryDisk>, Vec<(InodeRef, Vec<u8>)>) {
    let mut v = vol(8192, 2048);
    let root = v.root().unwrap();
    let mut kept = Vec::new();
    for i in 0..files {
        let f = v
            .create(root, alloc::format!("f{i}").as_bytes(), 0o644)
            .unwrap();
        let data = vec![i as u8 + 1; 5 * BLOCK + i];
        v.write_at(f, 0, &data).unwrap();
        kept.push((f, data));
    }
    let mut listed = Vec::new();
    let extents = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    for (k, val) in extents.unwrap() {
        if k.ty != T_EXTENT {
            continue;
        }
        // The core trees' own nodes change in this very commit.
        let live = match ExtentItem::decode(&k, &val).unwrap().backref {
            BackRef::Meta { owner, .. } => owner == FIRST_SUBVOL,
            _ => true,
        };
        if live {
            listed.push((k.objectid, k.offset));
        }
    }
    v.store.test_mark(&listed, false).unwrap();
    let dev = v.into_dev();
    (Volume::mount(dev, false, (2, 0)).unwrap(), kept)
}

fn assert_files(v: &mut Volume<MemoryDisk>, files: &[(InodeRef, Vec<u8>)]) {
    for (f, data) in files {
        let mut b = vec![0u8; data.len()];
        assert_eq!(v.read_at(*f, 0, &mut b).unwrap(), data.len());
        assert!(b == *data, "{f:?} changed");
    }
}

#[test]
fn repair_keeps_live_blocks_the_free_tree_lists_as_free() {
    let (mut v, files) = live_blocks_listed_free(20);
    let used = |v: &mut Volume<MemoryDisk>| -> usize {
        let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
        let held = v.store.test_held_ranges();
        let hit = |k: &Key| held.first_overlap(k.objectid, k.objectid + k.offset);
        let items = items.unwrap();
        items
            .iter()
            .filter(|(k, _)| k.ty == T_EXTENT && hit(k).is_some())
            .count()
    };
    assert!(used(&mut v) > 0, "the mount holds blocks in use");
    repaired(&mut v, RepairOptions::default());
    assert_eq!(used(&mut v), 0, "held back though in use");
    // The held-back blocks come up for discard over the next commits.
    let root = v.root().unwrap();
    for i in 0..12 {
        let name = alloc::format!("later{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &[9; 3 * BLOCK]).unwrap();
        assert_files(&mut v, &files);
    }
    clean(&mut v);
    let mut v = Volume::mount(v.into_dev(), false, (3, 0)).unwrap();
    assert_files(&mut v, &files);
    clean(&mut v);
}

#[test]
fn discard_skips_live_blocks_without_a_repair() {
    let (mut v, _) = live_blocks_listed_free(20);
    let before = v.store.deferred_blocks();
    assert!(before >= 100, "{before} blocks held back");
    // Commits that allocate next to nothing push the ring on.
    let root = v.root().unwrap();
    v.store.dev.record_discards(true);
    for i in 0..6 {
        v.setattr(root, Some(0o700 + i), None, None, None, None)
            .unwrap();
    }
    let extents = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    for (k, _) in extents.unwrap() {
        if k.ty == T_EXTENT {
            for &(s, n) in &v.store.dev.discard_log {
                assert!(
                    s + n <= k.objectid || k.objectid + k.offset <= s,
                    "discarded ({s}, {n}) inside live extent {k:?}"
                );
            }
        }
    }
    assert!(!v.store.dev.discard_log.is_empty(), "freed blocks still go");
}

#[test]
fn discard_leaves_out_every_extent_in_its_range() {
    let (mut v, _, f) = sample();
    let map = v.store.range(
        SV,
        Key::new(f.ino, T_EXTENT_DATA, 0),
        Key::new(f.ino, T_EXTENT_DATA + 1, 0),
        1,
    );
    let e = FileExtent::decode(&map.unwrap()[0].1).unwrap();
    let (s, n) = (e.disk_start, e.disk_len);
    assert!(n >= 8);
    // Free space around it, from the bitmaps.
    let free = v.store.free_runs().unwrap();
    let after = free.iter().map(|r| r.0).find(|&b| b > s).unwrap();
    v.store.dev.record_discards(true);
    // Inside the extent, from inside it to past its end, and all around it.
    v.store.discard_unused(s + 2, s + 4);
    assert!(v.store.dev.discard_log.is_empty());
    v.store.discard_unused(s + 2, after + 3);
    assert_eq!(v.store.dev.discard_log, [(after, 3)]);
    v.store.dev.discard_log.clear();
    let g = v.store.block_groups().unwrap()[1].0;
    v.store.discard_unused(g, g + 5);
    assert_eq!(v.store.dev.discard_log, [(g + 2, 3)], "behind the bitmaps");
    v.store.dev.discard_log.clear();
    v.store.discard_unused(FIRST_DATA_BLOCK, after + 1);
    let log = v.store.dev.discard_log.clone();
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    for (k, _) in items.unwrap() {
        for &(a, l) in log.iter().filter(|_| k.ty == T_EXTENT) {
            assert!(a + l <= k.objectid || k.objectid + k.offset <= a, "{k:?}");
        }
    }
    assert_eq!(log.last(), Some(&(after, 1)));
}

#[test]
fn salvage_corrects_the_free_tree_before_it_writes() {
    for snapshot in [false, true] {
        let (mut v, files) = live_blocks_listed_free(40);
        // A second subvolume tree with a damaged leaf, so salvage has work.
        if snapshot {
            v.snapshot(b"snap", true).unwrap();
        }
        let mut leaves = Vec::new();
        let root = v.store.root_of(FIRST_SUBVOL).unwrap().block;
        v.store
            .walk(FIRST_SUBVOL, &mut |b, n| {
                if n.is_leaf() && b != root {
                    leaves.push(b);
                }
                Ok(())
            })
            .unwrap();
        // The last leaf: the first ones hold the root directory.
        let bad = *leaves.last().expect("a tree of several leaves");
        let mut dev = v.into_dev();
        dev.write_block(bad, &[0; BLOCK]).unwrap();
        let mut v = Volume::mount(dev, false, (3, 0)).unwrap();
        let live: Vec<(InodeRef, Vec<u8>)> = files
            .into_iter()
            .filter(|(f, data)| {
                let mut b = vec![0u8; data.len()];
                v.read_at(*f, 0, &mut b).is_ok_and(|n| n == data.len()) && b == *data
            })
            .collect();
        assert!(live.len() >= 10, "{} files readable", live.len());
        let log = v
            .repair(RepairOptions {
                salvage: true,
                ..RepairOptions::default()
            })
            .unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert!(
            log.actions.iter().any(|a| a.contains("were shown as free")),
            "{log:#?}"
        );
        assert_files(&mut v, &live);
        let root = v.root().unwrap();
        for i in 0..6 {
            v.mkdir(root, alloc::format!("d{i}").as_bytes(), 0o755)
                .unwrap();
        }
        assert_files(&mut v, &live);
        clean(&mut v);
    }
}

/// A repair that must stop leaves the volume alone, also when it is closed:
/// nothing pending may be reclaimed with free space that is known to be wrong.
#[test]
fn close_after_a_refused_repair_writes_no_tree() {
    let (v, files) = live_blocks_listed_free(20);
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(v.into_dev(), false, (3, 0), &opts).unwrap();
    // A pending delete, and two extent items that overlap.
    v.snapshot(b"gone", true).unwrap();
    let id = v.list_subvols().unwrap().last().unwrap().id;
    v.delete_subvol(id).unwrap();
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let mut items = items.unwrap().into_iter().rev();
    let long = items.find(|(k, _)| k.ty == T_EXTENT && k.offset > 4);
    let (Key { objectid: s, .. }, item) = long.unwrap();
    v.store.begin().unwrap();
    let k = Key::new(s + 1, T_EXTENT, 2);
    v.store.insert(EXTENT_TREE, k, &item).unwrap();
    v.store.commit((4, 0)).unwrap();
    let mut v = Volume::mount_with(v.into_dev(), false, (5, 0), &opts).unwrap();
    assert!(v.reclaim_pending().unwrap());
    let before = v.store.generation();
    for salvage in [false, true] {
        let log = v
            .repair(RepairOptions {
                salvage,
                ..RepairOptions::default()
            })
            .unwrap();
        assert!(
            log.refused.iter().any(|r| r.contains("overlap")),
            "{log:#?}"
        );
    }
    assert_eq!(v.store.generation(), before);
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, true, (6, 0)).unwrap();
    // Only the clean mark.
    assert_eq!(v.store.generation(), before + 1);
    assert!(v.reclaim_pending().unwrap());
    assert_files(&mut v, &files);
}

#[test]
fn aborted_rebuild_holds_the_same_blocks_back_again() {
    let (mut v, files) = live_blocks_listed_free(20);
    let before = v.store.test_held_ranges().clone();
    let deferred = v.store.deferred_blocks();
    assert!(deferred > 100);
    v.store.begin().unwrap();
    v.store.rebuild_free_space(&[], false).unwrap();
    assert!(v.store.deferred_blocks() < deferred);
    v.store.abort();
    assert!(v.store.test_held_ranges().iter().eq(before.iter()));
    // So a caller that goes on still does not write over them.
    let root = v.root().unwrap();
    let f = v.create(root, b"next", 0o644).unwrap();
    v.write_at(f, 0, &vec![8; 200 * BLOCK]).unwrap();
    assert_files(&mut v, &files);
}

/// Salvage rebuilds two trees that shared a damaged leaf: each new tree
/// refers to the shared data, whose reference counts are then too low.
/// Pending deletes must not be reclaimed before the counts are right.
#[test]
fn salvage_with_pending_reclamation_keeps_shared_data() {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    // Pending: deleted files, or a deleted snapshot.
    for drop_snapshot in [false, true] {
        let v = vol(16_384, 4096);
        let mut v = Volume::mount_with(v.into_dev(), false, (2, 0), &opts).unwrap();
        let root = v.root().unwrap();
        let mut files = Vec::new();
        for i in 0..60usize {
            let name = alloc::format!("f{i:02}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            let data = vec![i as u8 + 1; 3 * BLOCK];
            // Every other block, so that the items fill several leaves.
            for b in 0..3 {
                let at = (b * 2 * BLOCK) as u64;
                v.write_at(f, at, &data[b * BLOCK..(b + 1) * BLOCK])
                    .unwrap();
            }
            files.push((name, f, i as u8 + 1));
        }
        let keep = v.snapshot(b"keep", false).unwrap();
        let gone = v.snapshot(b"gone", true).unwrap();
        // The last leaf all three share.
        let top = v.store.root_of(FIRST_SUBVOL).unwrap().block;
        let mut leaves = Vec::new();
        v.store
            .walk(FIRST_SUBVOL, &mut |b, n| {
                if n.is_leaf() && b != top {
                    leaves.push(b);
                }
                Ok(())
            })
            .unwrap();
        let bad = leaves[leaves.len() / 2];
        if drop_snapshot {
            v.delete_subvol(gone).unwrap();
        } else {
            for (name, _, _) in files.iter().skip(1).step_by(2) {
                v.unlink(root, name.as_bytes()).unwrap();
            }
        }
        assert!(v.reclaim_pending().unwrap());
        let mut dev = v.into_dev();
        dev.write_block(bad, &[0; BLOCK]).unwrap();
        let read = |v: &mut Volume<MemoryDisk>, f: InodeRef, x: u8| {
            let mut b = vec![0u8; 5 * BLOCK];
            v.read_at(f, 0, &mut b).is_ok_and(|n| {
                n == b.len()
                    && (0..5).all(|i| {
                        let want = if i % 2 == 0 { x } else { 0 };
                        b[i * BLOCK..(i + 1) * BLOCK].iter().all(|&y| y == want)
                    })
            })
        };
        let mut v = Volume::mount_with(dev, false, (3, 0), &opts).unwrap();
        let mut good = Vec::new();
        for sv in [FIRST_SUBVOL, keep] {
            v.select_subvol(sv).unwrap();
            for (name, f, x) in &files {
                if {
                    let r = v.root().unwrap();
                    v.lookup(r, name.as_bytes())
                }
                .is_ok()
                    && read(&mut v, *f, *x)
                {
                    good.push((sv, *f, *x));
                }
            }
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
        assert!(good.len() > 40, "{} readable", good.len());
        let log = v
            .repair(RepairOptions {
                salvage: true,
                ..RepairOptions::default()
            })
            .unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert!(log.actions.iter().any(|a| a.contains("rebuilt subvolume")));
        assert!(log.actions.iter().any(|a| a.contains("reclaimed")));
        let mut v = Volume::mount(v.unmount().unwrap(), false, (4, 0)).unwrap();
        for (sv, f, x) in good {
            v.select_subvol(sv).unwrap();
            assert!(read(&mut v, f, x), "subvolume {sv} {f:?} lost");
        }
        clean(&mut v);
    }
}

/// Without `raise_refcounts`, a count that is too low stops everything that
/// could drop a reference; with it, the count is raised before that.
#[test]
fn low_refcounts_are_settled_before_anything_is_reclaimed() {
    let opts = MountOptions {
        reclaim_on_request: true,
        ..MountOptions::default()
    };
    let v = vol(4096, 1024);
    let mut v = Volume::mount_with(v.into_dev(), false, (2, 0), &opts).unwrap();
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..6u8 {
        let f = v.create(root, &[b'a' + i], 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 3 * BLOCK]).unwrap();
        files.push((f, vec![i + 1; 3 * BLOCK]));
    }
    let snap = v.snapshot(b"gone", true).unwrap();
    // Change the leaves, so both trees refer to the data.
    for (f, _) in &files {
        v.setattr(*f, Some(0o600), None, None, None, None).unwrap();
    }
    v.delete_subvol(snap).unwrap();
    v.store.begin().unwrap();
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let mut lowered = 0;
    for (k, val) in items.unwrap() {
        if k.ty != T_EXTENT {
            continue;
        }
        let mut e = ExtentItem::decode(&k, &val).unwrap();
        if matches!(e.backref, BackRef::Data { .. }) && e.refcount == 2 {
            e.refcount = 1;
            v.store.insert(EXTENT_TREE, k, &e.encode()).unwrap();
            lowered += 1;
        }
    }
    v.store.commit((3, 0)).unwrap();
    assert!(lowered >= 5, "{lowered} shared extents");
    let dev = v.into_dev();
    let mut v = Volume::mount_with(dev, false, (4, 0), &opts).unwrap();
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(!log.after.ok());
    assert!(
        log.refused.iter().any(|r| r.contains("--raise-refcounts")),
        "{log:#?}"
    );
    assert!(v.reclaim_pending().unwrap(), "still pending");
    assert_files(&mut v, &files);
    let log = v
        .repair(RepairOptions {
            raise_refcounts: true,
            ..RepairOptions::default()
        })
        .unwrap();
    assert!(log.after.ok(), "{log:#?}");
    assert!(!v.reclaim_pending().unwrap());
    assert_files(&mut v, &files);
    clean(&mut v);
}

type Readable = Vec<(u64, InodeRef, u8)>;

/// The files of every live subvolume that read back as written.
fn readable(v: &mut Volume<MemoryDisk>, files: &[(InodeRef, u8)]) -> Readable {
    let mut out = Vec::new();
    for sv in v.list_subvols().unwrap() {
        if sv.deleting || v.select_inner(sv.id).is_err() {
            continue;
        }
        for &(f, x) in files {
            let mut b = vec![0u8; 5 * BLOCK];
            let ok = v.getattr(f).is_ok_and(|a| a.nlink > 0)
                && v.read_at(f, 0, &mut b) == Ok(5 * BLOCK)
                && (0..5).all(|i| {
                    let want = if i % 2 == 0 { x } else { 0 };
                    b[i * BLOCK..(i + 1) * BLOCK].iter().all(|&y| y == want)
                });
            if ok {
                out.push((sv.id, f, x));
            }
        }
    }
    v.select_inner(FIRST_SUBVOL).unwrap();
    out
}

/// Repair, with any option, of volumes with snapshots, pending deletes, a
/// damaged tree node and wrong space accounting, all at once: what could be
/// read before can be read after it, after closing the volume, and after the
/// next session has written. (Low reference counts without the option to
/// raise them must stop all freeing; that volume is only read again.)
#[test]
fn repair_never_loses_a_readable_file() {
    let (mut repaired, mut salvaged, mut stopped) = (0, 0, 0);
    for seed in 0..300u64 {
        let mut rng = super::tests::Rng(seed * 6_700_417 + 11);
        let opts = MountOptions {
            reclaim_on_request: true,
            ..MountOptions::default()
        };
        let v = vol(16_384, 4096);
        let mut v = Volume::mount_with(v.into_dev(), false, (2, 0), &opts).unwrap();
        let root = v.root().unwrap();
        let mut files = Vec::new();
        for i in 0..24usize {
            let name = alloc::format!("f{i:02}");
            let f = v.create(root, name.as_bytes(), 0o644).unwrap();
            for b in 0..3u64 {
                let at = b * 2 * BLOCK as u64;
                v.write_at(f, at, &[i as u8 + 1; BLOCK]).unwrap();
            }
            files.push((f, i as u8 + 1));
        }
        for name in [&b"s1"[..], b"s2"] {
            if rng.below(3) > 0 {
                v.snapshot(name, rng.below(2) == 0).unwrap();
            }
        }
        // Copy some shared leaves, delete some files, drop a snapshot.
        for (i, file) in files.iter().enumerate() {
            match rng.below(6) {
                0 => {
                    let name = alloc::format!("f{i:02}");
                    v.unlink(root, name.as_bytes()).unwrap();
                }
                1 => {
                    v.setattr(file.0, Some(0o600), None, None, None, None)
                        .unwrap();
                }
                _ => {}
            }
        }
        let snaps: Vec<u64> = v.list_subvols().unwrap().iter().map(|s| s.id).collect();
        if snaps.len() > 2 && rng.below(2) == 0 {
            v.delete_subvol(snaps[1 + rng.below(2) as usize]).unwrap();
        }
        let damage = rng.below(5);
        for _ in 0..damage {
            damage_accounting(&mut v, &mut rng);
        }
        // A damaged leaf of a live subvolume.
        let live: Vec<u64> = v
            .list_subvols()
            .unwrap()
            .iter()
            .filter(|s| !s.deleting)
            .map(|s| s.id)
            .collect();
        let tree = live[rng.below(live.len() as u64) as usize];
        let mut leaves = Vec::new();
        let top = v.store.root_of(tree).unwrap().block;
        v.store
            .walk(tree, &mut |b, n| {
                if n.is_leaf() && b != top {
                    leaves.push(b);
                }
                Ok(())
            })
            .unwrap();
        let salvage = rng.below(2) == 0;
        let mut dev = v.into_dev();
        if salvage && !leaves.is_empty() {
            let bad = leaves[rng.below(leaves.len() as u64) as usize];
            dev.write_block(bad, &[0; BLOCK]).unwrap();
        }
        let mut v = Volume::mount_with(dev, false, (3, 0), &opts).unwrap();
        let before = readable(&mut v, &files);
        let ropts = RepairOptions {
            salvage,
            raise_refcounts: rng.below(2) == 0,
            trust_data: rng.below(2) == 0,
            drop_tree: None,
        };
        // An error writes nothing more; the volume is dropped, as the CLI does.
        let (dev, ok) = match v.repair(ropts) {
            Ok(log) => {
                let ok = log.after.ok();
                salvaged += usize::from(log.actions.iter().any(|a| a.contains("rebuilt")));
                (v.unmount().unwrap(), ok)
            }
            Err(e) => {
                assert_eq!(e, NxfsError::Corrupted, "seed {seed}");
                (v.into_dev(), false)
            }
        };
        let mut v = Volume::mount(dev, !ok, (4, 0)).unwrap();
        if ok {
            repaired += 1;
            let root = v.root().unwrap();
            for i in 0..8 {
                let name = alloc::format!("new{i}");
                let f = v.create(root, name.as_bytes(), 0o644).unwrap();
                v.write_at(f, 0, &[200; 6 * BLOCK]).unwrap();
            }
        } else {
            stopped += 1;
        }
        let after = readable(&mut v, &files);
        let lost: Vec<_> = before.iter().filter(|x| !after.contains(x)).collect();
        assert!(lost.is_empty(), "seed {seed} {ropts:?}: lost {lost:?}");
    }
    assert!(
        repaired > 150 && salvaged > 60 && stopped > 10,
        "{repaired} repaired, {salvaged} salvaged, {stopped} stopped"
    );
}

/// One wrong item in the space accounting, with valid checksums.
fn damage_accounting(v: &mut Volume<MemoryDisk>, rng: &mut super::tests::Rng) {
    let items = v.store.range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX);
    let mut items = items.unwrap();
    // The core trees' own nodes change in the damaging commit itself.
    items.retain(|(k, val)| {
        k.ty == T_EXTENT
            && match ExtentItem::decode(k, val).unwrap().backref {
                BackRef::Meta { owner, .. } => owner >= FIRST_SUBVOL,
                _ => true,
            }
    });
    let (k, val) = items[rng.below(items.len() as u64) as usize].clone();
    let mut e = ExtentItem::decode(&k, &val).unwrap();
    let runs = v.store.free_runs().unwrap();
    let run = runs[rng.below(runs.len() as u64) as usize];
    let kind = rng.below(6);
    let more = 1 + rng.below(3);
    v.store.begin().unwrap();
    match kind {
        1 | 2 => {
            v.store.delete(EXTENT_TREE, &k).unwrap();
        }
        3 => {
            e.refcount += more;
            v.store.insert(EXTENT_TREE, k, &e.encode()).unwrap();
        }
        4 => {
            e.refcount = (e.refcount - 1).max(1);
            v.store.insert(EXTENT_TREE, k, &e.encode()).unwrap();
        }
        _ => {}
    }
    let mut done = v.store.commit((3, 0));
    if done.is_ok() {
        done = match kind {
            0 | 2 => v.store.test_mark(&[(k.objectid, k.offset)], false),
            5 => v.store.test_mark(&[run], true),
            _ => Ok(()),
        };
    }
    // Earlier damage can make these commits refuse, with nothing written.
    if done.is_err() {
        v.store.abort();
        assert!(!v.store.needs_remount());
    }
}

/// Salvage interrupted between two trees that shared a damaged leaf, then a
/// normal mount that deletes the live files: the snapshot keeps its own.
#[test]
fn salvage_cut_between_two_trees_does_not_endanger_a_snapshot() {
    let mut v = vol(16_384, 4096);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..60usize {
        let name = alloc::format!("f{i:02}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        for b in 0..3u64 {
            v.write_at(f, b * 2 * BLOCK as u64, &[i as u8 + 1; BLOCK])
                .unwrap();
        }
        files.push((f, i as u8 + 1));
    }
    let snap = v.snapshot(b"snap", true).unwrap();
    let mut leaves = Vec::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |b, n| {
            if n.is_leaf() {
                leaves.push(b);
            }
            Ok(())
        })
        .unwrap();
    assert!(leaves.len() > 3);
    let mut dev = v.into_dev();
    dev.write_block(leaves[leaves.len() / 2], &[0; BLOCK])
        .unwrap();
    let opts = RepairOptions {
        salvage: true,
        ..RepairOptions::default()
    };
    // Each call copies one batch and is then cut off, so every state between
    // two commits is met.
    for cuts in 1..=4 {
        let mount = MountOptions {
            reclaim_on_request: true,
            ..MountOptions::default()
        };
        let mut v = Volume::mount_with(dev.clone(), false, (3, 0), &mount).unwrap();
        let before: Readable = readable(&mut v, &files);
        let before: Vec<_> = before.into_iter().filter(|x| x.0 == snap).collect();
        assert!(before.len() > 20);
        Volume::<MemoryDisk>::test_stop_salvage_after_batch(true);
        let mut cut_dev = v.into_dev();
        for _ in 0..cuts {
            let mut v = Volume::mount_with(cut_dev, false, (3, 0), &mount).unwrap();
            let _ = v.repair(opts);
            cut_dev = v.into_dev();
        }
        Volume::<MemoryDisk>::test_stop_salvage_after_batch(false);
        let mut v = Volume::mount(cut_dev, false, (4, 0)).unwrap();
        let root = v.root().unwrap();
        for i in 0..60usize {
            let _ = v.unlink(root, alloc::format!("f{i:02}").as_bytes());
        }
        let _ = v.sync();
        for i in 0..30 {
            let name = alloc::format!("new{i}");
            // The live tree may still be the damaged one.
            if let Ok(f) = v.create(root, name.as_bytes(), 0o644) {
                let _ = v.write_at(f, 0, &[250; 6 * BLOCK]);
            }
        }
        let after = readable(&mut v, &files);
        let lost = before.iter().filter(|x| !after.contains(x)).count();
        assert_eq!(lost, 0, "{cuts} cuts: {lost} of {} lost", before.len());
        // And a repair that is not cut leaves nothing to do.
        let log = v.repair(opts).unwrap();
        assert!(log.after.ok(), "{cuts} cuts: {log:#?}");
        let after = readable(&mut v, &files);
        assert!(before.iter().all(|x| after.contains(x)));
    }
}

/// Lost extents leave their checksums behind. Data written to the same
/// blocks after a repair must not be compared with them.
#[test]
fn repair_removes_the_checksums_of_free_blocks() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..10u8 {
        let f = v.create(root, &[b'a' + i], 0o644).unwrap();
        v.write_at(f, 0, &[i + 1; 7 * BLOCK]).unwrap();
        files.push(f);
    }
    let mut listed = Vec::new();
    v.store.begin().unwrap();
    for f in files.iter().step_by(2) {
        let map = Key::new(f.ino, T_EXTENT_DATA, 0);
        let val = v.store.get(SV, &map).unwrap().unwrap();
        let e = FileExtent::decode(&val).unwrap();
        v.store.delete(SV, &map).unwrap();
        let k = Key::new(e.disk_start, T_EXTENT, e.disk_len);
        assert!(v.store.delete(EXTENT_TREE, &k).unwrap());
        listed.push((e.disk_start, e.disk_len));
    }
    v.store.commit((2, 0)).unwrap();
    v.store.test_mark(&listed, false).unwrap();
    let mut v = Volume::mount(v.into_dev(), false, (3, 0)).unwrap();
    let log = repaired(&mut v, RepairOptions::default());
    assert!(
        log.actions.iter().any(|a| a.contains("checksums of")),
        "{log:#?}"
    );
    // Other sizes, so that new and old checksum items would overlap.
    let root = v.root().unwrap();
    for i in 0..200usize {
        let name = alloc::format!("n{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        let n = 1 + i % 5;
        if v.write_at(f, 0, &vec![i as u8; n * BLOCK]).is_err() {
            break;
        }
        for b in 0..n {
            let mut buf = [0u8; BLOCK];
            v.read_at(f, (b * BLOCK) as u64, &mut buf).unwrap();
            assert!(buf.iter().all(|&x| x == i as u8));
        }
    }
    clean(&mut v);
}

/// A write over leftover checksums replaces them, without any repair.
#[test]
fn write_replaces_leftover_checksums() {
    let (mut v, _, _) = sample();
    let runs = v.store.free_runs().unwrap();
    v.store.begin().unwrap();
    for &(s, l) in &runs {
        let n = l.min(600) as usize;
        v.csum_insert(s, &vec![0x5a; n]).unwrap();
    }
    v.store.commit((2, 0)).unwrap();
    let root = v.root().unwrap();
    for i in 0..120usize {
        let name = alloc::format!("n{i}");
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        let n = 1 + i % 7;
        v.write_at(f, 0, &vec![i as u8; n * BLOCK]).unwrap();
        for b in 0..n {
            let mut buf = [0u8; BLOCK];
            v.read_at(f, (b * BLOCK) as u64, &mut buf).unwrap();
            assert!(buf.iter().all(|&x| x == i as u8), "file {i} block {b}");
        }
    }
    let report = v.check();
    let bad = |p: &&alloc::string::String| !p.contains("csum for unreferenced");
    assert_eq!(report.problems.iter().filter(bad).count(), 0, "{report:#?}");
    assert!(v.repair(RepairOptions::default()).unwrap().after.ok());
}
