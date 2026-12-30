// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Which device is a member's, and which is not (`POOLS.md` 5): the ways to two
//! histories that a review found, one by one. Random ones: `pool_history_tests`.

use super::*;
use crate::format::slot::SlotRef;

/// The slots on `d`: (block, generation).
pub(super) fn slots(d: &FaultDisk) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for b in (0..RING_SLOTS).flat_map(|i| slot_blocks(d.total_blocks(), i)) {
        let mut buf = [0u8; BLOCK_SIZE];
        d.read_block(b, &mut buf).unwrap();
        if let Ok(s) = SlotRef::over(&buf)
            && s.generation() > 0
        {
            out.push((b, s.generation()));
        }
    }
    out
}

pub(super) fn newest(d: &FaultDisk) -> u64 {
    slots(d).iter().map(|s| s.1).max().unwrap()
}

/// As if the power had failed before `d` got the slots after `generation`.
pub(super) fn without_slots_after(d: &FaultDisk, generation: u64) {
    let mut d = d.clone();
    for (b, _) in slots(&d).into_iter().filter(|s| s.1 > generation) {
        d.write_block(b, &[0u8; BLOCK_SIZE]).unwrap();
    }
    d.flush().unwrap();
}

/// A pool of these members only, written.
fn alone(disks: &[FaultDisk], on: &[usize]) -> Vol {
    let some: Vec<_> = on.iter().map(|&m| Some(disks[m].clone())).collect();
    open(&some, true)
}

/// One commit, reported as done.
fn save(v: &mut Vol, name: &str) {
    let root = v.root().unwrap();
    v.create(root, name.as_bytes(), 0o644).unwrap();
    v.sync().unwrap();
}

fn save_some(v: &mut Vol, name: &str, n: usize) {
    for i in 0..n {
        save(v, &alloc::format!("{name}{i}"));
    }
}

/// These devices have something of their own: nobody mounts them without a question,
/// and nothing is written.
fn stay_apart(disks: &[FaultDisk], context: &str) {
    let was: Vec<_> = disks.iter().map(image).collect();
    for degraded in [false, true] {
        let opts = PoolOptions {
            degraded,
            ..Default::default()
        };
        let r = Volume::mount_pool_with(disks.to_vec(), T0, &MountOptions::default(), &opts);
        assert!(
            matches!(r, Err(PoolError::UsedInParts(_))),
            "{context}: {:?}",
            r.err()
        );
    }
    let is: Vec<_> = disks.iter().map(image).collect();
    assert!(is == was, "{context}: something was written");
}

fn new_disk(like: &FaultDisk) -> FaultDisk {
    FaultDisk::new_with_cut(MEMBER_BLOCKS, like.cut.clone())
}

fn pool_of(profile: u8, members: usize) -> (Vec<FaultDisk>, Vol) {
    let p = Profile {
        name: "",
        profile,
        members,
    };
    let disks = FaultDisk::group(members, MEMBER_BLOCKS);
    let mut v = setup_volume(&p, false, &disks);
    save_some(&mut v, "before", 4);
    (disks, v)
}

/// The last common commit reached one member only. The other one goes on with a
/// new partner in place of the first.
#[test]
fn a_half_with_a_new_partner_stays_apart() {
    for late in [0, 1] {
        for more in 0..3 {
            let (disks, v) = pool_of(PROFILE_MIRROR2, 2);
            drop(v);
            without_slots_after(&disks[late], newest(&disks[0]) - 1);
            save(&mut alone(&disks, &[0]), "a");
            let new = new_disk(&disks[0]);
            let mut b = alone(&disks, &[1]);
            b.replace_member(0, new.clone(), [2; 16]).unwrap();
            if more == 2 {
                drop(b);
                b = open(&[Some(new), Some(disks[1].clone())], false);
            }
            if more > 0 {
                save(&mut b, "b");
            }
            drop(b);
            stay_apart(&disks, &alloc::format!("late {late} more {more}"));
        }
    }
}

/// A device that is too small now has the place of a member, which is used alone
/// meanwhile.
#[test]
fn a_wrong_device_does_not_hide_the_member() {
    let (disks, v) = pool_of(PROFILE_MIRROR2, 2);
    drop(v);
    let wrong = new_disk(&disks[0]);
    let mut v = alone(&disks, &[0]);
    v.replace_member(1, wrong.clone(), [1; 16]).unwrap();
    drop(v);
    wrong.cut_off.set(1);
    let mut v = open(&[Some(disks[0].clone()), Some(wrong)], true);
    assert_eq!(absent(&v), [(1, MemberFault::Absent)]);
    save(&mut v, "a");
    drop(v);
    save(&mut alone(&disks, &[1]), "b");
    stay_apart(&disks, "");
}

