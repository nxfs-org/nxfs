// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Which commit a mount takes, and what it may then do with the volume (FORMAT
//! 3.3 and 3.4, COMPATIBILITY 3). The engine and the boot reader must agree.

use alloc::vec::Vec;

use super::boot::{BootScratch, BootVolume};
use super::crypt_store_tests::tamper;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::mount_slot_tests::{Disk, load, save};
use super::relink::change_slots;
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::format::feature::{FeatureSet, Unknown};
use crate::format::node::seal_node;
use crate::format::ptr::Ptr24;
use crate::format::registry::{self, RECORD_GROWN, RECORD_NAME};
use crate::format::slot::SlotMut;
use crate::storage::{BlockDevice, MemoryDisk};

const T: (u64, u32) = (7, 0);

/// A volume with the files `f0` … `f5`, a commit for each.
fn six_commits() -> MemoryDisk {
    let mut v = vol(4096, 1024);
    for i in 0..6 {
        save(&mut v, &format!("f{i}"), b"data");
        v.sync().unwrap();
    }
    v.into_dev()
}

fn mount(dev: &MemoryDisk) -> Result<Volume<MemoryDisk>> {
    Volume::mount(dev.clone(), false, T)
}

fn block(dev: &MemoryDisk, b: u64) -> [u8; BLOCK] {
    let mut buf = [0; BLOCK];
    dev.read_block(b, &mut buf).unwrap();
    buf
}

fn nothing_written(v: Volume<MemoryDisk>, before: &MemoryDisk) {
    let after = v.into_dev();
    let changed = (0..before.total_blocks()).find(|&b| block(&after, b) != block(before, b));
    assert_eq!(changed, None, "something was written");
}

/// The commit that a boot loader would start from.
fn booted(dev: &MemoryDisk) -> Result<u64> {
    let mut sc = BootScratch::default();
    let boot = BootVolume::open(dev, &mut sc)?;
    Ok(boot.generation())
}

fn with_bit(dev: &MemoryDisk, field: usize, bit: u8) -> MemoryDisk {
    let mut dev = dev.clone();
    change_slots(&mut dev, 4096, &|b| {
        let mut set = FeatureSet(b[field..field + 32].try_into().unwrap());
        set.insert(bit);
        b[field..field + 32].copy_from_slice(&set.0);
    });
    dev
}

fn with_record(dev: &MemoryDisk, tag: u16, class: u8, version: u8, data: &[u8]) -> MemoryDisk {
    let mut dev = dev.clone();
    change_slots(&mut dev, 4096, &|b| {
        let mut at = usize::from(get_u16(b, 10));
        while get_u16(b, at) != 0 {
            at += 8 + (get_u32(b, at + 4) as usize).next_multiple_of(8);
        }
        put_u16(b, at, tag);
        (b[at + 2], b[at + 3]) = (class, version);
        put_u32(b, at + 4, data.len() as u32);
        b[at + 8..][..data.len()].copy_from_slice(data);
    });
    dev
}

const INCOMPAT: usize = 48;
const RO_COMPAT: usize = 80;

