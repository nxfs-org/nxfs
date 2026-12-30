// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A pool goes on after losing a member (`POOLS.md` 5.2 and 6).

use super::super::format::{CHUNK_DATA, label_blocks, slot_blocks};
use super::super::pool::{MemberFault, PoolOptions, PoolShape};
use super::*;

#[path = "pool_calls_tests.rs"]
mod calls;
#[path = "pool_copies_tests.rs"]
mod copies;
#[path = "pool_failed_commit_tests.rs"]
mod failed_commit;
#[path = "pool_fence_tests.rs"]
mod fence;
#[path = "pool_review_tests.rs"]
mod hunt7;
#[path = "pool_identity_tests.rs"]
mod identity;
#[path = "pool_late_tests.rs"]
mod late;
#[path = "pool_open_tests.rs"]
mod open_faults;
#[path = "pool_rebuild_tests.rs"]
mod rebuild;
#[path = "pool_repair_tests.rs"]
mod repair;
#[path = "pool_search_tests.rs"]
mod search;

type Vol = Volume<Pool<FaultDisk>>;

/// Remove the member on `seat` to the end.
fn remove(v: &mut Vol, seat: u16) -> Result<()> {
    for _ in 0..20_000 {
        if v.remove_member(seat, 100)?.done {
            return Ok(());
        }
    }
    panic!("the removal does not end");
}

/// Profiles that survive the loss of a member, and how many losses.
fn redundant() -> Vec<(Profile, usize)> {
    let mut out: Vec<(Profile, usize)> = profiles()
        .into_iter()
        .filter(|p| p.members > 1)
        .map(|p| {
            let two = matches!(p.profile, PROFILE_MIRROR3 | PROFILE_RAIDZ2);
            (p, if two { 2 } else { 1 })
        })
        .collect();
    // More members than a chunk is wide.
    for (name, profile, members) in [
        ("mirror2 on 3", PROFILE_MIRROR2, 3),
        ("mirror2 on 4", PROFILE_MIRROR2, 4),
        ("raidz1 on 4", PROFILE_RAIDZ1, 4),
    ] {
        let p = Profile {
            name,
            profile,
            members,
        };
        out.push((p, 1));
    }
    out
}

/// A pool with `more` members added after its format.
fn grown(p: &Profile, more: usize) -> (Vec<FaultDisk>, Vol) {
    let disks = FaultDisk::group(p.members + more, MEMBER_BLOCKS);
    let mut v = setup_volume(p, false, &disks[..p.members]);
    for (i, d) in disks[p.members..].iter().enumerate() {
        v.add_member(d.clone(), [0x80 + i as u8; 16]).unwrap();
    }
    (disks, v)
}

fn open(disks: &[Option<FaultDisk>], degraded: bool) -> Vol {
    match degraded {
        true => mount_degraded(disks),
        false => try_mount(disks, false).unwrap(),
    }
}

/// All of `disks`.
fn some(disks: &[FaultDisk]) -> Vec<Option<FaultDisk>> {
    disks.iter().cloned().map(Some).collect()
}

/// After a power cut: the members with what is durable on them.
fn restarted(disks: &[FaultDisk]) -> Vec<Option<FaultDisk>> {
    disks.iter().map(|d| Some(d.recovered())).collect()
}

fn state(v: &Vol, m: usize) -> MemberState {
    v.members()[m].state
}

fn states(v: &Vol) -> Vec<MemberState> {
    v.members().iter().map(|m| m.state).collect()
}

/// Members that are not used, and why.
fn absent(v: &Vol) -> Vec<(usize, MemberFault)> {
    let all = v.members().iter().enumerate();
    let away = all.filter(|(_, m)| m.state == MemberState::Missing);
    away.map(|(i, m)| (i, m.fault)).collect()
}

/// Create or replace file `name`, unsynced.
fn put(v: &mut Vol, want: &mut Namespace, name: &str, data: Vec<u8>) -> Result<()> {
    let root = v.root()?;
    let f = match v.lookup(root, name.as_bytes()) {
        Ok(f) => f,
        Err(NxfsError::NotFound) => v.create(root, name.as_bytes(), 0o644)?,
        Err(e) => return Err(e),
    };
    v.truncate(f, 0)?;
    let mut at = 0;
    while at < data.len() {
        at += v.write_at(f, at as u64, &data[at..])?;
    }
    want.insert(name.as_bytes().to_vec(), data);
    Ok(())
}

