// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A device fails, or the power, at the moments around a mount, a scrub and a
//! replace that the other tests do not meet.

use super::super::super::crypt_store_tests::create_enc_root;
use super::identity::{newest, without_slots_after};
use super::*;

fn raidz2_on_5() -> Profile {
    Profile {
        name: "raidz2 on 5",
        profile: PROFILE_RAIDZ2,
        members: 5,
    }
}

fn forks(disks: &[FaultDisk]) -> Vec<FaultDisk> {
    disks.iter().map(FaultDisk::fork).collect()
}

/// A power cut kept the last slot from member 4, and member 0 dies while the pool is
/// opened: 4 has everything, and is as good as before.
#[test]
fn a_disk_that_dies_during_the_open_makes_no_other_one_outdated() {
    let mut rng = Rng(0x63);
    let p = raidz2_on_5();
    let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    let mut want = Namespace::new();
    for i in 0..5 {
        let data = bytes(&mut rng, 20_000 * i + 7);
        put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
    }
    v.sync().unwrap();
    drop(v);
    without_slots_after(&disks[4], newest(&disks[4]) - 1);
    let mut dead = 0;
    for at in 0..60 {
        let context = alloc::format!("dies after {at}");
        let now = forks(&disks);
        now[0].arm(Fault::Vanish, at);
        let mut v = open(&some(&now), true);
        assert_eq!(state(&v, 4), MemberState::Online, "{context}");
        dead += usize::from(state(&v, 0) != MemberState::Online);
        let mut want = want.clone();
        put(&mut v, &mut want, "later", bytes(&mut rng, 90_000)).unwrap();
        v.sync().unwrap();
        let mut left = devices(&v);
        drop(v);
        left[0] = None;
        left[1] = None;
        let mut v = Volume::mount_pool(here(&left), true, T0)
            .unwrap_or_else(|e| panic!("{context}: {e:?}"));
        same(&mut v, &want, &context);
    }
    assert!(dead > 40, "{dead}");
}

/// A disk answers for its labels and some slots, and then no more. It is whole when
/// it is back: what the pool saw was not its last commit.
#[test]
fn a_disk_that_dies_while_its_slots_are_read_can_come_back() {
    let mut rng = Rng(0x81);
    let mut met = 0;
    for (p, lost) in redundant() {
        // (What it has read by then depends on where the newest slot is.)
        for (m, more) in (0..2 * RING_SLOTS as u8).map(|i| (usize::from(i % 2), i / 2)) {
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut want = Namespace::new();
            for i in 0..5 + more {
                put(&mut v, &mut want, &alloc::format!("f{i}"), vec![i; 9000]).unwrap();
                v.sync().unwrap();
            }
            drop(v);
            // (Some moments each time, all of them together.)
            for at in (usize::from(more) % 4..12).step_by(4) {
                let context = alloc::format!("{} {m} {more} dies after {at}", p.name);
                let (now, mut want) = (forks(&disks), want.clone());
                now[m].arm(Fault::Vanish, at);
                let mut v = open(&some(&now), true);
                // (More commits than the ring has slots.)
                for i in 0..RING_SLOTS {
                    let data = bytes(&mut rng, 9000 + i as usize);
                    put(&mut v, &mut want, "later", data).unwrap();
                    v.sync().unwrap();
                }
                if v.members().iter().all(|m| m.is_online()) {
                    assert!(!now[m].fired(), "{context}");
                    continue;
                }
                met += 1;
                drop(v);
                let mut v = rebuild_and_trust(&some(&forks(&now)), m, lost, &context);
                same(&mut v, &want, &context);
            }
        }
    }
    assert!(met > 100, "{met}");
}