/// What a later version has turned on decides alone what may be done.
#[test]
fn unknown_features_and_records_decide_what_may_be_done() {
    let dev = six_commits();
    let newest = mount(&dev).unwrap().store.generation();

    // Not local: nobody reads it.
    let d = with_bit(&dev, INCOMPAT, 100);
    for ro in [false, true] {
        let r = Volume::mount(d.clone(), ro, T);
        assert_eq!(r.err(), Some(NxfsError::NotSupported));
    }
    assert_eq!(booted(&d), Err(NxfsError::NotSupported));

    // Local: only whoever asks for reading gets it.
    let d = with_bit(&dev, INCOMPAT, 200);
    assert_eq!(mount(&d).err(), Some(NxfsError::NotSupported));
    assert_eq!(booted(&d), Ok(newest));
    let mut v = Volume::mount(d, true, T).unwrap();
    assert_eq!(load(&mut v, "f5", 4), Ok(b"data".to_vec()));
    assert_eq!(v.remount(false, T), Err(NxfsError::ReadOnly));
    let feature = |class, bit| Unknown::Feature {
        class,
        bit,
        name: None,
    };
    let why = WhyReadOnly::LaterVersion(vec![feature(registry::Class::Incompat, 200)]);
    assert_eq!(v.why_read_only(), Some(&why));

    // Whoever does not know it may read.
    let d = with_bit(&dev, RO_COMPAT, 9);
    let mut v = mount(&d).unwrap();
    let why = WhyReadOnly::LaterVersion(vec![feature(registry::Class::RoCompat, 9)]);
    assert_eq!(v.why_read_only(), Some(&why));
    assert_eq!(load(&mut v, "f5", 4), Ok(b"data".to_vec()));
    let root = v.root().unwrap();
    assert_eq!(v.create(root, b"n", 0o644), Err(NxfsError::ReadOnly));
    let r = v.repair(RepairOptions::default());
    assert_eq!(r.err(), Some(NxfsError::ReadOnly));
    nothing_written(v, &d);
    assert_eq!(booted(&d), Ok(newest));

    // Records by their class, known or not.
    for (tag, version) in [(900, 1), (RECORD_NAME, 9)] {
        let d = with_record(&dev, tag, 0, version, b"later");
        let mut v = mount(&d).unwrap();
        assert!(!v.is_read_only());
        save(&mut v, "more", b"data");
        v.sync().unwrap();
        let mut v = mount(&v.unmount().unwrap()).unwrap();
        assert_eq!(v.store.record(tag).unwrap(), b"later", "it stays");
        clean(&mut v);
    }
    let v = mount(&with_record(&dev, 900, 1, 1, b"later")).unwrap();
    let why = WhyReadOnly::LaterVersion(vec![Unknown::Record {
        tag: 900,
        class: 1,
        version: 1,
    }]);
    assert_eq!(v.why_read_only(), Some(&why));
    for class in [2, 3, 77] {
        let d = with_record(&dev, 900, class, 1, b"later");
        for ro in [false, true] {
            let r = Volume::mount(d.clone(), ro, T);
            assert_eq!(r.err(), Some(NxfsError::NotSupported), "class {class}");
        }
    }
}

/// If the trees of the newest commit are damaged, the one before is shown, and
/// nothing is written: a commit on top of it would destroy the newest one.
#[test]
fn a_damaged_newest_commit_shows_the_one_before() {
    let dev = six_commits();
    let v = mount(&dev).unwrap();
    let newest = v.store.generation();
    let commit = v.store.committed;
    drop(v);
    for root in [commit.root_tree, commit.extent_tree, commit.group_tree] {
        let mut d = dev.clone();
        d.write_block(root.block, &[0x55; BLOCK]).unwrap();
        let mut v = mount(&d).unwrap();
        assert!(v.store.generation() < newest);
        let why = WhyReadOnly::NewestDamaged(newest);
        assert_eq!(v.why_read_only(), Some(&why));
        assert_eq!(load(&mut v, "f0", 4), Ok(b"data".to_vec()));
        assert_eq!(v.remount(false, T), Err(NxfsError::ReadOnly));
        let r = v.repair(RepairOptions::default());
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        assert!(!v.check().ok());
        nothing_written(v, &d);
    }
}

