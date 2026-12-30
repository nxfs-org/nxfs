// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Chunks that are made when they are needed: from the room of larger or more members,
//! and what becomes of them when their transaction or a member fails.

use alloc::rc::Rc;
use alloc::{format, vec, vec::Vec};
use core::cell::RefCell;

use super::format::*;
use super::fs::Volume;
use super::pool::Pool;
use super::pool_test_help::*;
use super::store::{MODE_DATA, MODE_META};
use crate::error::NxfsError;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};

const S: usize = 6400;
const T: (u64, u32) = (3000, 0);

fn sized(sizes: &[usize], profile: u8) -> Volume<Pool<MemoryDisk>> {
    pool_on(sizes.iter().map(|&s| MemoryDisk::new(s)).collect(), profile)
}

fn clean<D: BlockDevice>(v: &mut Volume<D>) {
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
}

fn content(i: usize) -> Vec<u8> {
    (0..40_000usize)
        .map(|x| (x as u8).wrapping_mul(13) ^ (i as u8))
        .collect()
}

/// Write files f<from>.. until the pool is full; returns the next index.
fn fill<D: BlockDevice>(v: &mut Volume<D>, from: usize, max: usize) -> usize {
    let root = v.root().unwrap();
    for i in from..from + max {
        let name = format!("f{i}").into_bytes();
        let f = match v.create(root, &name, 0o644) {
            Ok(f) => f,
            Err(NxfsError::NoSpace) => return i,
            Err(e) => panic!("create {i}: {e:?}"),
        };
        match v.write_at(f, 0, &content(i)) {
            Ok(n) if n == content(i).len() => {}
            Ok(_) | Err(NxfsError::NoSpace) => {
                v.unlink(root, &name).unwrap();
                return i;
            }
            Err(e) => panic!("write {i}: {e:?}"),
        }
    }
    from + max
}

fn verify<D: BlockDevice>(v: &mut Volume<D>, n: usize) {
    let root = v.root().unwrap();
    for i in 0..n {
        let f = v.lookup(root, format!("f{i}").as_bytes()).unwrap();
        let want = content(i);
        let mut b = vec![0u8; want.len()];
        assert_eq!(v.read_at(f, 0, &mut b).unwrap(), want.len());
        assert!(b == want, "f{i}");
    }
}

/// Replace every member, one at a time, by a device of `size` blocks.
fn enlarge(v: &mut Volume<Pool<MemoryDisk>>, size: usize) {
    for m in 0..v.members().len() as u16 {
        v.replace_member(m, MemoryDisk::new(size), [0x40 + m as u8; 16])
            .unwrap();
        rebuild(v);
    }
    assert!(all_online(v));
}

fn add(v: &mut Volume<Pool<MemoryDisk>>, size: usize) -> u16 {
    let uuid = [0x80 + v.members().len() as u8; 16];
    v.add_member(MemoryDisk::new(size), uuid).unwrap()
}

/// Chunks with a stripe on `seat`.
fn on_member(v: &Volume<Pool<MemoryDisk>>, seat: u16) -> usize {
    let on = |c: &&ChunkItem| c.stripes.iter().any(|s| s.0 == seat);
    v.store.dev.chunks.values().filter(on).count()
}

#[test]
fn a_pool_uses_larger_replacements() {
    for (n, profile) in [(2, PROFILE_MIRROR2), (3, PROFILE_RAIDZ1)] {
        let mut v = sized(&vec![S; n], profile);
        clean(&mut v);
        let n0 = fill(&mut v, 0, 5000);
        assert!(n0 > 0);
        let cap0 = v.statfs().0;
        let chunks0 = v.store.dev.chunks.len();
        clean(&mut v);
        // Larger members: the full pool takes new chunks from their space.
        enlarge(&mut v, 2 * S);
        let n1 = fill(&mut v, n0, 5000);
        assert!(n1 > n0 + 200, "{profile}: {n0} -> {n1}");
        assert!(v.statfs().0 > cap0, "{profile}");
        assert!(v.store.dev.chunks.len() > chunks0);
        verify(&mut v, n1);
        clean(&mut v);
        let mut v = mount(closed(v), false);
        verify(&mut v, n1);
        clean(&mut v);
        // Nothing left to grow into: still a clean NoSpace.
        assert!(fill(&mut v, n1, 10) < n1 + 3);
        sound(&mut v, "full");
    }
}

