// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The lines of the two tables of POOLS 5, one by one. (What they mean together is tried
//! by the histories of `engine::pool_history_tests`.)

use super::pool_choice::*;
use alloc::vec;
use alloc::vec::Vec;

const A: DeviceUuid = [1; 16];
const B: DeviceUuid = [2; 16];
const C: DeviceUuid = [3; 16];

fn seat(device: DeviceUuid, current: bool, known: Known) -> Seat {
    Seat {
        device,
        number: u16::from(device[0]),
        current,
        known,
    }
}

fn now(device: DeviceUuid) -> Seat {
    seat(device, true, Known::default())
}

fn behind(device: DeviceUuid, known: Known) -> Seat {
    seat(device, false, known)
}

/// Its id is `id`, its parent `id` - 1 with the trees `parent_trees`. (Those from 70 on
/// are of another line.)
fn commit(id: u64, trees: u64, parent_trees: u64, seats: &[Seat]) -> Commit {
    Commit {
        generation: if id < 70 { id } else { 4 },
        id,
        parent: id - 1,
        trees,
        parent_trees,
        seats: seats.to_vec(),
        unknown: false,
    }
}

fn device(device: DeviceUuid, slots: &[Commit]) -> Device {
    Device {
        device,
        slots: slots.to_vec(),
    }
}

/// What the last device is under the head `id`.
fn last_under(id: u64, devices: &[Device], gone: &[(DeviceUuid, Known)]) -> Role {
    let all = Devices(devices);
    let mut read = |_: At, _: &[bool]| {
        TreeRead::Read(Tree {
            chunks: Vec::new(),
            gone: gone.to_vec(),
        })
    };
    let found = match all.choose(&mut read).choice {
        Choice::Head(c) | Choice::NewerElsewhere(c) | Choice::MembersMissing(c) => vec![c],
        Choice::UsedInParts(all) => all,
        c => panic!("{c:?}"),
    };
    let mut found = found.into_iter().filter(|c| all.commit(c.at).id == id);
    *found.next().unwrap().roles.last().unwrap()
}

#[test]
fn a_device_that_the_head_calls_current() {
    let both = [now(A), now(B)];
    let line = |trees: [u64; 5]| -> Vec<Commit> {
        let one = |i: usize| commit(i as u64 + 1, trees[i], trees[i - 1], &both);
        (1..5).rev().map(one).collect()
    };
    let under = |a: &[Commit], x: Commit| {
        let old = commit(x.id - 1, 999, 998, &both);
        last_under(5, &[device(A, a), device(B, &[x, old])], &[])
    };
    let other = line([10, 20, 30, 40, 50]);
    // The head and its parent.
    assert_eq!(under(&other, other[0].clone()), Role::Current);
    assert_eq!(under(&other, other[1].clone()), Role::Current);
    // Older: nothing but slots has changed since, or more.
    let same = line([10, 50, 50, 50, 50]);
    assert_eq!(under(&same, same[2].clone()), Role::Current);
    assert_eq!(under(&other, other[2].clone()), Role::Damaged);
    // A slot that nobody else has, with the trees of the head, of its parent (which is
    // in no ring here), or of an older one.
    let only = |trees| commit(77, trees, 9, &both);
    let head = &other[..1];
    assert_eq!(under(head, only(50)), Role::Behind { now: true });
    assert_eq!(under(head, only(40)), Role::Behind { now: true });
    assert_eq!(under(head, only(30)), Role::Separate);
    assert_eq!(under(&other, only(30)), Role::Behind { now: true });
    // It is being rebuilt, somewhere else.
    let elsewhere = commit(77, 9, 9, &[now(A), behind(B, Known::default())]);
    assert_eq!(under(&other, elsewhere), Role::NewerElsewhere);
}

/// The head 5 has the trees 50, its parent 40. `r`: what it knows about B.
fn b_behind(r: Known, x: Commit) -> Role {
    let head = commit(5, 50, 40, &[now(A), behind(B, r)]);
    last_under(5, &[device(A, &[head]), device(B, &[x])], &[])
}