/// If the nodes are good and the default subvolume cannot be opened all the same, a boot
/// loader says so: the system of an older commit would start without a word.
#[test]
fn a_default_that_cannot_be_opened_is_not_an_older_commit() {
    let mut v = Volume::mount(six_commits(), false, T).unwrap();
    let key = Key::new(0, T_DEFAULT_SUBVOL, 0);
    for (value, why) in [
        (&b"junk"[..], NxfsError::Corrupted),
        (&999u64.to_le_bytes(), NxfsError::NotFound),
    ] {
        tamper(&mut v, |v| {
            v.store.insert(ROOT_TREE, key, value).unwrap();
        });
        let mut sc = BootScratch::default();
        let boot = BootVolume::open(&v.store.dev, &mut sc).unwrap();
        assert_eq!(boot.generation(), v.store.generation());
        assert_eq!(boot.subvolume(), Err(why));
        assert_eq!(boot.lookup(b"/f5", &mut sc).err(), Some(why));
    }
    tamper(&mut v, |v| {
        v.store.delete(ROOT_TREE, &key).unwrap();
    });
    assert_eq!(booted(&v.store.dev), Ok(v.store.generation()));
}

/// An older commit with something that this version does not know is passed over.
#[test]
fn an_older_commit_of_a_later_version_is_not_shown() {
    let dev = six_commits();
    let v = mount(&dev).unwrap();
    let (newest, root) = (v.store.generation(), v.store.committed.root_tree);
    drop(v);
    let mut d = dev;
    d.write_block(root.block, &[0x55; BLOCK]).unwrap();
    let shown = mount(&d).unwrap().store.generation();
    let mut later = d.clone();
    change_slots(&mut later, 4096, &|b| {
        if get_u64(b, 32) == shown {
            b[INCOMPAT + 100 / 8] |= 1 << (100 % 8);
        }
    });
    assert_eq!(booted(&d), Ok(shown));
    let v = mount(&later).unwrap();
    assert!(v.store.generation() < shown);
    let why = WhyReadOnly::NewestDamaged(newest);
    assert_eq!(v.why_read_only(), Some(&why));
    assert!(booted(&later).unwrap() < shown);
}

/// A node of a later version is good: an older commit is no answer to it, and it is not
/// called damaged.
#[test]
fn a_newest_commit_with_a_later_node_is_not_replaced_by_an_older_one() {
    let mut dev = six_commits();
    let v = mount(&dev).unwrap();
    let (newest, root) = (v.store.generation(), v.store.committed.root_tree);
    drop(v);
    let mut b = block(&dev, root.block);
    b[50] = 2;
    let crc = seal_node(&mut b);
    dev.write_block(root.block, &b).unwrap();
    change_slots(&mut dev, 4096, &|s| {
        if get_u64(s, 32) == newest {
            let root = TreePtr { crc, ..root };
            SlotMut::over(&mut s[..])
                .unwrap()
                .set_root_tree(Ptr24(root));
        }
    });
    for ro in [false, true] {
        let r = Volume::mount(dev.clone(), ro, T);
        assert_eq!(r.err(), Some(NxfsError::NotSupported));
    }
    assert_eq!(booted(&dev), Err(NxfsError::NotSupported));
}

/// Two good slots of the newest commit that say different things.
#[test]
fn two_different_newest_slots_are_only_read() {
    let dev = six_commits();
    let newest = mount(&dev).unwrap().store.generation();
    let [a, b] = slot_blocks(4096, newest % RING_SLOTS);
    let mut changed = dev.clone();
    change_slots(&mut changed, 4096, &|s| {
        // (The time of the commit.)
        s[264] ^= 1;
    });
    for place in [a, b] {
        let mut d = dev.clone();
        d.write_block(place, &block(&changed, place)).unwrap();
        let mut v = mount(&d).unwrap();
        let why = WhyReadOnly::SlotsDiffer(newest);
        assert_eq!(v.why_read_only(), Some(&why));
        assert_eq!(load(&mut v, "f5", 4), Ok(b"data".to_vec()));
        let r = v.check();
        assert!(r.problems.iter().any(|p| p.contains("differ")), "{r:#?}");
        let r = v.repair(RepairOptions::default());
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        nothing_written(v, &d);
    }
}