fn bytes(rng: &mut Rng, len: usize) -> Vec<u8> {
    (0..len.div_ceil(8))
        .flat_map(|_| rng.next().to_le_bytes())
        .take(len)
        .collect()
}

fn same(v: &mut Vol, want: &Namespace, context: &str) {
    let root = v.root().unwrap();
    for (name, data) in want {
        let f = v
            .lookup(root, name)
            .unwrap_or_else(|e| panic!("{context}: {name:?} {e:?}"));
        let mut got = vec![0u8; data.len() + 1];
        let mut n = 0;
        loop {
            let k = v
                .read_at(f, n as u64, &mut got[n..])
                .unwrap_or_else(|e| panic!("{context}: {name:?} {e:?}"));
            if k == 0 {
                break;
            }
            n += k;
        }
        assert!(got[..n] == data[..], "{context}: {name:?} differs");
    }
}

/// `disks` hold a pool whose member `m` missed writes: rebuild it, and then
/// read everything without as many others as the profile allows.
fn rebuild_and_trust(disks: &[Option<FaultDisk>], m: usize, lost: usize, context: &str) -> Vol {
    let mut v = open(disks, false);
    assert!(is_behind(state(&v, m)), "{context}");
    finish_rebuild(&mut v, context);
    assert!(
        v.members().iter().all(|m| m.is_online()),
        "{context}: {:?}",
        states(&v)
    );
    let r = v.check();
    assert!(r.ok(), "{context}: {:#?}", r.problems);
    let scrub = v.scrub().unwrap();
    assert_eq!((scrub.bad, scrub.unrecoverable), (0, 0), "{context}");
    let mut members = devices(&v);
    drop(v);
    let n = members.len();
    for k in 1..=lost {
        members[(m + k) % n] = None;
    }
    try_mount(&members, true).unwrap_or_else(|e| panic!("{context}: {e:?}"))
}

#[test]
fn a_member_that_fails_is_left_out() {
    let mut rng = Rng(0xD1E5);
    let mut dropped = 0;
    let mut runs = 0;
    for (p, lost) in redundant() {
        for fault in [Fault::Write, Fault::Flush, Fault::Vanish] {
            for m in 0..p.members {
                for batched in [false, true] {
                    let context = alloc::format!("{} {fault:?} member {m} {batched}", p.name);
                    let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
                    let mut v = setup_volume(&p, batched, &disks);
                    let mut want = Namespace::new();
                    for i in 0..4 {
                        let len = 9000 * i + 5;
                        put(
                            &mut v,
                            &mut want,
                            &alloc::format!("a{i}"),
                            bytes(&mut rng, len),
                        )
                        .unwrap();
                    }
                    v.sync().unwrap();
                    let at = if fault == Fault::Flush {
                        rng.below(3)
                    } else {
                        rng.below(60)
                    };
                    disks[m].arm(fault, at);
                    for i in 0..12 {
                        let name = alloc::format!("a{}", i % 7);
                        let len = 1 + rng.below(50_000);
                        put(&mut v, &mut want, &name, bytes(&mut rng, len))
                            .unwrap_or_else(|e| panic!("{context}: write {i}: {e:?}"));
                        if i % 3 == 0 {
                            v.sync().unwrap_or_else(|e| panic!("{context}: {e:?}"));
                        }
                        same(&mut v, &want, &context);
                    }
                    v.sync().unwrap();
                    runs += 1;
                    if state(&v, m) == MemberState::Online {
                        continue; // the fault hit a discard, or never came
                    }
                    dropped += 1;
                    assert_eq!(absent(&v), [(m, MemberFault::Failed)], "{context}");
                    for d in &disks {
                        d.power_cut(&mut rng, true);
                    }
                    drop(v);
                    let mut v = open(&restarted(&disks), false);
                    same(&mut v, &want, &context);
                    drop(v);
                    let mut v = rebuild_and_trust(&restarted(&disks), m, lost, &context);
                    same(&mut v, &want, &context);
                }
            }
        }
    }
    assert!(dropped * 4 > runs * 3, "only {dropped} of {runs} dropped");
}