#[test]
fn a_device_that_the_head_calls_behind() {
    let both = [now(A), now(B)];
    let forever = Role::Behind { now: false };
    let base = Known {
        base_id: 3,
        base_parent: 2,
        base_trees: 30,
        base_parent_trees: 20,
        ..Known::default()
    };
    // The base, its parent, and slots with their trees.
    for (id, trees) in [(3, 7), (2, 7), (77, 30), (77, 20)] {
        assert_eq!(b_behind(base, commit(id, trees, 6, &both)), forever);
    }
    let given_up = Known {
        given_up: 77,
        ..Known::default()
    };
    assert_eq!(b_behind(given_up, commit(77, 7, 6, &both)), forever);
    assert_eq!(b_behind(base, commit(77, 7, 6, &both)), Role::Separate);
    // Without a base its trees say nothing.
    let no_base = Known { base_id: 0, ..base };
    assert_eq!(b_behind(no_base, commit(77, 30, 6, &both)), Role::Separate);

    // It is being rebuilt: with the slot that the head knows, with the parent of the
    // head, and with another one.
    let rebuilt = |id| commit(id, 7, 6, &[now(A), behind(B, Known::default())]);
    let cursor = Known {
        cursor_slot: 77,
        ..Known::default()
    };
    assert_eq!(b_behind(cursor, rebuilt(77)), forever);
    assert_eq!(b_behind(cursor, rebuilt(4)), Role::Behind { now: true });
    assert_eq!(b_behind(cursor, rebuilt(78)), Role::NewerElsewhere);

    // A new device: what is on it does not name it.
    let foreign = commit(77, 7, 6, &[now(A), now(C)]);
    assert_eq!(b_behind(Known::default(), foreign.clone()), forever);
    assert_eq!(b_behind(base, foreign), Role::Separate);
}

/// The head is on a third device only, and the first one has its parent.
#[test]
fn the_trees_of_a_head_that_no_current_member_has() {
    let b = Known {
        base_id: 3,
        ..Known::default()
    };
    for r in [behind(B, b), now(B)] {
        let seats = [now(A), r, behind(C, Known::default())];
        let head = commit(5, 50, 40, &seats);
        let parent = commit(4, 40, 30, &seats);
        let x = commit(77, 50, 6, &[now(A), now(B)]);
        let devices = [device(C, &[head]), device(A, &[parent]), device(B, &[x])];
        assert_eq!(last_under(5, &devices, &[]), Role::Behind { now: true });
    }
}

/// One commit more than the base, that nobody was told about, or perhaps somebody.
#[test]
fn one_commit_more_than_the_base() {
    let b = Known {
        base_id: 3,
        ..Known::default()
    };
    let c = Known {
        base_id: 2,
        base_trees: 20,
        cursor_slot: 88,
        given_up: 99,
        ..Known::default()
    };
    let more = commit(4, 7, 30, &[now(A), now(B), now(C)]);
    let head = commit(15, 50, 40, &[now(A), behind(B, b), behind(C, c)]);
    let under = |x: Option<Commit>| {
        let mut all = vec![device(A, core::slice::from_ref(&head))];
        all.extend(x.map(|x| device(C, &[x])));
        all.push(device(B, core::slice::from_ref(&more)));
        last_under(15, &all, &[])
    };
    let quiet = Role::Behind { now: true };
    let seats = &more.seats[..];
    // The other one has the base, its trees, those of the head, the slot of its rebuild,
    // or this very commit.
    for (id, trees) in [(2, 9), (76, 20), (76, 50), (88, 9)] {
        assert_eq!(under(Some(commit(id, trees, 6, seats))), quiet, "{id}");
    }
    assert_eq!(under(Some(more.clone())), quiet);
    // It was given up, has something else, or is not here.
    for id in [99, 76] {
        let r = under(Some(commit(id, 9, 6, seats)));
        assert_eq!(r, Role::NewerElsewhere, "{id}");
    }
    assert_eq!(under(None), Role::NewerElsewhere);
}