/// Without the first ring the second one is found by the labels, but a newer
/// commit may be lost. Only repair goes on from it.
#[test]
fn a_lost_first_ring_is_written_again_by_repair_only() {
    let good = six_commits();
    let newest = mount(&good).unwrap().store.generation();
    for extra in [0, 1000] {
        // (Also on a device that is larger than the volume.)
        let mut dev = MemoryDisk::new(4096 + extra);
        for b in 0..4096 {
            dev.write_block(b, &block(&good, b)).unwrap();
        }
        for i in 0..RING_SLOTS {
            dev.write_block(RING_A + i, &[0x77; BLOCK]).unwrap();
        }
        assert_eq!(booted(&dev), Ok(newest));
        let mut v = mount(&dev).unwrap();
        assert_eq!(v.store.generation(), newest);
        let why = WhyReadOnly::FirstRingLost { read: true };
        assert_eq!(v.why_read_only(), Some(&why));
        assert_eq!(v.remount(false, T), Err(NxfsError::ReadOnly));
        assert!(!v.check().ok());
        nothing_written(v, &dev);

        // Whoever asked for reading only gets no repair.
        let mut v = Volume::mount(dev.clone(), true, T).unwrap();
        let r = v.repair(RepairOptions::default());
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        nothing_written(v, &dev);

        let mut v = mount(&dev).unwrap();
        let log = v.repair(RepairOptions::default()).unwrap();
        assert!(log.after.ok(), "{log:#?}");
        assert!(log.actions[0].contains("first ring"), "{log:#?}");
        assert!(!v.is_read_only() && v.why_read_only().is_none());
        save(&mut v, "more", b"data");
        let mut v = mount(&v.unmount().unwrap()).unwrap();
        assert!(!v.is_read_only());
        assert_eq!(load(&mut v, "f5", 4), Ok(b"data".to_vec()));
        assert_eq!(load(&mut v, "more", 4), Ok(b"data".to_vec()));
        clean(&mut v);
    }
}

