// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Members that fail in the commits that change the pool itself, and what the
//! pool has in memory afterwards.

use super::*;

/// Whatever failed: a member in use has the last commit, for the next mount as well.
/// (Of a pool that takes no more changes, nothing is said.)
fn agrees(v: &Vol, disks: &[FaultDisk], context: &str) {
    if v.needs_remount() {
        return;
    }
    let forks = disks.iter().map(FaultDisk::fork).collect();
    let next = Volume::mount_pool(forks, true, T0).unwrap_or_else(|e| panic!("{context}: {e:?}"));
    assert_eq!(next.store.generation(), v.store.generation(), "{context}");
    for (m, n) in v.members().iter().zip(next.members()) {
        assert_eq!(m.is_online(), n.is_online(), "{context}: {:?}", m.seat);
    }
}

fn save(v: &mut Vol, name: &str) -> Result<()> {
    let root = v.root()?;
    v.create(root, name.as_bytes(), 0o644)?;
    v.sync()
}

fn named(name: &str) -> Profile {
    let all = redundant().into_iter().map(|x| x.0);
    all.chain(profiles()).find(|p| p.name == name).unwrap()
}

/// Two members fail one after the other in the last commit of a rebuild, the
/// one that was rebuilt first. It is not current then.
#[test]
fn a_rebuilt_member_that_failed_is_not_brought_back() {
    let p = named("mirror3");
    let disks = FaultDisk::group(3, MEMBER_BLOCKS);
    let mut want = Namespace::new();
    let mut rng = Rng(5);
    drop(setup_volume(&p, false, &disks));
    let mut v = open(
        &[some(&disks)[0].clone(), some(&disks)[1].clone(), None],
        true,
    );
    put(&mut v, &mut want, "data", bytes(&mut rng, 60_000)).unwrap();
    v.sync().unwrap();
    drop(v);
    let counts = {
        let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        let mut v = open(&some(&d), false);
        d.iter().for_each(FaultDisk::reset_counts);
        finish_rebuild(&mut v, "");
        [1, 2].map(|m| d[m].io_count(Fault::Write))
    };
    let mut both = 0;
    for back2 in 1..counts[1].min(24) {
        for back1 in 1..counts[0].min(24) {
            let context = alloc::format!("{back2} {back1}");
            let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            let mut v = open(&some(&d), false);
            d[1].arm(Fault::Write, counts[0] - back1);
            d[2].arm(Fault::Write, counts[1] - back2);
            let mut r = Ok(());
            while r.is_ok() && is_behind(state(&v, 2)) {
                r = v.rebuild(64).map(|_| ());
            }
            both += usize::from(d[1].fired() && d[2].fired());
            agrees(&v, &d, &context);
            let current = states(&v);
            let stands = v.store.generation();
            let stuck = v.needs_remount();
            drop(v);
            for m in (0..3).filter(|m| !stuck && current[*m] == MemberState::Online) {
                let mut v = Volume::mount_pool(vec![d[m].fork()], true, T0)
                    .unwrap_or_else(|e| panic!("{context}: only {m}: {e:?}"));
                assert_eq!(v.store.generation(), stands, "{context}: only {m}");
                same(&mut v, &want, &context);
                let r = v.check();
                assert!(r.ok(), "{context}: only {m}: {:#?}", r.problems);
            }
        }
    }
    assert!(both > 15, "{both}");
}

