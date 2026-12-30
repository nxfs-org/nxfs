// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A rebuilt member has the same nodes as the others, whatever it had before.

use super::*;

fn layouts() -> Vec<Profile> {
    redundant().into_iter().map(|r| r.0).collect()
}

/// A pool with some files that everybody has.
fn begun(p: &Profile, rng: &mut Rng) -> (Vec<FaultDisk>, Namespace) {
    let disks = FaultDisk::group(p.members, MEMBER_BLOCKS);
    let mut v = setup_volume(p, false, &disks);
    let mut want = Namespace::new();
    for i in 0..4 {
        put(
            &mut v,
            &mut want,
            &alloc::format!("f{i}"),
            bytes(rng, 30_000),
        )
        .unwrap();
    }
    v.unmount().unwrap();
    (disks, want)
}

/// Rebuild all of `v`, in steps of `step` with a new mount after each one if
/// `again`; then every node is the same everywhere, and nothing depends on one
/// member.
fn rebuilt(mut v: Vol, want: &Namespace, again: bool, context: &str) {
    if again {
        while !v.rebuild(5).unwrap().done {
            v = Volume::mount_pool(v.into_devices(), false, T0).unwrap();
        }
    }
    finish_rebuild(&mut v, context);
    let n = v.members().len();
    let r = v.check();
    assert!(r.ok(), "{context}: {:#?}", r.problems);
    let s = v.scrub().unwrap();
    assert_eq!((s.bad, s.unrecoverable), (0, 0), "{context}: {s:?}");
    v.sync().unwrap();
    let disks = here(&devices(&v));
    drop(v);
    assert_eq!(disks.len(), n, "{context}");
    for m in 0..n {
        // (Copies: a session that may write leaves a note that `m` was not there.)
        let mut some: Vec<_> = disks.iter().map(|d| Some(d.fork())).collect();
        some[m] = None;
        let context = alloc::format!("{context}, without {m}");
        let mut v = open(&some, true);
        same(&mut v, want, &context);
        let r = v.check();
        assert!(r.ok(), "{context}: {:#?}", r.problems);
    }
}

/// Two parts of a pool were written separately, with changes of the same kind:
/// their nodes are in the same places, with the same generations. A `replace` of
/// a member by its own device from the other part takes nothing from it.
#[test]
fn a_member_from_another_history_brings_no_nodes() {
    let mut rng = Rng(23);
    for p in layouts() {
        for m in 0..p.members {
            for (writes, again) in [(1, false), (3, false), (3, true)] {
                let context = alloc::format!("{} member {m} {writes} {again}", p.name);
                let (here, base) = begun(&p, &mut rng);
                let there: Vec<FaultDisk> = here.iter().map(FaultDisk::fork).collect();
                let mut wants = Vec::new();
                for (disks, without) in [(&here, m), (&there, (m + 1) % p.members)] {
                    let mut some = restarted(disks);
                    some[without] = None;
                    let mut v = open(&some, true);
                    let mut want = base.clone();
                    for i in 0..writes {
                        let data = bytes(&mut rng, 30_000);
                        put(&mut v, &mut want, &alloc::format!("f{i}"), data).unwrap();
                        v.sync().unwrap();
                    }
                    v.unmount().unwrap();
                    wants.push(want);
                }
                let mut some = restarted(&here);
                some[m] = None;
                {
                    let some: Vec<_> = some
                        .iter()
                        .map(|d| d.as_ref().map(FaultDisk::fork))
                        .collect();
                    let own = there[m].fork();
                    let mut v = open(&some, true);
                    v.replace_member(m as u16, own, [9; 16]).unwrap();
                    rebuilt(v, &wants[0], again, &context);
                }
            }
        }
    }
}