/// After a clean unmount both copies of the newest commit must be there. The commits
/// of the next session promise that only for themselves: a check during it does not go
/// by how the volume was unmounted before.
#[test]
fn one_copy_of_a_commit_in_use_is_not_a_lost_copy() {
    let disk = Disk::new(4096);
    let v = Volume::format(disk.clone(), UUID, HKEY, T).unwrap();
    v.unmount().unwrap();
    let mut v = Volume::mount(disk.clone(), false, T).unwrap();
    assert!(v.was_clean());
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    let place = v.store.generation() % RING_SLOTS;
    let [_, second] = slot_blocks(4096, place);
    disk.cache
        .borrow_mut()
        .write_block(second, &[0; BLOCK])
        .unwrap();
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

/// If a place of the lost ring cannot be read, a newer commit may still be there:
/// then repair writes nothing either.
#[test]
fn a_first_ring_that_cannot_be_read_is_not_written() {
    let disk = Disk::new(4096);
    let mut v = Volume::format(disk.clone(), UUID, HKEY, T).unwrap();
    save(&mut v, "a", b"data");
    v.sync().unwrap();
    drop(v);
    for i in 0..RING_SLOTS {
        let mut cache = disk.cache.borrow_mut();
        cache.write_block(RING_A + i, &[0x77; BLOCK]).unwrap();
    }
    disk.faults.borrow_mut().bad.insert(RING_A + 9);
    let mut v = Volume::mount(disk.clone(), false, T).unwrap();
    let why = WhyReadOnly::FirstRingLost { read: false };
    assert_eq!(v.why_read_only(), Some(&why));
    assert_eq!(load(&mut v, "a", 4), Ok(b"data".to_vec()));
    let r = v.repair(RepairOptions::default());
    assert_eq!(r.err(), Some(NxfsError::ReadOnly));
}

/// Damage hides no later version: `repair` may not write such a volume, and `check`
/// tells of both.
#[test]
fn a_later_version_counts_more_than_a_lost_ring() {
    let dev = six_commits();
    for record in [false, true] {
        let mut d = match record {
            true => with_record(&dev, 900, 1, 1, b"later"),
            false => with_bit(&dev, RO_COMPAT, 9),
        };
        for i in 0..RING_SLOTS {
            d.write_block(RING_A + i, &[0x77; BLOCK]).unwrap();
        }
        let mut v = mount(&d).unwrap();
        let later = |v: &Volume<_>| matches!(v.why_read_only(), Some(WhyReadOnly::LaterVersion(_)));
        assert!(later(&v), "{:?}", v.why_read_only());
        assert!(v.store.item_volume().later);
        let r = v.repair(RepairOptions::default());
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        assert_eq!(v.remount(false, T), Err(NxfsError::ReadOnly));
        let r = v.check();
        let lost = format!("{}", WhyReadOnly::FirstRingLost { read: true });
        assert!(r.problems.contains(&lost), "{:#?}", r.problems);
        assert!(
            r.notes
                .iter()
                .any(|n| n.contains("does not know everything"))
        );
        nothing_written(v, &d);
    }
}

fn no_random(_: &mut [u8]) -> bool {
    false
}

/// Copies of an image are told apart by their public UUID, which one commit
/// changes. What the nodes have in them stays.
#[test]
fn a_copy_gets_a_uuid_of_its_own() {
    let dev = six_commits();
    let mut v = mount(&dev).unwrap();
    assert_eq!(v.public_uuid(), UUID);
    // Without random numbers nothing happens.
    v.set_random_source(Some(no_random));
    let before = v.store.generation();
    assert_eq!(v.new_public_uuid(), Err(NxfsError::NoRandom));
    v.set_random_source(None);
    assert_eq!(v.new_public_uuid(), Err(NxfsError::NoRandom));
    assert_eq!((v.public_uuid(), v.store.generation()), (UUID, before));

    let new_id = |dev: &MemoryDisk| {
        let mut v = mount(dev).unwrap();
        // (What is not committed yet is not lost.)
        save(&mut v, "open", b"data");
        let id = v.new_public_uuid().unwrap();
        assert_eq!(v.public_uuid(), id);
        let mut v = mount(&v.into_dev()).unwrap();
        assert_eq!(v.public_uuid(), id);
        assert_eq!(load(&mut v, "open", 4), Ok(b"data".to_vec()));
        assert_eq!(v.store.label.volume_uuid, UUID);
        clean(&mut v);
        id
    };
    let ids = [new_id(&dev), new_id(&dev), UUID];
    assert!(ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2]);

    let mut v = Volume::mount(dev, true, T).unwrap();
    assert_eq!(v.new_public_uuid(), Err(NxfsError::ReadOnly));
    assert_eq!(v.set_volume_name("x"), Err(NxfsError::ReadOnly));
    assert_eq!(v.public_uuid(), UUID);
}

#[test]
fn a_volume_has_a_name() {
    let mut v = mount(&six_commits()).unwrap();
    assert_eq!(v.volume_name(), "");
    v.set_volume_name("Büro").unwrap();
    assert_eq!(v.volume_name(), "Büro");
    save(&mut v, "more", b"data");
    let mut v = mount(&v.unmount().unwrap()).unwrap();
    assert_eq!(v.volume_name(), "Büro", "after other commits");
    let long = "ä".repeat(64);
    v.set_volume_name(&long).unwrap();
    let more = long.clone() + "b";
    assert_eq!(v.set_volume_name(&more), Err(NxfsError::NameTooLong));
    assert_eq!(v.volume_name(), long);
    clean(&mut v);
    // One that is no text is no name, and stops nothing.
    let mut dev = v.unmount().unwrap();
    let names: Vec<u8> = long.into_bytes();
    change_slots(&mut dev, 4096, &|b| {
        if let Some(at) = b.windows(names.len()).position(|w| w == names) {
            b[at] = 0xff;
        }
    });
    let mut v = mount(&dev).unwrap();
    assert!(!v.is_read_only());
    assert_eq!(v.volume_name(), "");
    v.set_volume_name("new").unwrap();
    v.set_volume_name("").unwrap();
    assert_eq!(v.store.record(RECORD_NAME), None);
    let mut v = mount(&v.unmount().unwrap()).unwrap();
    assert_eq!(v.volume_name(), "");
    clean(&mut v);
}