/// Everything that changes the members, with another member failing at any
/// write: the pool in memory is the one of the last commit.
#[test]
fn a_failed_step_after_the_commit_is_not_undone() {
    let mut after = [0; 4];
    for (kind, stood) in after.iter_mut().enumerate() {
        for other in 0..2 {
            for at in 0..90 {
                let context = alloc::format!("kind {kind} other {other} at {at}");
                let p = Profile {
                    name: "changes",
                    profile: PROFILE_MIRROR2,
                    members: if kind == 1 { 2 } else { 3 },
                };
                let disks = FaultDisk::group(4, MEMBER_BLOCKS);
                let mut v = setup_volume(&p, false, &disks[..p.members]);
                save(&mut v, "before").unwrap();
                if kind == 3 {
                    drop(v);
                    let mut two = some(&disks[..3]);
                    two[2] = None;
                    v = open(&two, true);
                    save(&mut v, "more").unwrap();
                    drop(v);
                    v = open(&some(&disks[..3]), false);
                }
                let was = v.store.generation();
                disks[other].arm(Fault::Write, at);
                let r = match kind {
                    0 => v.replace_member(2, disks[3].clone(), [7; 16]).map(|_| ()),
                    1 => v.add_member(disks[3].clone(), [7; 16]).map(|_| ()),
                    2 => remove(&mut v, 2),
                    _ => loop {
                        match v.rebuild(1000) {
                            Ok(r) if r.done => break Ok(()),
                            Ok(_) => {}
                            Err(e) => break Err(e),
                        }
                    },
                };
                *stood += usize::from(r.is_err() && v.store.generation() != was);
                let used = if kind < 2 { &disks[..] } else { &disks[..3] };
                agrees(&v, used, &context);
                let r = v.check();
                if !v.needs_remount() {
                    assert!(r.ok(), "{context}: {:#?}", r.problems);
                }
            }
        }
    }
    // (The other three go on without the member that failed.)
    assert!(after[2] > 0, "{after:?}");
}