/// Only member 0 got the newest slot, and it dies while the pool is opened. Whichever of
/// the two commits the session goes on from, it has all of it, with the chunks of the
/// same commit; and the member can come back.
#[test]
fn a_mount_goes_on_from_one_commit() {
    let mut rng = Rng(0x65);
    let mut older = 0;
    for (p, lost) in redundant() {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = [Namespace::new(), Namespace::new()];
        for i in 0..3 {
            want[0] = want[1].clone();
            let data = bytes(&mut rng, 30_000);
            put(&mut v, &mut want[1], &alloc::format!("f{i}"), data).unwrap();
            v.sync().unwrap();
        }
        // (The last one makes a chunk.)
        want[0] = want[1].clone();
        v.store.begin().unwrap();
        assert!(v.store.grow(0).unwrap());
        v.store.commit(T0).unwrap();
        let chunks = v.store.dev.chunks.len();
        drop(v);
        for d in &disks[1..] {
            without_slots_after(d, newest(d) - 1);
        }
        for at in 0..60 {
            let context = alloc::format!("{}: dies after {at}", p.name);
            let now = forks(&disks);
            now[0].arm(Fault::Vanish, at);
            let mut v = open(&some(&now), true);
            let mut want = want[1].clone();
            older += usize::from(v.store.dev.chunks.len() < chunks);
            same(&mut v, &want, &context);
            put(&mut v, &mut want, "later", bytes(&mut rng, 30_000)).unwrap();
            v.sync().unwrap();
            let r = v.check();
            assert!(r.ok(), "{context}: {:#?}", r.problems);
            let back = !v.members()[0].is_online();
            drop(v);
            if back {
                let mut v = rebuild_and_trust(&restarted(&now), 0, lost, &context);
                same(&mut v, &want, &context);
            }
        }
    }
    assert!(older > 0);
}

/// A mount without a member that can only read: the member is as good as before when it
/// is back.
#[test]
fn a_mount_that_can_write_nothing_makes_no_member_outdated() {
    let mut tried = 0;
    for (p, _) in redundant() {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "f", bytes(&mut Rng(0x62), 50_000)).unwrap();
        v.sync().unwrap();
        drop(v);
        for away in 0..p.members {
            let now = forks(&disks);
            let mut without = some(&now);
            without[away] = None;
            let mut v = open(&without, false);
            if !v.is_read_only() {
                continue;
            }
            tried += 1;
            same(&mut v, &want, p.name);
            assert_eq!(v.sync(), Ok(()));
            drop(v);
            let v = open(&some(&now), false);
            assert_eq!(state(&v, away), MemberState::Online, "{} {away}", p.name);
        }
    }
    assert!(tried > 5, "{tried}");
}

/// The flush of what a scrub healed fails. The cache then shows good blocks that are
/// not on the disk: that member no longer counts, and nobody calls the pool whole.
#[test]
fn a_scrub_whose_flush_failed_leaves_no_member_that_only_looks_good() {
    let mut rng = Rng(0x67);
    let p = profiles()
        .into_iter()
        .find(|p| p.name == "mirror2")
        .unwrap();
    let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    let mut want = Namespace::new();
    let data = bytes(&mut rng, 4 * BLOCK_SIZE);
    put(&mut v, &mut want, "f", data.clone()).unwrap();
    v.sync().unwrap();
    // One bad block on member 0.
    let mut d = disks[0].clone();
    let mut buf = [0u8; BLOCK_SIZE];
    let at = (0..d.total_blocks())
        .find(|&b| d.read_block(b, &mut buf).is_ok() && buf[..] == data[BLOCK_SIZE..2 * BLOCK_SIZE])
        .unwrap();
    d.write_block(at, &[0xAA; BLOCK_SIZE]).unwrap();
    d.flush().unwrap();
    disks[0].arm(Fault::Flush, 0);
    v.scrub().unwrap();
    assert!(disks[0].fired());
    assert_eq!(absent(&v), [(0, MemberFault::Failed)]);
    put(&mut v, &mut want, "later", bytes(&mut rng, 9000)).unwrap();
    v.sync().unwrap();
    drop(v);
    // The power goes, and with it what was only in the cache.
    for d in &disks {
        d.power_cut(&mut rng, false);
    }
    let mut v = rebuild_and_trust(&restarted(&disks), 0, 1, "after the rebuild");
    same(&mut v, &want, "after the rebuild");
}