/// Each session that writes has a number of its own, so that what two copies of a
/// volume make is told apart.
#[test]
fn two_copies_make_different_snapshots() {
    let dev = six_commits();
    let snapshot = || {
        let mut v = mount(&dev).unwrap();
        let id = v.snapshot(b"s", true).unwrap();
        (id, v.subvol_item(id).unwrap().uuid, v.store.session_id())
    };
    let (a, b) = (snapshot(), snapshot());
    assert_eq!(a.0, b.0);
    assert_ne!(a.1, b.1);
    assert_ne!(a.2, b.2);
}

/// Compressed data in a basic subvolume is damage: a small reader may not know it. A
/// repair takes the flag away, and leaves another one of which nothing is wrong alone.
#[test]
fn the_check_finds_compressed_data_in_a_basic_subvolume() {
    let v = Volume::format_features(MemoryDisk::new(4096), UUID, HKEY, T, 1024, WITH_LZ4);
    let mut v = v.unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let fine = v.snapshot(b"fine", false).unwrap();
    v.set_compression(f, true).unwrap();
    v.write_at(f, 0, &[7; 40 * BLOCK]).unwrap();
    v.sync().unwrap();
    clean(&mut v);
    for id in [FIRST_SUBVOL, fine] {
        let set = |v: &mut Volume<MemoryDisk>| v.edit_subvol(id, |sv| sv.flags |= SUBVOL_BASIC);
        v.admin_txn(Class::Adding, Cost::SUBVOL, set).unwrap();
    }
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("small reader")),
        "{r:?}"
    );
    let log = v.repair(RepairOptions::default()).unwrap();
    assert!(log.after.ok() && log.lost.is_empty(), "{log:#?}");
    let told = |a: &&alloc::string::String| a.contains("is no basic one any more");
    assert_eq!(log.actions.iter().filter(told).count(), 1, "{log:#?}");
    let all = v.list_subvols().unwrap();
    let basic: Vec<_> = all.iter().filter(|s| s.basic).map(|s| s.id).collect();
    assert_eq!(basic, [fine]);
    let mut b = [0; 40 * BLOCK];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), b.len());
    assert_eq!(b, [7; 40 * BLOCK]);
}

/// Files of a basic subvolume are never compressed, also in its snapshots, until
/// the flag is taken away (FORMAT 9).
#[test]
fn a_basic_subvolume_stays_readable_for_a_small_reader() {
    let options = WITH_BASIC | WITH_LZ4;
    let v = Volume::format_features(MemoryDisk::new(4096), UUID, HKEY, T, 1024, options);
    let mut v = v.unwrap();
    let squeezed = |v: &mut Volume<MemoryDisk>, name: &str| {
        let before = v.store.committed.counts.lz4;
        let root = v.root().unwrap();
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.set_compression(f, true).unwrap();
        v.write_at(f, 0, &[7; 40 * BLOCK]).unwrap();
        v.sync().unwrap();
        clean(v);
        v.store.committed.counts.lz4 > before
    };
    let basic = |v: &mut Volume<MemoryDisk>| -> Vec<(u64, bool)> {
        let all = v.list_subvols().unwrap();
        all.iter().map(|s| (s.id, s.basic)).collect()
    };
    assert!(!squeezed(&mut v, "a"));
    let mut v = mount(&v.unmount().unwrap()).unwrap();
    assert!(!squeezed(&mut v, "b"));
    let copy = v.snapshot(b"copy", false).unwrap();
    assert_eq!(basic(&mut v), [(FIRST_SUBVOL, true), (copy, true)]);
    v.select_subvol(copy).unwrap();
    assert!(!squeezed(&mut v, "c"));
    // Of the one, not of the other.
    v.clear_basic(copy).unwrap();
    v.clear_basic(copy).unwrap();
    assert_eq!(basic(&mut v), [(FIRST_SUBVOL, true), (copy, false)]);
    assert!(squeezed(&mut v, "d"));
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert!(!squeezed(&mut v, "e"));
    assert_eq!(v.clear_basic(copy + 1), Err(NxfsError::NotFound));
    let mut v = mount(&v.unmount().unwrap()).unwrap();
    assert_eq!(basic(&mut v), [(FIRST_SUBVOL, true), (copy, false)]);
    v.clear_basic(FIRST_SUBVOL).unwrap();
    assert!(squeezed(&mut v, "f"));
}

