// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Pools: nothing is copied without the proof that there is for it, and a rebuild that
//! cannot begin leaves nothing that a later mount does not know.

use alloc::format;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::Cell;

use super::format::*;
use super::node::Body;
use super::pool::MemberState;
use super::pool_test_help::*;
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

/// A node of the root tree above leaves without a good copy: what is below it has a proof
/// that nobody can read. Scrub, rebuild and remove say so and copy nothing.
#[test]
fn nothing_is_copied_below_a_lost_node_of_a_volume_tree() {
    const LATER_TYPE: u8 = 200;
    let mut v = new_pool(3, PROFILE_MIRROR2);
    v.store.begin().unwrap();
    for i in 0..600 {
        let k = Key::new(1 << 50, LATER_TYPE, i);
        v.store.insert(ROOT_TREE, k, &[i as u8; 900]).unwrap();
    }
    v.store.commit(MADE).unwrap();
    // (From the last key to the first: this node has only such items below it.)
    let (mut inner, mut leaf, mut high) = (None, None, false);
    let walked = v.store.walk(ROOT_TREE, &mut |b, n| {
        match &n.body {
            Body::Leaf(_) => leaf = leaf.or(Some(b)),
            _ if n.level == 1 => inner = inner.or(Some(b)),
            _ => high = true,
        }
        Ok(())
    });
    walked.unwrap();
    assert!(high);
    let (inner, leaf) = (places(&v, inner.unwrap()), places(&v, leaf.unwrap()));

    let mut devs = closed(v);
    for (m, at) in inner {
        devs[m].write_block(at, &[0x11; BLOCK_SIZE]).unwrap();
    }
    // One copy of the leaf is wrong, too.
    let (bad, at) = leaf[0];
    devs[bad].write_block(at, &[0x22; BLOCK_SIZE]).unwrap();
    let (other, good_at) = leaf[1];
    let copy = |d: &MemoryDisk| {
        let mut b = [0; BLOCK_SIZE];
        d.read_block(good_at, &mut b).unwrap();
        b
    };
    let good = copy(&devs[other]);

    let mut v = mount(devs.clone(), false);
    assert!(!v.is_read_only());
    assert_eq!(v.scrub().err(), Some(NxfsError::Corrupted));
    let r = remove(&mut v, bad as u16);
    assert_eq!(r.err(), Some(NxfsError::Corrupted));
    let devs = closed(v);
    assert!(copy(&devs[other]) == good);

    // The member with the good copy was away for a commit.
    let mut v = mount_degraded(without(&devs, other));
    let root = v.root().unwrap();
    v.create(root, b"new", 0o644).unwrap();
    let mut all = closed(v);
    all.insert(other, devs[other].clone());
    let mut v = mount(all, false);
    assert_eq!(states(&v)[other], MemberState::Rebuilding);
    let r = (0..10_000).find_map(|_| match v.rebuild(100) {
        Ok(p) => p.done.then_some(Ok(())),
        Err(e) => Some(Err(e)),
    });
    assert_eq!(r, Some(Err(NxfsError::Corrupted)));
    let devs = closed(v);
    assert!(copy(&devs[other]) == good);
}

/// Takes no write any more after the first copy of a slot, once it is told to.
#[derive(Clone)]
struct Stops {
    disk: MemoryDisk,
    ready: Rc<Cell<bool>>,
    stopped: Rc<Cell<bool>>,
}

impl BlockDevice for Stops {
    fn read_block(&self, block: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.disk.read_block(block, buf)
    }

    fn write_block(&mut self, block: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        if self.stopped.get() {
            return Err(-5);
        }
        let total = self.disk.total_blocks();
        let slot = (0..RING_SLOTS).any(|i| slot_blocks(total, i).contains(&block));
        if self.ready.get() && slot && buf.iter().any(|b| *b != 0) {
            self.stopped.set(true);
        }
        self.disk.write_block(block, buf)
    }

    fn total_blocks(&self) -> u64 {
        self.disk.total_blocks()
    }
}

/// A member fails while it gets its first slot: it has that one as its newest, and nothing
/// else. Every later mount knows that it has nothing of its own.
#[test]
fn a_member_that_failed_at_its_first_slot_is_known_later() {
    let disks = disks(2).into_iter().map(|disk| Stops {
        disk,
        ready: Rc::default(),
        stopped: Rc::default(),
    });
    let mut n = 0;
    let mut change = |v: &mut super::fs::Volume<super::pool::Pool<Stops>>| {
        let root = v.root().unwrap();
        v.create(root, format!("f{n}").as_bytes(), 0o644).unwrap();
        v.sync().unwrap();
        n += 1;
    };
    let mut v = pool_on(disks.collect(), PROFILE_MIRROR2);
    change(&mut v);
    let mut devs = closed(v);
    let away = devs.pop().unwrap();
    let mut v = mount_degraded(devs);
    change(&mut v);
    let mut devs: Vec<Stops> = closed(v);

    away.ready.set(true);
    devs.push(away);
    let mut v = mount_degraded(devs.clone());
    assert!(devs[1].stopped.get());
    assert_eq!(states(&v)[1], MemberState::Missing);
    // (Until no slot in the ring is from before.)
    for _ in 0..2 * RING_SLOTS {
        change(&mut v);
    }
    let mut left = closed(v);
    let mut back = left.pop().unwrap();
    back.ready = Rc::default();
    back.stopped = Rc::default();
    left.push(back);
    let mut v = mount(left, false);
    rebuild(&mut v);
    assert!(all_online(&v));
    assert_eq!(bad_copies(&mut v), Vec::<alloc::string::String>::new());
}