/// A flush fails once, the system takes the blocks for written, and its cache lives longer
/// than the mount: so the member shows blocks that it does not have. A rebuild writes them
/// all the same.
#[test]
fn a_rebuild_after_a_failed_flush_does_not_trust_a_cache() {
    let mut rng = Rng(0x106);
    let mut tried = 0;
    for (p, lost) in redundant() {
        let context = p.name;
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, true, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut rng, 60_000)).unwrap();
        v.sync().unwrap();
        put(&mut v, &mut want, "b", bytes(&mut rng, 200_000)).unwrap();
        disks[0].arm(Fault::Flush, 0);
        v.sync().unwrap();
        assert!(disks[0].fired(), "{context}");
        assert_eq!(absent(&v), [(0, MemberFault::Failed)], "{context}");
        drop(v);
        let not_there = core::mem::take(&mut disks[0].image.borrow_mut().dirty);
        // With more members than copies, the commit can have left this one out.
        if not_there.is_empty() {
            continue;
        }
        tried += 1;

        let mut v = open(&disks.iter().cloned().map(Some).collect::<Vec<_>>(), false);
        assert!(is_behind(state(&v, 0)), "{context}");
        finish_rebuild(&mut v, context);
        drop(v);
        for d in &disks {
            d.power_cut(&mut rng, false);
        }
        let mut members = restarted(&disks);
        members[1..=lost].fill(None);
        let mut v = try_mount(&members, true).unwrap_or_else(|e| panic!("{context}: {e:?}"));
        assert!(v.members()[0].is_online(), "{context}");
        same(&mut v, &want, context);
        let r = v.check();
        assert!(r.ok(), "{context}: {:#?}", r.problems);
    }
    assert!(tried > 5, "{tried}");
}