#[test]
fn a_new_chunk_is_dropped_with_its_transaction() {
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    enlarge(&mut v, 2 * S);
    let n = v.store.dev.chunks.len();
    let cap = v.statfs().0;
    // Aborted: unmapped, capacity back.
    v.store.begin().unwrap();
    assert!(v.store.grow(MODE_DATA).unwrap());
    assert_eq!(v.store.dev.chunks.len(), n + 1);
    assert_eq!(v.statfs().0, cap + u64::from(GROUP));
    v.store.abort();
    assert_eq!(v.store.dev.chunks.len(), n);
    assert_eq!(v.statfs().0, cap);
    // Rolled back to a savepoint taken before it: the same.
    v.store.begin().unwrap();
    let sp = v.store.savepoint().unwrap();
    assert!(v.store.grow(MODE_META).unwrap());
    v.store.rollback(sp);
    assert_eq!(v.store.dev.chunks.len(), n);
    v.store.abort();
    // Committed: durable and fsck-clean after a remount.
    v.store.begin().unwrap();
    assert!(v.store.grow(MODE_DATA).unwrap());
    v.store.commit(T).unwrap();
    clean(&mut v);
    let mut v = mount(closed(v), false);
    assert_eq!(v.store.dev.chunks.len(), n + 1);
    assert_eq!(v.statfs().0, cap + u64::from(GROUP));
    sound(&mut v, "one more chunk");
}

#[derive(Clone)]
enum Ev {
    W(usize, u64, alloc::boxed::Box<[u8; BLOCK_SIZE]>),
    F(usize),
}

struct TapDisk {
    id: usize,
    img: MemoryDisk,
    log: Rc<RefCell<Vec<Ev>>>,
}

