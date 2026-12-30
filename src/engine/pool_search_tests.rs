// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a search over all short histories of a pool found, as a short history of its
//! own.

use super::*;

fn forks(disks: &[FaultDisk]) -> Vec<FaultDisk> {
    disks.iter().map(FaultDisk::fork).collect()
}

/// A member whose rebuild was cut off says so in its slot, and does not have all of its
/// blocks. If all members that it was rebuilt from are lost then, and one is there that
/// was away longer, that one has everything of the older state without the ruin. With it,
/// the pool says that something newer is missing, and changes nothing.
#[test]
fn an_older_member_is_whole_without_one_of_a_rebuild_that_was_cut_off() {
    let (p, _) = redundant()
        .into_iter()
        .find(|p| p.0.name == "mirror3")
        .unwrap();
    let disks = FaultDisk::group(3, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    let mut want = Namespace::new();
    let mut rng = Rng(1);
    for name in ["a", "b", "c"] {
        put(&mut v, &mut want, name, bytes(&mut rng, 60_000)).unwrap();
        v.sync().unwrap();
    }
    drop(v);
    let on = |d: &[FaultDisk], i: usize| Some(d[i].clone());
    let mut newer = want.clone();
    let mut v = open(&[on(&disks, 0), None, None], true);
    let root = v.root().unwrap();
    for name in ["a", "b"] {
        v.unlink(root, name.as_bytes()).unwrap();
        newer.remove(name.as_bytes());
    }
    put(&mut v, &mut newer, "d", bytes(&mut rng, 100_000)).unwrap();
    v.sync().unwrap();
    drop(v);
    let mut met = 0;
    for part in 0.. {
        // Member 1 comes back, and its rebuild ends after some parts.
        let d = forks(&disks);
        let mut v = open(&[on(&d, 0), on(&d, 1), None], true);
        assert!(is_behind(state(&v, 1)));
        let mut done = false;
        for _ in 0..part {
            done |= v.rebuild(5).unwrap().done;
        }
        drop(v);
        if done {
            assert!(part > 3);
            break;
        }
        // Then member 0 is lost.
        let context = alloc::format!("{part} parts");
        let e = forks(&d);
        let mut v = open(&[None, None, on(&e, 2)], true);
        assert!(!v.is_read_only(), "{context}");
        same(&mut v, &want, &context);
        let r = v.check();
        assert!(r.ok(), "{context}: {:#?}", r.problems);
        assert_eq!(v.scrub().unwrap().bad, 0, "{context}");
        drop(v);
        // (Mounted only to read, and to write.)
        let was: Vec<_> = d.iter().map(image).collect();
        for read_only in [true, false] {
            let options = PoolOptions {
                read_only,
                ..DEGRADED
            };
            let both = d[1..].to_vec();
            let r = Volume::mount_pool_with(both, T0, &MountOptions::default(), &options);
            let r = r.map(|_| ());
            assert!(
                matches!(r, Err(PoolError::NewerElsewhere(..))),
                "{context}: {r:?}"
            );
        }
        assert!(d.iter().map(image).eq(was), "{context}");
        met += 1;
    }
    assert!(met > 3);
}