#[test]
fn a_device_that_the_head_does_not_name() {
    let head = commit(5, 50, 40, &[now(A)]);
    let under = |x: Commit, gone: &[(DeviceUuid, Known)]| {
        let a = device(A, core::slice::from_ref(&head));
        last_under(5, &[a, device(B, &[x])], gone)
    };
    let own = commit(77, 7, 6, &[now(A), now(B)]);
    // It was never finished adding.
    let foreign = commit(77, 7, 6, &[now(A)]);
    assert_eq!(under(foreign, &[]), Role::Outside { now: false });
    // It has what the head has.
    let same = commit(77, 50, 6, &[now(A), now(B)]);
    assert_eq!(under(same, &[]), Role::Outside { now: true });
    assert_eq!(under(own.clone(), &[]), Role::Separate);
    let known = Known {
        given_up: 77,
        ..Known::default()
    };
    let gone = [(B, known)];
    assert_eq!(under(own.clone(), &gone), Role::Outside { now: false });
    assert_eq!(under(own, &[(C, known)]), Role::Separate);
}

/// The device tree is on a member that is not here, and nothing else says what B is: the
/// message names the commit, and nobody is asked to choose a part.
#[test]
fn a_tree_that_is_on_a_missing_member_is_not_damage() {
    let head = commit(5, 50, 40, &[now(A), now(C)]);
    let stranger = commit(77, 7, 6, &[now(B), now(C)]);
    let choose = |devices: &[Device]| {
        let mut read = |_: At, _: &[bool]| TreeRead::Missing;
        Devices(devices).choose(&mut read)
    };
    let a = device(A, &[head]);
    let two = [a.clone(), device(B, &[stranger])];
    for devices in [&[a][..], &two] {
        let opening = choose(devices);
        assert!(opening.undecided.is_empty());
        match opening.choice {
            Choice::MembersMissing(c) => {
                assert_eq!(Devices(devices).commit(c.at).id, 5);
            }
            c => panic!("{c:?}"),
        }
    }
}

/// The same if a device that is behind could be read alone.
#[test]
fn an_older_part_is_not_offered_for_a_newer_commit_without_members() {
    let old = commit(4, 40, 30, &[now(A), now(B), now(C)]);
    let base = Known {
        base_id: 4,
        ..Known::default()
    };
    let head = commit(6, 60, 50, &[now(A), behind(B, base), now(C)]);
    let devices = [device(A, &[head]), device(B, &[old])];
    let mut read = |at: At, _: &[bool]| match at.0 {
        0 => TreeRead::Missing,
        _ => TreeRead::Read(Tree::default()),
    };
    match Devices(&devices).choose(&mut read).choice {
        Choice::MembersMissing(c) => assert_eq!(c.at.0, 0),
        c => panic!("{c:?}"),
    }
}

/// A mirror of three: one member went on alone, the two others together, each part with
/// more than one commit. Everybody is here, so the user has to hear of two parts, and not
/// that members are missing.
#[test]
fn two_parts_of_three_with_several_commits() {
    let base = Known {
        base_id: 70,
        base_parent: 69,
        ..Known::default()
    };
    let ours = [now(A), behind(B, base), behind(C, base)];
    let theirs = [behind(A, base), now(B), now(C)];
    let a = [commit(6, 60, 50, &ours), commit(5, 50, 40, &ours)];
    let b = [commit(72, 7, 8, &theirs), commit(71, 8, 9, &theirs)];
    let devices = [device(A, &a), device(B, &b), device(C, &b)];
    let mut read = |_: At, _: &[bool]| TreeRead::Read(Tree::default());
    let choice = Devices(&devices).choose(&mut read).choice;
    assert!(
        matches!(&choice, Choice::UsedInParts(p) if p.len() == 2),
        "{choice:?}"
    );
}

/// The same after the commit before the base: it was in a place that could not be read
/// when the base was written. A device that has more of its own is still asked about.
#[test]
fn one_commit_more_than_the_one_before_the_base() {
    let b = Known {
        base_id: 90,
        base_parent: 3,
        ..Known::default()
    };
    let head = commit(15, 50, 40, &[now(A), behind(B, b)]);
    let under = |x: Commit| {
        let a = device(A, core::slice::from_ref(&head));
        last_under(15, &[a, device(B, &[x])], &[])
    };
    let both = [now(A), now(B)];
    assert_eq!(under(commit(4, 7, 30, &both)), Role::Behind { now: true });
    // One later, or used without the other one.
    assert_eq!(under(commit(5, 7, 30, &both)), Role::Separate);
    let alone = [behind(A, Known::default()), now(B)];
    assert_eq!(under(commit(4, 7, 30, &alone)), Role::Separate);
}