/// Members that are recorded as behind already, some of them for more commits than the
/// ring has: nothing is left to record.
#[test]
fn recorded_members_do_not_stop_an_unmount() {
    let p = named("mirror3");
    let disks = FaultDisk::group(3, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    save(&mut v, "before").unwrap();
    drop(v);
    let all = some(&disks);
    let mut v = open(&[all[0].clone(), None, all[2].clone()], true);
    save(&mut v, "a").unwrap();
    drop(v);
    let mut hit = 0;
    for at in 0..60 {
        let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        let mut v = open(&[Some(d[0].clone()), None, None], true);
        d[0].arm(Fault::PowerCut, at);
        hit += usize::from(save(&mut v, "b").is_err());
        drop(v);
        let all = restarted(&d);
        for rebuild in [false, true] {
            let context = alloc::format!("{at} {rebuild}");
            let all: Vec<_> = all
                .iter()
                .map(|d| d.as_ref().map(FaultDisk::fork))
                .collect();
            let mut v = open(&all, false);
            if rebuild {
                finish_rebuild(&mut v, &context);
            }
            v.unmount().unwrap_or_else(|e| panic!("{context}: {e:?}"));
            let v = try_mount(&all, true).unwrap();
            let flags = v.store.committed.flags;
            assert!(flags & crate::engine::store::SLOT_CLEAN != 0, "{context}");
        }
    }
    assert!(hit > 10, "{hit}");
}

/// A member without stripes that is being replaced fails: the others go on.
#[test]
fn a_replacement_without_stripes_that_fails_does_not_stop_the_mount() {
    let p = named("mirror2");
    for fault in [Fault::Write, Fault::Flush, Fault::Vanish] {
        let (disks, mut v) = grown(&p, 1);
        let new = FaultDisk::new_with_cut(MEMBER_BLOCKS, disks[0].cut.clone());
        v.replace_member(2, new.clone(), [7; 16]).unwrap();
        drop(v);
        let all = vec![Some(disks[0].clone()), Some(disks[1].clone()), Some(new)];
        let mut v = open(&all, false);
        assert!(is_behind(state(&v, 2)));
        let last = all[2].as_ref().unwrap();
        last.arm(fault, 0);
        save(&mut v, "after").unwrap();
        let r = v.rebuild(1000);
        assert!(last.fired(), "{fault:?}");
        // (Then the rebuild says so.)
        let online = state(&v, 2) == MemberState::Online;
        assert_eq!(
            r.map(|r| r.done),
            if online { Ok(true) } else { Err(NxfsError::Io) }
        );
        assert!(!online || fault == Fault::Write, "{fault:?}");
        save(&mut v, "later").unwrap();
    }
}

/// Another member has no space while an add is finished: the new one stays, and
/// the pool can be mounted.
#[test]
fn a_full_member_does_not_drop_the_new_one() {
    let p = named("mirror2");
    let (disks, mut v) = grown(&p, 1);
    save(&mut v, "before").unwrap();
    drop(v);
    let mut v = open(
        &[Some(disks[0].clone()), Some(disks[1].clone()), None],
        false,
    );
    save(&mut v, "without").unwrap();
    drop(v);
    let (mut fired, mut kept) = (0, 0);
    for at in 0..40 {
        let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        d[0].arm(Fault::Write, at);
        d[0].arm.borrow_mut().full = true;
        let Ok(v) = try_mount(&some(&d), false) else {
            continue; // the slot itself
        };
        fired += usize::from(d[0].fired());
        kept += usize::from(d[0].fired() && is_behind(state(&v, 2)));
        assert_ne!(state(&v, 2), MemberState::Missing, "{at}");
    }
    assert!(fired > 3 && kept > 0, "{fired} {kept}");
}

/// Once a member has failed, chunks that lack another one take writes, too.
#[test]
fn chunks_of_an_absent_member_open_when_another_fails() {
    let p = named("mirror2 on 4");
    let disks = FaultDisk::group(4, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    save(&mut v, "before").unwrap();
    drop(v);
    let mut seen = 0;
    for (gone, fails) in (0..4).flat_map(|a| (0..4).map(move |b| (a, b))) {
        for at in [0, 5, 20, 40] {
            let d: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
            let mut all = some(&d);
            all[gone] = None;
            d[fails].arm(Fault::Write, at);
            let Ok(mut v) = try_mount(&all, false) else {
                continue;
            };
            let _ = save(&mut v, "one");
            let _ = save(&mut v, "two");
            if v.store.is_read_only() || !v.store.dev.writes_degraded() {
                continue;
            }
            seen += 1;
            let chunks: Vec<_> = v.store.dev.chunks.keys().copied().collect();
            for c in chunks {
                assert!(v.store.in_place_ok(c, 1), "{gone} {fails} {at}: chunk {c}");
            }
        }
    }
    assert!(seen > 0);
}

/// Something of the start of a rebuild cannot be written: the pool goes on, with the
/// member or without it.
#[test]
fn a_rebuild_that_did_not_start_binds_nobody() {
    let p = named("mirror2");
    let mut met = BTreeSet::new();
    for (at, fault) in (0..60).flat_map(|i| [(i, Fault::Write), (i, Fault::Vanish)]) {
        let context = alloc::format!("{fault:?} {at}");
        let disks = FaultDisk::group(2, MEMBER_BLOCKS);
        drop(setup_volume(&p, false, &disks));
        let mut v = open(&[Some(disks[0].clone()), None], true);
        save(&mut v, "a").unwrap();
        drop(v);
        let mut v = open(&some(&disks), false);
        disks[1].arm(fault, at);
        let mut r = Ok(false);
        while r == Ok(false) {
            r = v.rebuild(64).map(|p| p.done);
        }
        assert!(!v.needs_remount(), "{context}");
        if disks[1].fired() {
            met.insert((fault, r.is_ok()));
        }
        assert_eq!(state(&v, 1) == MemberState::Online, r.is_ok(), "{context}");
        save(&mut v, "b").unwrap_or_else(|e| panic!("{context}: {e:?}"));
        drop(v);
        let mut v = open(&restarted(&disks), false);
        finish_rebuild(&mut v, "again");
        assert!(v.members().iter().all(|m| m.is_online()));
        assert!(v.check().ok());
    }
    assert!(met.contains(&(Fault::Vanish, false)), "{met:?}");
    assert!(met.contains(&(Fault::Write, true)), "{met:?}");
}

/// A flush that fails drops the member, whatever reason it gives.
#[test]
fn a_full_flush_drops_the_member() {
    let p = named("mirror2");
    let disks = FaultDisk::group(2, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    disks[1].arm(Fault::Flush, 0);
    disks[1].arm.borrow_mut().full = true;
    save(&mut v, "a").unwrap();
    assert_eq!(state(&v, 1), MemberState::Missing);
}