/// Two members fail one after the other while slots are written. The two are
/// used together, and the third one gets a new partner.
#[test]
fn members_that_fail_one_after_the_other_are_both_recorded() {
    let mut met = 0;
    for clean in [false, true] {
        for (first, second) in (0..3).flat_map(|a| (0..40).step_by(3).map(move |b| (a, b))) {
            let context = alloc::format!("clean {clean} {first} {second}");
            let (disks, mut v) = pool_of(PROFILE_MIRROR3, 3);
            if clean {
                disks[1].arm(Fault::Vanish, first);
                disks[2].arm(Fault::Vanish, second);
                v.unmount().unwrap();
            } else {
                disks[1].arm(Fault::Vanish, 12 + 3 * first);
                disks[2].arm(Fault::Vanish, second);
                save(&mut v, "one more");
                drop(v);
            }
            for d in &disks {
                *d.arm.borrow_mut() = Arm::default();
            }
            save(&mut alone(&disks, &[0]), "a");
            let new = new_disk(&disks[0]);
            let mut v = alone(&disks, &[0]);
            v.replace_member(2, new.clone(), [2; 16]).unwrap();
            while !v.rebuild(1000).unwrap().done {}
            assert_eq!(state(&v, 2), MemberState::Online);
            save(&mut v, "a2");
            drop(v);
            // (If nobody can say that they have everything, there is a question.)
            let opts = MountOptions::default();
            let two = disks[1..].to_vec();
            let Ok(mut v) = Volume::mount_pool_with(two, T0, &opts, &DEGRADED) else {
                continue;
            };
            save(&mut v, "b");
            let used = state(&v, 1) == MemberState::Online;
            drop(v);
            let mix = [disks[0].clone(), disks[1].clone(), new];
            if used {
                met += 1;
                stay_apart(&mix, &context);
            } else {
                // (It got nothing of "b" yet, and has nothing of its own.)
                let v = Volume::mount_pool(mix.to_vec(), true, T0).unwrap();
                assert!(is_behind(state(&v, 1)), "{context}");
            }
        }
    }
    assert!(met > 10, "{met}");
}

/// Both halves get a new device in the same place, and the two are mixed up:
/// what was rebuilt on one is not on the other.
#[test]
fn a_rebuild_does_not_go_on_with_another_device() {
    let (disks, mut v) = pool_of(PROFILE_MIRROR3, 3);
    let id = v.members()[0].uuid;
    let mut want = Namespace::new();
    let mut rng = Rng(77);
    put(&mut v, &mut want, "data", bytes(&mut rng, 400_000)).unwrap();
    v.sync().unwrap();
    drop(v);
    let (new_a, new_b) = (new_disk(&disks[0]), new_disk(&disks[0]));
    let mut a = alone(&disks, &[0]);
    a.replace_member(2, new_a, [1; 16]).unwrap();
    assert!(!a.rebuild(60).unwrap().done);
    assert!(a.members()[2].cursor() > 0);
    drop(a);
    let mut b = alone(&disks, &[1]);
    b.replace_member(2, new_b.clone(), [1; 16]).unwrap();
    drop(b);
    let two = vec![disks[0].clone(), new_b.clone()];
    let mount = |part| {
        let opts = PoolOptions {
            degraded: true,
            part,
            ..Default::default()
        };
        Volume::mount_pool_with(two.clone(), T0, &MountOptions::default(), &opts)
    };
    let r = mount(None);
    assert!(
        matches!(r, Err(PoolError::NewerElsewhere(_))),
        "{:?}",
        r.err()
    );
    let mut v = mount(Some(id)).unwrap();
    assert_eq!(v.members()[2].cursor(), 0);
    while !v.rebuild(1000).unwrap().done {}
    assert_eq!(state(&v, 2), MemberState::Online);
    drop(v);
    let mut v = open(&[Some(new_b)], true);
    same(&mut v, &want, "the other device");
}

/// Of four members, three of which have everything, two and two are used separately.
/// Then the first half replaces the partner of `m`: `m` must be left alone.
/// Returns the disks, with the new one in place of the partner.
fn replace_the_partner(disks: &[FaultDisk], m: usize) -> Vec<FaultDisk> {
    let j = (0..4).find(|&j| j != m).unwrap();
    let (own, other): (Vec<_>, Vec<_>) = (0..4).partition(|&i| i != m && i != j);
    save_some(&mut alone(disks, &own), "a", 9);
    save(&mut alone(disks, &other), "precious");
    let new = new_disk(&disks[0]);
    let mut a = alone(disks, &own);
    a.replace_member(j as u16, new.clone(), [3; 16]).unwrap();
    while !a.rebuild(1000).unwrap().done {}
    assert_eq!(state(&a, j), MemberState::Online);
    save_some(&mut a, "c", 5);
    let mut mix = disks.to_vec();
    mix[j] = new;
    mix
}