impl BlockDevice for TapDisk {
    fn read_block(&self, b: u64, buf: &mut [u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.img.read_block(b, buf)
    }
    fn write_block(&mut self, b: u64, buf: &[u8; BLOCK_SIZE]) -> core::result::Result<(), i32> {
        self.log
            .borrow_mut()
            .push(Ev::W(self.id, b, alloc::boxed::Box::new(*buf)));
        self.img.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.img.total_blocks()
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.log.borrow_mut().push(Ev::F(self.id));
        Ok(())
    }
}

#[test]
fn crash_sweep_chunk_creation() {
    // A full pool with larger members: the next write makes a
    // chunk first. Crashed at every event (prefix and flushed-only), each
    // image mounts, keeps the old files, shows the new one whole or not at
    // all, and is fsck-clean.
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    let n = fill(&mut v, 0, 5000);
    enlarge(&mut v, 2 * S);
    let chunks = v.store.dev.chunks.len();
    let base = closed(v);
    let log = Rc::new(RefCell::new(Vec::new()));
    let devs = base.iter().enumerate().map(|(id, d)| TapDisk {
        id,
        img: d.clone(),
        log: log.clone(),
    });
    let mut v = mount(devs.collect(), false);
    let mut n1 = n;
    while v.store.dev.chunks.len() == chunks {
        n1 = fill(&mut v, n1, 1);
        assert!(n1 < n + 10);
    }
    drop(v);
    let log = log.borrow().clone();
    let (mut old, mut new) = (0, 0);
    // (Each of the last events, and some of the others.)
    let near = log.len().saturating_sub(60);
    for k in (0..near).step_by(3).chain(near..=log.len()) {
        for flushed_only in [false, true] {
            let mut imgs = base.clone();
            let last: Vec<Option<usize>> = (0..base.len())
                .map(|m| {
                    log[..k]
                        .iter()
                        .rposition(|e| matches!(e, Ev::F(x) if *x == m))
                })
                .collect();
            for (i, e) in log[..k].iter().enumerate() {
                if let Ev::W(m, b, d) = e
                    && (!flushed_only || last[*m].is_some_and(|f| i < f))
                {
                    imgs[*m].write_block(*b, d).unwrap();
                }
            }
            let mut r = Volume::mount_pool(imgs, false, T)
                .unwrap_or_else(|e| panic!("event {k}/{}: {e:?}", log.len()));
            verify(&mut r, n);
            let root = r.root().unwrap();
            let name = format!("f{}", n1 - 1);
            match r.lookup(root, name.as_bytes()) {
                Ok(f) if r.getattr(f).unwrap().size == content(n).len() as u64 => {
                    verify(&mut r, n1);
                    new += 1;
                }
                _ => old += 1,
            }
            clean(&mut r);
        }
    }
    std::println!(
        "chunk creation crash sweep: {} events, old {old}, new {new}",
        log.len()
    );
    assert!(old > 0 && new > 0);
}

#[test]
fn a_member_too_few_makes_no_data_chunk_of_raidz1() {
    // Two members are not enough for a row with parity and two columns; a
    // mirrored metadata chunk still fits on the present members.
    let v = sized(&[2 * S; 3], PROFILE_RAIDZ1);
    assert!(v.store.dev.plan_chunk(MODE_DATA).is_some());
    let devs = without(&closed(v), 2);
    let v = mount(devs, false);
    assert!(v.store.dev.plan_chunk(MODE_DATA).is_none());
    let c = v.store.dev.plan_chunk(MODE_META).unwrap();
    assert!(c.flags & CHUNK_METADATA != 0 && c.stripes.iter().all(|s| s.0 != 2));
}

#[test]
fn added_members_take_new_chunks() {
    for (first, profile, adds) in [(2, PROFILE_MIRROR2, 2), (3, PROFILE_RAIDZ1, 3)] {
        let mut v = sized(&vec![S; first], profile);
        let n0 = fill(&mut v, 0, 5000);
        let cap0 = v.statfs().0;
        for i in 0..adds {
            assert_eq!(usize::from(add(&mut v, S)), first + i);
        }
        assert_eq!(v.members().len(), first + adds);
        assert!(all_online(&v));
        clean(&mut v);
        let n1 = fill(&mut v, n0, 5000);
        assert!(n1 > n0 + 200, "{profile}: {n0} -> {n1}");
        assert!(v.statfs().0 > cap0);
        for m in first..first + adds {
            assert!(on_member(&v, m as u16) > 0, "{profile}: member {m}");
        }
        verify(&mut v, n1);
        clean(&mut v);
        let mut v = mount(closed(v), false);
        assert_eq!(v.members().len(), first + adds);
        verify(&mut v, n1);
        sound(&mut v, "with the new members");
    }
}

#[test]
fn one_added_member_pairs_with_a_larger_replacement() {
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    let n0 = fill(&mut v, 0, 5000);
    v.replace_member(0, MemoryDisk::new(2 * S), [0x40; 16])
        .unwrap();
    rebuild(&mut v);
    // One member with room cannot hold a mirrored chunk.
    let n0 = fill(&mut v, n0, 10);
    assert_eq!(fill(&mut v, n0, 10), n0);
    add(&mut v, 2 * S);
    let n1 = fill(&mut v, n0, 5000);
    assert!(n1 > n0 + 200, "{n0} -> {n1}");
    assert!(on_member(&v, 2) > 0);
    verify(&mut v, n1);
    clean(&mut v);
}

#[test]
fn add_refusals() {
    // Too small, a member's own device, and an identity that is in use.
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    let refused = |v: &mut Volume<Pool<MemoryDisk>>, d: MemoryDisk, uuid, why| {
        assert_eq!(v.add_member(d, uuid).err(), Some(why));
    };
    refused(&mut v, MemoryDisk::new(1000), [1; 16], NxfsError::Invalid);
    v.sync().unwrap();
    let twin = v.members()[0].dev.as_ref().unwrap().clone();
    refused(&mut v, twin, [1; 16], NxfsError::Invalid);
    let used = v.members()[0].uuid;
    refused(&mut v, MemoryDisk::new(S), used, NxfsError::Invalid);
    assert_eq!(v.members().len(), 2);
    clean(&mut v);
    // Read-only.
    let mut r = mount(closed(v), true);
    refused(&mut r, MemoryDisk::new(S), [1; 16], NxfsError::ReadOnly);
    // Sixteen members at most.
    let mut v = mount(closed(r), false);
    for _ in 2..16 {
        add(&mut v, MIN_TOTAL_BLOCKS as usize);
    }
    refused(&mut v, MemoryDisk::new(S), [1; 16], NxfsError::NoSpace);
    clean(&mut v);
    let mut v = mount(closed(v), false);
    assert_eq!(v.members().len(), 16);
    clean(&mut v);
}

/// A member is added while another one is being rebuilt: both have everything then.
#[test]
fn a_member_is_added_beside_a_rebuild() {
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    let n = fill(&mut v, 0, 100);
    v.replace_member(1, MemoryDisk::new(S), [0x41; 16]).unwrap();
    v.rebuild(50).unwrap();
    assert!(!all_online(&v));
    add(&mut v, S);
    rebuild(&mut v);
    assert!(all_online(&v));
    remove(&mut v, 0).unwrap();
    verify(&mut v, n);
    sound(&mut v, "after it");
}

#[test]
fn remove_a_member_mirror_and_raidz() {
    for (members, profile, gone, tolerate) in [
        (2, PROFILE_MIRROR2, 0, 1),
        (3, PROFILE_MIRROR3, 1, 2),
        (3, PROFILE_RAIDZ1, 2, 1),
        (4, PROFILE_RAIDZ2, 0, 2),
    ] {
        let what = format!("profile {profile}");
        let mut v = sized(&vec![2 * S; members], profile);
        let n = fill(&mut v, 0, 40);
        add(&mut v, 2 * S);
        let n = fill(&mut v, n, 20);
        assert!(on_member(&v, gone) > 0);
        let old = remove(&mut v, gone).unwrap().unwrap();
        // Its labels are wiped.
        let mut b = [0u8; BLOCK_SIZE];
        for at in label_blocks(old.total_blocks()) {
            old.read_block(at, &mut b).unwrap();
            assert!(b.iter().all(|&x| x == 0));
        }
        assert_eq!(on_member(&v, gone), 0);
        assert_eq!(v.members().len(), members);
        assert!(v.members().iter().all(|m| m.seat != gone));
        verify(&mut v, n);
        clean(&mut v);
        // Writes go on after it.
        let n = fill(&mut v, n, 5);
        verify(&mut v, n);
        sound(&mut v, &what);
        // It is not needed, also if others are lost.
        let left = closed(v);
        let mut v = mount(left.clone(), false);
        assert!(all_online(&v), "{what}");
        verify(&mut v, n);
        drop(v);
        for x in 0..left.len() {
            let mut some = without(&left, x);
            if tolerate > 1 {
                some.remove(0);
            }
            verify(&mut mount(some, true), n);
        }
    }
}

#[test]
fn remove_refusals() {
    // Too few members for a chunk's width, and an unknown seat.
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    assert_eq!(remove(&mut v, 0).err(), Some(NxfsError::NoSpace));
    assert_eq!(remove(&mut v, 5).err(), Some(NxfsError::Invalid));
    let mut z = sized(&[S; 3], PROFILE_RAIDZ1);
    fill(&mut z, 0, 1);
    assert_eq!(remove(&mut z, 1).err(), Some(NxfsError::NoSpace));
    assert_eq!(z.being_removed(), []);
    clean(&mut z);
    // Read-only.
    add(&mut v, S);
    let mut r = mount(closed(v), true);
    assert_eq!(remove(&mut r, 0).err(), Some(NxfsError::ReadOnly));
    // No room on the others (every member's space is in chunks): nothing
    // changes.
    let mut w = sized(&[S; 3], PROFILE_MIRROR2);
    let n = fill(&mut w, 0, 5000);
    let chunks: Vec<_> = w.store.dev.chunks.values().cloned().collect();
    assert_eq!(remove(&mut w, 0).err(), Some(NxfsError::NoSpace));
    assert!(all_online(&w));
    assert_eq!(w.being_removed(), []);
    assert!(w.store.dev.chunks.values().eq(&chunks));
    verify(&mut w, n);
    clean(&mut w);
    // Done once (member 2 holds nothing); then its seat is not known any more.
    let mut v = mount(closed(r), false);
    assert_eq!(on_member(&v, 2), 0);
    assert!(remove(&mut v, 2).unwrap().is_some());
    assert_eq!(remove(&mut v, 2).err(), Some(NxfsError::Invalid));
    let r = v.replace_member(2, MemoryDisk::new(S), [1; 16]);
    assert_eq!(r.err(), Some(NxfsError::Invalid));
    // Nor is it given to the next one.
    assert_eq!(add(&mut v, S), 3);
    clean(&mut v);
}

/// A scrub looks at the new place of a stripe that is being moved as far as it is
/// copied, and no further.
#[test]
fn a_scrub_heals_the_new_place_of_a_stripe_that_moves() {
    for (members, profile) in [(2, PROFILE_MIRROR2), (3, PROFILE_RAIDZ1)] {
        let what = format!("profile {profile}");
        let mut v = sized(&vec![S; members], profile);
        let n = fill(&mut v, 0, 60);
        add(&mut v, S);
        // Until a chunk with data is copied in part, with some in front of the cursor and
        // some behind it.
        let (mv, inside, past) = loop {
            assert!(!v.remove_member(0, 100).unwrap().done, "{what}");
            let Some(mv) = v.pool().moves.first().copied() else {
                continue;
            };
            let c = v.store.dev.chunks[&mv.chunk].clone();
            if c.flags & CHUNK_DATA == 0 || c.raidz().is_some() != (profile == PROFILE_RAIDZ1) {
                continue;
            }
            // (Where a block is on the stripe that moves.)
            let from = c.stripes.iter().find(|s| s.0 == mv.from).unwrap().1;
            let place = |v: &Volume<Pool<MemoryDisk>>, b: u64| {
                let m = v.store.dev.seat_index(mv.from).unwrap();
                let at = places(v, b).into_iter().find(|p| p.0 == m)?.1;
                Some(at - from + mv.to_phys)
            };
            let data = v.extent_maps().data_extents;
            let data = data.iter().flat_map(|(&s, &(l, _))| s..s + l);
            let data: Vec<u64> = data
                .filter(|b| (c.logical..c.logical + c.len).contains(b))
                .collect();
            let of = |f: &dyn Fn(u64) -> bool| {
                let mut some = data.iter().filter(|b| f(**b));
                some.find_map(|&b| place(&v, b))
            };
            // (Not in the row of the cursor.)
            let (a, b) = (of(&|b| b + 10 < mv.cursor), of(&|b| b > mv.cursor + 10));
            if let (Some(a), Some(b)) = (a, b) {
                break (mv, a, b);
            }
        };
        let to = v.store.dev.seat_index(mv.to).unwrap();
        let s = v.scrub().unwrap();
        assert_eq!((s.bad, s.healed, s.unrecoverable), (0, 0, 0), "{s:?}");
        let was = [inside, past].map(|at| {
            let mut b = [0u8; BLOCK_SIZE];
            let d = v.store.dev.members[to].dev.as_mut().unwrap();
            d.read_block(at, &mut b).unwrap();
            let mut bad = b;
            bad[77] ^= 0x5a;
            d.write_block(at, &bad).unwrap();
            b
        });
        let s = v.scrub().unwrap();
        assert_eq!(
            (s.bad, s.healed, s.unrecoverable),
            (1, 1, 0),
            "{what} {s:?}"
        );
        let mut now = [0u8; BLOCK_SIZE];
        let d = v.members()[to].dev.as_ref().unwrap();
        d.read_block(inside, &mut now).unwrap();
        assert_eq!(now, was[0], "{what}");
        let s = v.scrub().unwrap();
        assert_eq!((s.bad, s.healed, s.unrecoverable), (0, 0, 0), "{s:?}");
        remove(&mut v, 0).unwrap();
        verify(&mut v, n);
        sound(&mut v, &what);
    }
}

/// The rings hold the slots of another volume, which are good in themselves: nobody
/// mounts that.
#[test]
fn the_slots_of_another_pool_are_not_taken() {
    let mut v = sized(&[S; 2], PROFILE_MIRROR2);
    fill(&mut v, 0, 3);
    let mut devs = closed(v);
    let shape = super::pool::PoolShape::of(PROFILE_MIRROR2, GROUP).unwrap();
    let other = (0..2).map(|_| MemoryDisk::new(S)).collect();
    let mut other = Volume::format_pool(other, &shape, [0x77; 16], [7; 16], MADE, 0).unwrap();
    fill(&mut other, 0, 5);
    let other = closed(other);
    for (d, o) in devs.iter_mut().zip(&other) {
        for b in (0..RING_SLOTS).flat_map(|i| slot_blocks(S as u64, i)) {
            let mut buf = [0u8; BLOCK_SIZE];
            o.read_block(b, &mut buf).unwrap();
            d.write_block(b, &buf).unwrap();
        }
    }
    assert!(Volume::mount_pool(devs.clone(), true, T).is_err());
    assert!(Volume::mount_pool(devs, false, T).is_err());
}

/// `df` counts the chunks a pool can still make: an added member's
/// space shows at once, and what is reported can be written.
#[test]
fn available_space_counts_chunks_not_made_yet() {
    for (members, profile) in [(3, PROFILE_MIRROR2), (4, PROFILE_RAIDZ1)] {
        let ctx = format!("profile {profile}");
        let mut v = sized(&vec![2 * S; members], profile);
        let mut n = 0;
        for round in 0..2 {
            let avail = v.store.data_available();
            let end = fill(&mut v, n, 10_000);
            v.sync().unwrap();
            // Ten blocks of data per file.
            let wrote = (end - n) as u64 * 10;
            let left = v.store.data_available();
            assert!(
                wrote <= avail && wrote * 10 >= avail * 6,
                "{ctx}, round {round}: {wrote} written of {avail}"
            );
            assert!(left * 4 <= avail, "{ctx}: {left} left of {avail}");
            n = end;
            if round == 0 {
                for _ in 0..members {
                    add(&mut v, 2 * S);
                }
                let more = v.store.data_available() - left;
                assert!(more * 10 >= avail * 7, "{ctx}: {more} more after add");
            }
        }
        verify(&mut v, n);
        clean(&mut v);
    }
}