/// Both members a RAID-Z2 or three-way mirror pool may lose fail in one
/// session; the third failure is an error.
#[test]
fn a_pool_goes_on_until_its_redundancy_is_gone() {
    let mut rng = Rng(7);
    for (p, lost) in redundant() {
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        for (m, disk) in disks.iter().enumerate().take(lost + 1) {
            // (Of "mirror2 on 4", members 0 and 1 share a chunk.)
            disk.arm(Fault::Vanish, 0);
            let old = want.clone();
            let r = put(&mut v, &mut want, "a", bytes(&mut rng, 70_000));
            if m < lost {
                r.unwrap_or_else(|e| panic!("{} loss {m}: {e:?}", p.name));
                same(&mut v, &want, p.name);
            } else {
                assert!(r.is_err(), "{}", p.name);
                want = old;
            }
        }
        drop(v);
        // Whatever the failed call left, the members that failed first are
        // stale, and the file is one of its two versions, or being written.
        let v = try_mount(&restarted(&disks), true).unwrap();
        for m in 0..lost {
            assert!(is_behind(state(&v, m)), "{}", p.name);
        }
    }
}

#[test]
fn a_missing_member_needs_the_option() {
    let mut rng = Rng(3);
    for (p, lost) in redundant() {
        for m in 0..p.members {
            let context = alloc::format!("{} without {m}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut want = Namespace::new();
            put(&mut v, &mut want, "old", bytes(&mut rng, 60_000)).unwrap();
            v.sync().unwrap();
            drop(v);
            let mut some = restarted(&disks);
            some[m] = None;
            let v = open(&some, false);
            assert_eq!(state(&v, m), MemberState::Missing);
            if p.members == 2 || p.profile == PROFILE_MIRROR3 {
                assert!(v.is_read_only(), "{context}");
            }
            drop(v);
            let mut v = open(&some, true);
            assert!(!v.is_read_only(), "{context}");
            for i in 0..5 {
                let name = ["old", "new"][i % 2];
                put(&mut v, &mut want, name, bytes(&mut rng, 40_000)).unwrap();
            }
            v.sync().unwrap();
            same(&mut v, &want, &context);
            assert!(v.check().ok(), "{context}");
            drop(v);
            // Without the option it is as before, and all is there.
            let mut v = open(&some, false);
            same(&mut v, &want, &context);
            drop(v);
            some[m] = Some(disks[m].recovered());
            let mut v = rebuild_and_trust(&some, m, lost, &context);
            same(&mut v, &want, &context);
        }
    }
}

/// Everything on a disk.
fn image(d: &FaultDisk) -> Vec<u8> {
    let mut out = Vec::new();
    for b in 0..d.total_blocks() {
        let mut buf = [0u8; BLOCK_SIZE];
        d.read_block(b, &mut buf).unwrap();
        out.extend_from_slice(&buf);
    }
    out
}

/// Each half of a mirror written alone: they are not joined without a word, and nothing
/// is written before the user has chosen one.
#[test]
fn halves_written_separately_stay_apart() {
    let mut rng = Rng(11);
    let p = profiles()[1].clone();
    for writes in [(1, 1), (1, 6), (6, 1)] {
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let ids = [0, 1].map(|m| v.members()[m].uuid);
        let mut base = Namespace::new();
        put(&mut v, &mut base, "both", bytes(&mut rng, 20_000)).unwrap();
        v.sync().unwrap();
        drop(v);
        let mut wants = Vec::new();
        for (m, n) in [(0, writes.0), (1, writes.1)] {
            let mut some = [None, None];
            some[m] = Some(disks[m].recovered());
            let mut v = open(&some, true);
            let mut want = base.clone();
            for _ in 0..n {
                let name = ["left", "right"][m];
                put(&mut v, &mut want, name, bytes(&mut rng, 20_000)).unwrap();
            }
            v.sync().unwrap();
            wants.push(want);
        }
        let before = [image(&disks[0].recovered()), image(&disks[1].recovered())];
        for degraded in [false, true] {
            let opts = PoolOptions {
                degraded,
                ..Default::default()
            };
            let both = here(&restarted(&disks));
            let r = Volume::mount_pool_with(both, T0, &MountOptions::default(), &opts);
            assert!(
                matches!(r, Err(PoolError::UsedInParts(_))),
                "{writes:?}: {:?}",
                r.err()
            );
            let now = [image(&disks[0].recovered()), image(&disks[1].recovered())];
            assert!(now == before, "{writes:?}: something was written");
        }
        for (m, want) in wants.iter().enumerate() {
            let forks: Vec<FaultDisk> = disks.iter().map(FaultDisk::fork).collect();
            // Alone, it still has its own files.
            let mut some = [None, None];
            some[m] = Some(forks[m].fork());
            same(&mut open(&some, false), want, "alone");
            // Chosen, it goes to the other one as well.
            let opts = PoolOptions {
                part: Some(ids[m]),
                ..Default::default()
            };
            let v = Volume::mount_pool_with(forks, T0, &MountOptions::default(), &opts);
            let mut v = v.unwrap();
            same(&mut v, want, "chosen");
            finish_rebuild(&mut v, "chosen");
            let mut members = devices(&v);
            drop(v);
            members[m] = None;
            let mut v = try_mount(&members, true).unwrap();
            same(&mut v, want, "rebuilt");
        }
    }
}

/// A rebuild that was interrupted does not go on at its cursor after the pool
/// was written without the member.
#[test]
fn an_interrupted_rebuild_starts_over() {
    let mut rng = Rng(13);
    for (p, lost) in redundant() {
        let context = p.name;
        let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        for i in 0..5 {
            put(
                &mut v,
                &mut want,
                &alloc::format!("f{i}"),
                bytes(&mut rng, 40_000),
            )
            .unwrap();
        }
        v.sync().unwrap();
        // One that has a part of the files.
        let chunks = v.store.dev.chunks.values();
        let mut chunks = chunks.filter(|c| c.flags & CHUNK_DATA != 0);
        let m = usize::from(chunks.next().unwrap().stripes[1].0);
        drop(v);
        let mut some = restarted(&disks);
        some[m] = None;
        let mut v = open(&some, true);
        for i in 0..5 {
            let name = alloc::format!("f{i}");
            put(&mut v, &mut want, &name, bytes(&mut rng, 40_000)).unwrap();
        }
        v.sync().unwrap();
        drop(v);
        // Most of the rebuild, but not its end.
        let mut v = open(&restarted(&disks), false);
        let mut steps = 0;
        while steps < 6 && !v.rebuild(1).unwrap().done {
            steps += 1;
        }
        assert_eq!(steps, 6, "{context}");
        drop(v);
        // Written without it, in free space below the cursor, too.
        let mut v = open(&some, true);
        for i in 0..5 {
            put(
                &mut v,
                &mut want,
                &alloc::format!("f{i}"),
                bytes(&mut rng, 40_000),
            )
            .unwrap();
        }
        v.sync().unwrap();
        drop(v);
        let mut v = rebuild_and_trust(&restarted(&disks), m, lost, context);
        same(&mut v, &want, context);
    }
}

/// A pool makes chunks while a member is missing.
#[test]
fn a_pool_grows_without_a_member() {
    let mut rng = Rng(17);
    for (p, lost) in redundant() {
        for live in [false, true] {
            let context = alloc::format!("{} live {live}", p.name);
            // As many new members, that no chunk is on yet, for the room.
            let (disks, mut v) = grown(&p, p.members);
            let n = disks.len();
            let mut want = Namespace::new();
            let mut i = 0;
            while !v
                .store
                .dev
                .chunks
                .values()
                .any(|c| c.stripes.iter().any(|s| usize::from(s.0) == n - 1))
            {
                let data = bytes(&mut rng, 200_000);
                put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
                i += 1;
            }
            v.sync().unwrap();
            let chunks = v.store.dev.chunks.len();
            // One that new chunks need.
            let m = n - 1;
            if live {
                disks[m].arm(Fault::Vanish, 0);
            } else {
                drop(v);
                let mut some = restarted(&disks);
                some[m] = None;
                v = open(&some, true);
            }
            let free = |v: &mut Vol| {
                let (total, used, _) = v.statfs();
                total - used
            };
            let mut i = 0;
            let room = free(&mut v);
            while v.store.dev.chunks.len() < chunks + 2 {
                put(
                    &mut v,
                    &mut want,
                    &alloc::format!("g{i}"),
                    bytes(&mut rng, 200_000),
                )
                .unwrap_or_else(|e| panic!("{context}: file {i}, room {room}: {e:?}"));
                i += 1;
            }
            v.sync().unwrap();
            assert!(v.check().ok(), "{context}");
            same(&mut v, &want, &context);
            drop(v);
            let mut v = rebuild_and_trust(&restarted(&disks), m, lost, &context);
            same(&mut v, &want, &context);
        }
    }
}

/// Rows whose parity is still in memory are read right while members fail, and
/// blocks written twice keep the parity right.
#[test]
fn raidz_rows_in_progress_survive_failures() {
    for (profile, n, lost) in [(PROFILE_RAIDZ1, 4, 1), (PROFILE_RAIDZ2, 5, 2)] {
        for seed in 1..200u64 {
            let mut rng = Rng(seed);
            let disks = FaultDisk::group(n, MEMBER_BLOCKS);
            let shape = PoolShape::of(profile, super::super::pool_test_help::GROUP).unwrap();
            let mut pool = Pool::new(disks.clone(), &shape, [7; 16], [8; 16], T0.0).unwrap();
            let mode = crate::engine::store::MODE_DATA;
            crate::engine::pool::PoolHooks::grow_chunk(&mut pool, mode).unwrap();
            let c = pool.chunks.values().find(|c| c.raidz().is_some()).unwrap();
            let (start, len) = (c.logical, 40);
            // Something was there before: columns that are not written yet
            // count as zeros all the same.
            for &(m, ph) in &c.stripes {
                for i in 0..len {
                    let mut d = disks[usize::from(m)].clone();
                    d.write_block(ph + i, &[0x5a; BLOCK_SIZE]).unwrap();
                }
            }
            let mut want: BTreeMap<u64, [u8; BLOCK_SIZE]> = BTreeMap::new();
            let first = rng.below(n as u64);
            for k in 0..lost {
                disks[(first + k) % n].arm(Fault::Vanish, rng.below(40));
            }
            // Rows that are complete: their parity is no longer in memory, and
            // no transaction writes them again.
            let width = (n - lost) as u64;
            let mut written: BTreeSet<u64> = BTreeSet::new();
            for _ in 0..60 {
                let b = start + rng.below(len) as u64;
                let row = start + (b - start) / width * width;
                if (row..row + width).all(|b| written.contains(&b)) {
                    continue;
                }
                written.insert(b);
                let data = [rng.next() as u8; BLOCK_SIZE];
                if pool.write_block(b, &data).is_err() {
                    panic!("profile {profile} seed {seed}: write");
                }
                want.insert(b, data);
                let (&b, data) = want.iter().nth(rng.below(want.len() as u64)).unwrap();
                let mut buf = [0u8; BLOCK_SIZE];
                // One of the ways to read it gives it (the caller has a
                // checksum); a member that fails is known only after a write.
                let ok = (0..pool.copies_of(b))
                    .any(|i| pool.read_copy(b, i, &mut buf).is_ok() && buf == *data);
                assert!(ok, "profile {profile} seed {seed}: block {b}");
                // A row belongs to one transaction.
                if rng.below(10) == 0 {
                    pool.flush().unwrap();
                    want.clear();
                    break;
                }
            }
            let kept = want.clone();
            pool.flush().unwrap();
            for (b, data) in kept {
                let mut buf = [0u8; BLOCK_SIZE];
                let ok = (0..pool.copies_of(b))
                    .any(|i| pool.read_copy(b, i, &mut buf).is_ok() && buf == data);
                assert!(
                    ok,
                    "profile {profile} seed {seed}: block {b} after the flush"
                );
            }
        }
    }
}

/// A full disk under an image file is no fault of the member.
#[test]
fn no_space_drops_nobody() {
    let p = profiles()[1].clone();
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    let mut want = Namespace::new();
    put(&mut v, &mut want, "a", vec![1; 9000]).unwrap();
    disks[1].arm(Fault::Write, 0);
    disks[1].arm.borrow_mut().full = true;
    assert!(put(&mut v, &mut want.clone(), "b", vec![2; 9000]).is_err());
    assert!(disks[1].fired());
    assert_eq!(absent(&v), []);
    put(&mut v, &mut want, "c", vec![3; 9000]).unwrap();
    same(&mut v, &want, "full");
}

/// Members fail at any point of a removal: nothing is lost, and the removal
/// can be finished later.
#[test]
fn a_removal_survives_failures() {
    let mut rng = Rng(19);
    let mut failed = 0;
    let p = Profile {
        name: "remove",
        profile: PROFILE_MIRROR2,
        members: 3,
    };
    for run in 0..240 {
        let context = alloc::format!("run {run}");
        let (disks, mut v) = grown(&p, 1);
        let mut want = Namespace::new();
        for i in 0..6 {
            put(
                &mut v,
                &mut want,
                &alloc::format!("f{i}"),
                bytes(&mut rng, 60_000),
            )
            .unwrap();
        }
        v.sync().unwrap();
        let gone = run % 4;
        let id = v.members()[gone].uuid;
        let m = rng.below(4);
        let fault = [Fault::Write, Fault::Flush, Fault::Vanish][run % 3];
        let most = if fault == Fault::Flush { 12 } else { 250 };
        disks[m].arm(fault, rng.below(most));
        let r = remove(&mut v, gone as u16);
        failed += usize::from(disks[m].fired());
        if !v.needs_remount() {
            let _ = put(&mut v, &mut want.clone(), "late", bytes(&mut rng, 10_000));
        }
        let done = r.is_ok();
        drop(v);
        let mut some = restarted(&disks);
        if done {
            some[gone] = None;
        }
        let mut v = try_mount(&some, false)
            .unwrap_or_else(|e| panic!("{context}: gone {gone} failed {m} {fault:?}: {e:?}"));
        same(&mut v, &want, &context);
        finish_rebuild(&mut v, &context);
        if v.members().iter().any(|m| m.uuid == id) {
            remove(&mut v, gone as u16).unwrap_or_else(|e| panic!("{context}: again: {e:?}"));
        }
        let r = v.check();
        assert!(r.ok(), "{context}: {:#?}", r.problems);
        // Any one member can go.
        let members = devices(&v);
        drop(v);
        assert_eq!(members.len(), 3, "{context}");
        for lost in 0..3 {
            let mut some = members.clone();
            some[lost] = None;
            let mut v = try_mount(&some, true)
                .unwrap_or_else(|e| panic!("{context}: without {lost}: {e:?}"));
            same(&mut v, &want, &context);
        }
    }
    assert!(failed > 40, "only {failed} members failed");
}

/// The new device of a replace fails: the replace reports it, and the pool is
/// whole or can be repaired again.
#[test]
fn a_replacement_that_fails_is_reported() {
    let mut rng = Rng(23);
    let mut failed = 0;
    for (p, lost) in redundant() {
        for run in 0..24 {
            let m = run % p.members;
            let context = alloc::format!("{} run {run}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut want = Namespace::new();
            put(&mut v, &mut want, "f", bytes(&mut rng, 60_000)).unwrap();
            v.sync().unwrap();
            drop(v);
            let mut some = restarted(&disks);
            some[m] = None;
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            let fault = [Fault::Write, Fault::Flush, Fault::Vanish][run % 3];
            let most = if fault == Fault::Flush { 14 } else { 160 };
            new.arm(fault, rng.below(most));
            let mut v = open(&some, true);
            let r = v
                .replace_member(m as u16, new.clone(), [run as u8; 16])
                .and_then(|_| {
                    while !v.rebuild(16)?.done {}
                    Ok(states(&v))
                });
            drop(v);
            match r {
                Ok(s) => assert!(
                    s.iter().all(|s| *s == MemberState::Online),
                    "{context}: reported as done: {s:?}"
                ),
                Err(_) => failed += 1,
            }
            // Once more, with a device that works.
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            let mut v = open(&some, true);
            v.replace_member(m as u16, new, [99; 16])
                .unwrap_or_else(|e| panic!("{context}: again: {e:?}"));
            finish_rebuild(&mut v, &context);
            let r = v.check();
            assert!(r.ok(), "{context}: {:#?}", r.problems);
            let mut members = devices(&v);
            drop(v);
            for k in 1..=lost {
                members[(m + k) % p.members] = None;
            }
            let mut v = try_mount(&members, true).unwrap();
            same(&mut v, &want, &context);
        }
    }
    assert!(failed > 40, "only {failed} replacements failed");
}

/// The new disk fails for good while the pool begins to use it. The pool goes on without
/// it, also if nobody has asked for `degraded`.
#[test]
fn a_new_disk_that_dies_at_once_stops_nothing() {
    let mut failed = 0;
    for (p, _) in redundant() {
        for at in 0..200 {
            let context = alloc::format!("{} at {at}", p.name);
            let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
            let mut v = setup_volume(&p, false, &disks);
            let mut want = Namespace::new();
            put(&mut v, &mut want, "f", bytes(&mut Rng(at as u64), 60_000)).unwrap();
            put(&mut v, &mut want, "g", vec![7; 60_000]).unwrap();
            v.sync().unwrap();
            drop(v);
            let mut v = open(&some(&disks), false);
            let new = FaultDisk::group(1, MEMBER_BLOCKS).remove(0);
            new.arm(Fault::Vanish, at);
            let r = v.replace_member(0, new.clone(), [9; 16]);
            if !new.arm.borrow().vanished {
                // (It lives, and so do all later ones.)
                break;
            }
            failed += 1;
            put(&mut v, &mut want, "later", vec![at as u8; 30_000])
                .unwrap_or_else(|e| panic!("{context}: {r:?}, then {e:?}"));
            let root = v.root().unwrap();
            v.unlink(root, b"g")
                .unwrap_or_else(|e| panic!("{context}: {e:?}"));
            want.remove(&b"g"[..]);
            v.sync().unwrap();
            same(&mut v, &want, &context);
            let r = v.check();
            assert!(r.ok(), "{context}: {:#?}", r.problems);
        }
    }
    assert!(failed > 100, "{failed}");
}

/// A member fails, the pool goes on, and later the power goes: what was synced
/// is there, with the failed member and without it, before and after its
/// rebuild.
fn drop_then_cut(runs: u64) {
    let mut shard = Shard::new();
    for p in profiles().into_iter().filter(|p| p.members > 1) {
        let fresh = FaultDisk::group(p.members, MEMBER_BLOCKS);
        let mut base = setup_volume(&p, true, &fresh);
        let base_model = seed_namespace(&mut base);
        let _ = base.into_dev();
        let (mut late, before) = (0, shard.ran);
        for run in (0..runs).filter(|_| shard.mine()) {
            let seed = 0xD209_0000 ^ u64::from(p.profile) << 40 ^ run;
            let mut rng = Rng(seed | 1);
            let batched = run % 2 == 0;
            let context = alloc::format!("{} run {run} batched={batched}", p.name);
            let disks: Vec<FaultDisk> = fresh.iter().map(FaultDisk::fork).collect();
            // (`fork` shares the power line of the group it came from.)
            fresh[0].cut.set(false);
            let mut v = open(&disks.iter().cloned().map(Some).collect::<Vec<_>>(), false);
            if batched {
                v.set_durability(Durability::Batched {
                    max_dirty_nodes: 100_000,
                })
                .unwrap();
            }
            let mut model = base_model.clone();
            let m = rng.below(p.members as u64);
            let other = (m + 1 + rng.below(p.members as u64 - 1)) % p.members;
            let fault = [Fault::Write, Fault::Flush, Fault::Vanish][rng.below(3)];
            let most = if fault == Fault::Flush { 6 } else { 150 };
            disks[m].arm(fault, rng.below(most));
            disks[other].arm(Fault::PowerCut, 40 + rng.below(700));
            for step in 0..60 {
                let _ = apply_random_call(&mut v, &mut model, &mut rng, step, batched);
                if fresh[0].cut.get() {
                    break;
                }
            }
            let left = state(&v, m) == MemberState::Missing;
            late += usize::from(left && fresh[0].cut.get());
            for d in &disks {
                d.power_cut(&mut rng, true);
            }
            drop(v);
            let mut members = restarted(&disks);
            if left && rng.below(2) == 0 {
                members[m] = None;
            }
            let mut v = open(&members, false);
            let r = v.check();
            assert!(r.ok(), "{context}: {:#?}", r.problems);
            verify_models(&mut v, &model, &context);
            if members[m].is_none() {
                drop(v);
                v = open(&restarted(&disks), false);
            }
            finish_rebuild(&mut v, &context);
            assert!(v.check().ok(), "{context}: after the rebuild");
            verify_models(&mut v, &model, &context);
            let mut members = devices(&v);
            drop(v);
            members[other] = None;
            let mut v = try_mount(&members, true).unwrap();
            verify_models(&mut v, &model, &context);
        }
        let runs = shard.ran - before;
        assert!(
            late * 4 > runs as usize,
            "{}: only {late} of {runs}",
            p.name
        );
    }
    shard.report();
}

#[test]
fn a_power_cut_after_a_member_failed() {
    drop_then_cut(60);
}

#[test]
#[ignore = "long"]
fn a_power_cut_after_a_member_failed_long() {
    drop_then_cut(3_000);
}

/// A member that is one commit slot behind gets it at the next mount, and one with a
/// damaged label is given it again. If it fails there, the pool goes on without it.
#[test]
fn a_member_that_fails_while_it_is_healed_is_left_out() {
    let p = profiles()[1].clone();
    // (A place that takes no slot is not enough to leave a member out: it gets another
    // slot. A flush that fails is.)
    let faults = [None, Some(Fault::Write), Some(Fault::Flush)];
    for (label, fault) in faults.iter().flat_map(|f| [(false, *f), (true, *f)]) {
        let context = alloc::format!("label {label} {fault:?}");
        let fail = fault == Some(Fault::Flush);
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        let mut v = setup_volume(&p, false, &disks);
        let mut want = Namespace::new();
        put(&mut v, &mut want, "a", vec![1; 9000]).unwrap();
        let newest = v.store.generation();
        let total = MEMBER_BLOCKS as u64;
        drop(v);
        let blocks = if label {
            label_blocks(total)[1..].to_vec()
        } else {
            slot_blocks(total, newest % RING_SLOTS).to_vec()
        };
        let read = |b: u64| {
            let mut buf = [0u8; BLOCK_SIZE];
            disks[1].read_block(b, &mut buf).unwrap();
            buf
        };
        let before: Vec<_> = blocks.iter().map(|&b| read(b)).collect();
        for &b in &blocks {
            disks[1].clone().write_block(b, &[0; BLOCK_SIZE]).unwrap();
        }
        disks[1].clone().flush().unwrap();
        let some = restarted(&disks);
        if let Some(fault) = fault {
            disks[1].arm(fault, 0);
        }
        let mut v = open(&some, false);
        assert!(!v.is_read_only(), "{context}");
        put(&mut v, &mut want, "b", vec![2; 9000]).unwrap();
        assert_eq!(disks[1].fired(), fault.is_some(), "{context}");
        let left = if fail {
            MemberState::Missing
        } else {
            MemberState::Online
        };
        assert_eq!(state(&v, 1), left, "{context}");
        same(&mut v, &want, &context);
        drop(v);
        if fault.is_none() {
            for (&b, was) in blocks.iter().zip(&before) {
                assert!(read(b) == *was, "{context}: block {b}");
            }
        }
        let mut v = open(&restarted(&disks), false);
        if fail {
            assert!(is_behind(state(&v, 1)), "{context}");
            finish_rebuild(&mut v, &context);
        }
        let mut members = devices(&v);
        drop(v);
        members[0] = None;
        let mut v = try_mount(&members, true).unwrap();
        same(&mut v, &want, &context);
    }
}

/// A member fails in the last commit of its rebuild, and then that commit is
/// given up because another device is full. The pool goes on without the member,
/// whose progress is void then, as the member misses writes.
#[test]
fn a_rebuild_that_was_given_up_misses_nothing() {
    let mut rng = Rng(0x6A11);
    let p = profiles()
        .into_iter()
        .find(|p| p.name == "mirror2")
        .unwrap();
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    let mut want = Namespace::new();
    put(&mut v, &mut want, "old", bytes(&mut rng, 300_000)).unwrap();
    v.sync().unwrap();
    let _ = v.unmount();
    let mut v = open(&[Some(disks[0].clone()), None], true);
    for i in 0..6 {
        let name = alloc::format!("file {i}");
        put(&mut v, &mut want, &name, bytes(&mut rng, 200_000)).unwrap();
        v.sync().unwrap();
    }
    let root = v.root().unwrap();
    v.unlink(root, b"file 1").unwrap();
    want.remove(b"file 1".as_slice());
    let _ = v.unmount();
    // All but the last step.
    let mut steps = 0;
    let twin: Vec<_> = disks.iter().map(|d| Some(d.fork())).collect();
    let mut v = open(&twin, false);
    while !v.rebuild(8).unwrap().done {
        steps += 1;
    }
    assert!(steps > 3);
    let mut v = open(&restarted(&disks), false);
    for _ in 0..steps {
        assert!(!v.rebuild(8).unwrap().done);
    }
    drop(v);
    let (mut aborted, mut missed) = (0, 0);
    for fail in 0..60 {
        for full in 0..12 {
            let context = alloc::format!("fail {fail} full {full}");
            let disks: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            let mut want = want.clone();
            let mut v = open(&[Some(disks[0].clone()), Some(disks[1].clone())], false);
            disks[1].arm(Fault::Write, fail);
            disks[0].arm(Fault::Write, full);
            disks[0].arm.borrow_mut().full = true;
            let r = v.rebuild(1000);
            let gone = disks[1].fired() && disks[0].fired();
            if r.is_ok() || v.needs_remount() || !gone {
                continue;
            }
            aborted += 1;
            disks[1].arm(Fault::Write, 0);
            let mut new = want.clone();
            let r = put(&mut v, &mut new, "new", bytes(&mut rng, 50_000)).and_then(|()| v.sync());
            if r.is_ok() {
                want = new;
                missed += 1;
            }
            drop(v);
            let disks = restarted(&disks);
            let mut v = open(&disks, false);
            if is_behind(state(&v, 1)) {
                drop(v);
                let mut v = rebuild_and_trust(&disks, 1, 1, &context);
                same(&mut v, &want, &context);
            } else {
                same(&mut v, &want, &context);
            }
        }
    }
    assert!(
        aborted > 5 && missed > 5,
        "{aborted} given up, {missed} written after it"
    );
}