/// The new device of a replace fails during the commit that puts it in: the pool goes
/// on without it.
#[test]
fn a_new_device_that_fails_at_once_does_not_stop_the_pool() {
    let mut rng = Rng(0x69);
    let mut failed = 0;
    for (p, lost) in redundant() {
        for at in 0..8 {
            let context = alloc::format!("{} flush {at}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut want = Namespace::new();
            put(&mut v, &mut want, "f", bytes(&mut rng, 60_000)).unwrap();
            v.sync().unwrap();
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            new.arm(Fault::Flush, at);
            let r = v.replace_member(0, new.clone(), [7; 16]).map(|_| ());
            if new.fired() {
                failed += 1;
                // (If a slot did not get to it, the next one can.)
                let on = v.members()[0].dev.is_some() && is_behind(state(&v, 0));
                assert!(r.is_err() || on, "{context}");
            }
            put(&mut v, &mut want, "later", bytes(&mut rng, 60_000))
                .and_then(|()| v.sync())
                .unwrap_or_else(|e| panic!("{context}: {r:?}, then {e:?}"));
            // And another one can take the place.
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            v.replace_member(0, new, [8; 16]).unwrap();
            finish_rebuild(&mut v, &context);
            let mut members = devices(&v);
            drop(v);
            for m in members.iter_mut().skip(1).take(lost) {
                *m = None;
            }
            let mut v = Volume::mount_pool(here(&members), true, T0).unwrap();
            same(&mut v, &want, &context);
        }
    }
    assert!(failed > 20, "{failed}");
}

/// A power cut while an encrypted subvolume is deleted that still has a deleted open
/// file to free: its root pointer and the tag of that node go together, or scrub calls
/// the node lost and a rebuild stops.
#[test]
fn a_deleted_encrypted_subvolume_keeps_the_tag_of_its_root() {
    let mut rng = Rng(0x73);
    let p = profiles()
        .into_iter()
        .find(|p| p.name == "mirror2")
        .unwrap();
    let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    let top = v.store.selected();
    v.reclaim_on_request = true;
    let (enc, key) = create_enc_root(&mut v, b"secret", 0x51, 3);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    for name in ["a", "b", "open"] {
        let f = v.create(root, name.as_bytes(), 0o644).unwrap();
        v.write_at(f, 0, &bytes(&mut rng, 30_000)).unwrap();
    }
    v.unlink(root, b"open").unwrap();
    v.sync().unwrap();
    v.select_subvol(top).unwrap();
    drop(v);
    let later = MountOptions {
        defer_reclaim: true,
        reclaim_on_request: true,
        ..Default::default()
    };
    for at in 0.. {
        let now = forks(&disks);
        let opts = MountOptions {
            defer_reclaim: true,
            ..Default::default()
        };
        let mut v =
            Volume::mount_pool_with(now.clone(), T0, &opts, &PoolOptions::default()).unwrap();
        v.crypt_unlock(enc, &key).unwrap();
        now[0].arm(Fault::PowerCut, at);
        let done = v.delete_subvol(enc).is_ok() && !now[0].fired();
        drop(v);
        for d in &now {
            d.power_cut(&mut rng, false);
        }
        let now: Vec<_> = now.iter().map(FaultDisk::recovered).collect();
        let mut v = Volume::mount_pool_with(now, T0, &later, &PoolOptions::default()).unwrap();
        let r = v.scrub().unwrap();
        assert_eq!((r.bad, r.unrecoverable), (0, 0), "power cut after {at}");
        if done {
            break;
        }
    }
}

/// A removal finds no room for the stripes of its member, which then dies. A new device
/// gets its seat, and what it was to lose too; called off, the pool has all copies again.
#[test]
fn a_member_that_dies_during_its_removal_can_be_replaced() {
    let mut rng = Rng(0x68);
    for name in ["mirror2 on 3", "raidz1 on 4"] {
        let p = redundant()
            .into_iter()
            .find(|p| p.0.name == name)
            .unwrap()
            .0;
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", bytes(&mut rng, 200_000)).unwrap();
        for i in 0..100 {
            let data = bytes(&mut rng, 2_000_000);
            let mut also = want.clone();
            if put(&mut v, &mut also, &alloc::format!("f{i}"), data).is_err() {
                break;
            }
            want = also;
        }
        v.sync().unwrap();
        // (The one that found no room can be there, with a part of its data.)
        let root = v.root().unwrap();
        let left = v.unlink(root, alloc::format!("f{}", want.len() - 1).as_bytes());
        assert!(
            matches!(left, Ok(()) | Err(NxfsError::NotFound)),
            "{left:?}"
        );
        v.sync().unwrap();
        // (As if it had begun when there was still room.)
        v.store.dev.set_removing(0, true);
        v.store.commit_members().unwrap();
        drop(v);
        let mut left = some(&disks);
        left[0] = None;
        let mut v = open(&left, true);
        assert_eq!(v.being_removed(), [0]);
        assert_eq!(remove(&mut v, 0), Err(NxfsError::NoSpace), "{name}");
        let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
        v.replace_member(0, new.clone(), [6; 16]).unwrap();
        finish_rebuild(&mut v, name);
        v.keep_member(0).unwrap();
        drop(v);
        left[0] = Some(new);
        for gone in 0..p.members {
            let mut left = left.clone();
            left[gone] = None;
            let mut v = Volume::mount_pool(here(&left), true, T0).unwrap();
            same(&mut v, &want, &alloc::format!("{name} without {gone}"));
        }
        let v = open(&left, false);
        assert!(v.members().iter().all(|m| m.is_online()));
        assert_eq!(v.being_removed(), []);
    }
}