/// Mirrors of three on four members. The fourth one has room for a removal.
fn mirror3_on_4() -> (Vec<FaultDisk>, Vol) {
    let (mut disks, mut v) = pool_of(PROFILE_MIRROR3, 3);
    disks.push(new_disk(&disks[0]));
    v.add_member(disks[3].clone(), [0x80; 16]).unwrap();
    save(&mut v, "four");
    (disks, v)
}

/// A member with a commit of its own is known as such whatever else its record says: that
/// it is being removed, or that a stripe is being moved to it.
#[test]
fn a_member_that_keeps_its_state_is_not_known_by_a_new_partner() {
    let (mut moving, mut removing) = (0, 0);
    for at in (0..160).step_by(4) {
        let (disks, mut v) = mirror3_on_4();
        disks[2].arm(Fault::PowerCut, at);
        let _ = remove(&mut v, 2);
        drop(v);
        let v = try_mount(&restarted(&disks), true).unwrap();
        let to = v.pool().moves.first().map(|mv| usize::from(mv.to));
        let gone = v.members().len() < 4;
        let begun = v.members().iter().any(|m| m.removing);
        drop(v);
        if gone {
            break;
        }
        let m = to.unwrap_or(2);
        moving += usize::from(to.is_some());
        removing += usize::from(begun);
        let context = alloc::format!("at {at}: {m}, moving to {to:?}, removing {begun}");
        stay_apart(&replace_the_partner(&disks, m), &context);
    }
    assert!(moving > 1 && removing > 1, "{moving} {removing}");
}

/// Copies of all members are used separately, for a shorter time than the pool.
/// A copy of the member that the pool lacks has commits of its own; that member
/// itself has none. (One commit more is not told apart from the pool's own last one,
/// which the others may not have.)
#[test]
fn a_copy_that_went_on_is_not_taken_for_the_member() {
    for (own, more) in [(2, 1), (2, 9), (3, 12), (6, 14)] {
        let context = alloc::format!("{own} and {more}");
        let (disks, v) = mirror3_on_4();
        drop(v);
        let copies: Vec<_> = disks.iter().map(FaultDisk::fork).collect();
        save_some(&mut alone(&copies, &[0, 1, 2, 3]), "own", own);
        let mut v = alone(&disks, &[0, 1, 3]);
        save_some(&mut v, "more", more);
        drop(v);
        let mut mix = disks.clone();
        mix[2] = copies[2].clone();
        let r = Volume::mount_pool(mix, false, T0);
        // (One that the others do not have as their newest: they could lack it.)
        assert!(
            matches!(
                r,
                Err(PoolError::UsedInParts(_) | PoolError::NewerElsewhere(_))
            ),
            "{context}: {:?}",
            r.err()
        );
        let v = Volume::mount_pool(disks, true, T0).unwrap();
        assert!(is_behind(state(&v, 2)), "{context}");
    }
}

/// A removal is finished without the member, which was used elsewhere. When it
/// turns up it is not cleared.
#[test]
fn a_removed_member_with_commits_of_its_own_is_not_wiped() {
    let (disks, mut v) = mirror3_on_4();
    let id = v.members()[1].uuid;
    // (The flag.)
    while !v.members()[2].removing {
        assert!(!v.remove_member(2, 1).unwrap().done);
    }
    drop(v);
    let mix = replace_the_partner(&disks, 2);
    let own = mix[2].clone();
    let was = image(&own);
    let some: Vec<_> = (0..4).map(|m| (m != 2).then(|| mix[m].clone())).collect();
    let mut v = open(&some, true);
    assert!(remove(&mut v, 2).is_ok());
    assert_eq!(v.members().len(), 3);
    drop(v);
    stay_apart(&mix, "removed");
    let opts = PoolOptions {
        part: Some(id),
        ..Default::default()
    };
    for part in [opts, PoolOptions::default()] {
        // (Asked once, not again.)
        let v = Volume::mount_pool_with(mix.clone(), T0, &MountOptions::default(), &part);
        let mut v = v.unwrap_or_else(|e| panic!("{part:?}: {e:?}"));
        assert_eq!(v.members().len(), 3);
        save(&mut v, if part.part.is_some() { "x" } else { "y" });
        assert!(image(&own) == was);
    }
}