/// Without a good list of the old sizes nobody knows which blocks must stay as they are:
/// the volume is only read. So is one whose list is of a later version.
#[test]
fn a_volume_with_an_unknown_past_is_only_read() {
    let dev = six_commits();
    let sizes = |list: &[u64]| -> Vec<u8> { list.iter().flat_map(|n| n.to_le_bytes()).collect() };
    let later = WhyReadOnly::LaterVersion(vec![Unknown::Record {
        tag: RECORD_GROWN,
        class: 1,
        version: 2,
    }]);
    let damaged = WhyReadOnly::OldSizesDamaged;
    for (version, data, why) in [
        (2, sizes(&[4000]), &later),
        (1, sizes(&[4000, 3000]), &damaged),
        (1, sizes(&[4000])[..7].to_vec(), &damaged),
        (1, sizes(&[7]), &damaged),
    ] {
        let d = with_record(&dev, RECORD_GROWN, 1, version, &data);
        let mut v = mount(&d).unwrap();
        assert_eq!(v.why_read_only(), Some(why));
        assert_eq!(load(&mut v, "f5", 4), Ok(b"data".to_vec()));
        let r = v.repair(RepairOptions::default());
        assert_eq!(r.err(), Some(NxfsError::ReadOnly));
        let said = |p: &String| p.contains("sizes that it had before");
        assert_eq!(v.check().problems.iter().any(said), version == 1);
        nothing_written(v, &d);
        assert!(booted(&d).is_ok());
    }
}

/// Labels: each one alone and each pair of the three copies is damaged (REPAIR 6, test
/// 13). One good copy is enough for a mount, wherever it is. The others are written
/// again, and a repair finds nothing more to do. Without any there is no volume.
#[test]
fn one_label_of_three_is_enough() {
    let good = six_commits();
    let places = label_blocks(4096);
    for lost in 1..8u32 {
        for how in ["zeros", "one bit"] {
            let ctx = format!("{lost:03b}, {how}");
            let mut dev = good.clone();
            for (i, &at) in places.iter().enumerate() {
                if lost >> i & 1 != 0 {
                    let mut b = block(&dev, at);
                    match how {
                        "zeros" => b.fill(0),
                        _ => b[70] ^= 1,
                    }
                    dev.write_block(at, &b).unwrap();
                }
            }
            if lost == 7 {
                assert!(mount(&dev).is_err(), "{ctx}");
                continue;
            }
            // (A mount that may write puts them right at once, so only this one sees it.)
            let mut v = Volume::mount(dev.clone(), true, T).unwrap();
            assert!(!v.check().ok(), "{ctx}: check finds nothing");
            let mut v = mount(&dev).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            assert_eq!(load(&mut v, "f5", 4).unwrap(), b"data", "{ctx}");
            let log = v.repair(RepairOptions::default()).unwrap();
            assert!(log.after.ok(), "{ctx}: {log:#?}");
            super::repair_lost_tests::assert_idle(
                &v.repair(RepairOptions::default()).unwrap(),
                &ctx,
            );
            save(&mut v, "new", b"more");
            v.sync().unwrap();
            let dev = v.into_dev();
            for &at in &places {
                assert_eq!(block(&dev, at), block(&good, at), "{ctx}: label {at}");
            }
            clean(&mut mount(&dev).unwrap());
        }
    }
}
