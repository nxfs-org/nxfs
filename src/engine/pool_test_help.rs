// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Pools for the tests of other modules, made and mounted in one line. The devices of
//! a new pool have the numbers 0, 1, ... in the order of the list, and a volume gives
//! them back in the order of their numbers.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::format::*;
use super::fs::*;
use super::pool::{MemberState, Pool, PoolOptions, PoolShape};
use super::store::{EXT_META, ExtentItem};
use super::tests::{HKEY, UUID};
use crate::error::NxfsError;
use crate::format::node::is_the_copy;
use crate::format::slot::SlotRef;
use crate::storage::{BlockDevice, MemoryDisk, crc32c};

/// The smallest groups that a pool can have, and members with room for some of them.
pub(super) const GROUP: u32 = 2048;
pub(super) const SIZE: usize = 8192;

pub(super) const MADE: (u64, u32) = (1000, 0);
pub(super) const MOUNTED: (u64, u32) = (2000, 0);

pub(super) const DEGRADED: PoolOptions = PoolOptions {
    read_only: false,
    degraded: true,
    part: None,
};

/// A new pool on `devs` with the usual shape for `profile`.
pub(super) fn pool_on<D: BlockDevice>(devs: Vec<D>, profile: u8) -> Volume<Pool<D>> {
    pool_with(devs, profile, 0)
}

pub(super) fn pool_with<D: BlockDevice>(
    devs: Vec<D>,
    profile: u8,
    options: u64,
) -> Volume<Pool<D>> {
    let shape = PoolShape::of(profile, GROUP).unwrap();
    Volume::format_pool(devs, &shape, UUID, HKEY, MADE, options).unwrap()
}

pub(super) fn disks(n: usize) -> Vec<MemoryDisk> {
    (0..n).map(|_| MemoryDisk::new(SIZE)).collect()
}

pub(super) fn new_pool(n: usize, profile: u8) -> Volume<Pool<MemoryDisk>> {
    pool_on(disks(n), profile)
}

pub(super) fn mount<D: BlockDevice>(devs: Vec<D>, read_only: bool) -> Volume<Pool<D>> {
    Volume::mount_pool(devs, read_only, MOUNTED).unwrap()
}

/// It is written also where a member is missing.
pub(super) fn mount_degraded<D: BlockDevice>(devs: Vec<D>) -> Volume<Pool<D>> {
    Volume::mount_pool_with(devs, MOUNTED, &MountOptions::default(), &DEGRADED).unwrap()
}

/// Mounted so that it can be written: with `degraded` if it is read-only without that,
/// because no chunk for metadata has all its members (`POOLS.md` 5.2).
pub(super) fn writable<D: BlockDevice + Clone>(devs: Vec<D>) -> Volume<Pool<D>> {
    let v = mount(devs.clone(), false);
    let v = if v.is_read_only() {
        mount_degraded(devs)
    } else {
        v
    };
    assert!(!v.is_read_only());
    v
}

/// All of `devs` but number `away`.
pub(super) fn without<D: Clone>(devs: &[D], away: usize) -> Vec<D> {
    let mut devs = devs.to_vec();
    devs.remove(away);
    devs
}

/// The devices of a volume that is closed properly.
pub(super) fn closed<D: BlockDevice>(v: Volume<Pool<D>>) -> Vec<D> {
    v.unmount().unwrap().into_devices()
}

pub(super) fn states<D: BlockDevice>(v: &Volume<Pool<D>>) -> Vec<MemberState> {
    v.members().iter().map(|m| m.state).collect()
}

pub(super) fn all_online<D: BlockDevice>(v: &Volume<Pool<D>>) -> bool {
    v.members().iter().all(|m| m.is_online())
}

/// Rebuild to the end, a few blocks in each call.
pub(super) fn rebuild<D: BlockDevice>(v: &mut Volume<Pool<D>>) -> RebuildProgress {
    let mut all = RebuildProgress::default();
    for _ in 0..100_000 {
        let r = v.rebuild(100).unwrap();
        all.copied += r.copied;
        if r.done {
            return RebuildProgress {
                copied: all.copied,
                ..r
            };
        }
    }
    panic!("the rebuild does not end");
}

/// Remove the member on `seat` to the end, a few blocks in each call.
pub(super) fn remove<D: BlockDevice>(
    v: &mut Volume<Pool<D>>,
    seat: u16,
) -> core::result::Result<Option<D>, NxfsError> {
    for _ in 0..100_000 {
        let r = v.remove_member(seat, 100)?;
        if r.done {
            return Ok(r.device);
        }
    }
    panic!("the removal does not end");
}

/// A device that has only the labels of `disk`: it belongs to the pool, but has lost
/// everything else, and is rebuilt from the start.
pub(super) fn emptied(disk: &MemoryDisk) -> MemoryDisk {
    let mut new = MemoryDisk::new(disk.total_blocks() as usize);
    let mut buf = [0; BLOCK];
    for b in label_blocks(disk.total_blocks()) {
        disk.read_block(b, &mut buf).unwrap();
        new.write_block(b, &buf).unwrap();
    }
    new
}

/// The generation of the newest slot in the first ring of `disk`.
pub(super) fn newest<D: BlockDevice>(disk: &D) -> u64 {
    let mut buf = [0; BLOCK];
    let slots = (0..RING_SLOTS).filter_map(|i| {
        disk.read_block(slot_blocks(disk.total_blocks(), i)[0], &mut buf)
            .ok()?;
        Some(SlotRef::over(&buf[..]).ok()?.generation())
    });
    slots.max().unwrap()
}

/// Where block `b` itself is: the copies of a mirror, or the one place in a row of
/// RAID-Z. (Member and block.)
pub(super) fn places<D: BlockDevice>(v: &Volume<Pool<D>>, b: u64) -> Vec<(usize, u64)> {
    let at = v.store.dev.holders(b);
    match v.store.dev.rz_pos(b) {
        Some(z) => alloc::vec![at[z.p + z.col]],
        None => at,
    }
}

/// Where the parity `k` of the row of `b` is.
pub(super) fn parity_place<D: BlockDevice>(v: &Volume<Pool<D>>, b: u64, k: usize) -> (usize, u64) {
    assert!(k < v.store.dev.rz_pos(b).unwrap().p);
    v.store.dev.holders(b)[k]
}

/// Everything in use that is wrong on a current member, read from the devices: copies
/// that their CRC does not prove, and parity that does not fit its row.
pub(super) fn bad_copies<D: BlockDevice>(v: &mut Volume<Pool<D>>) -> Vec<String> {
    let mut nodes: BTreeMap<u64, u32> = BTreeMap::new();
    let mut data = BTreeMap::new();
    let own = v.store.volume_nodes().unwrap();
    assert!(own.complete);
    nodes.extend(own.nodes.iter().map(|n| (n.block, n.crc)));
    data.extend(v.store.valid_bitmaps(0, u64::MAX).unwrap());
    for (k, item) in v
        .store
        .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
        .unwrap()
    {
        if k.ty != T_EXTENT {
            continue;
        }
        let e = ExtentItem::decode(&k, &item).unwrap();
        if e.flags & EXT_META != 0 {
            nodes.insert(k.objectid, e.crc);
            continue;
        }
        for b in k.objectid..k.objectid + k.offset {
            data.extend(v.csum_get(b).unwrap().map(|crc| (b, crc)));
        }
    }
    let read = |m: usize, at: u64| {
        let mut buf = [0; BLOCK];
        let dev = v.members()[m].dev.as_ref()?;
        dev.read_block(at, &mut buf).ok().map(|()| buf)
    };
    let online = |m: usize| v.members()[m].is_online();
    let mut bad = Vec::new();
    let mut rows = BTreeMap::new();
    let all = nodes.iter().map(|(b, c)| (*b, *c, true));
    for (b, crc, node) in all.chain(data.iter().map(|(b, c)| (*b, *c, false))) {
        if let Some(z) = v.store.dev.rz_pos(b) {
            rows.insert((z.chunk, z.row), (b, z));
        }
        for (m, at) in places(v, b).into_iter().filter(|p| online(p.0)) {
            let good = read(m, at).is_some_and(|d| match node {
                true => is_the_copy(
                    &d,
                    &TreePtr {
                        crc,
                        ..TreePtr::NONE
                    },
                ),
                false => crc32c(&d) == crc,
            });
            if !good {
                bad.push(format!("block {b} on member {m} (block {at})"));
            }
        }
    }
    for (b, z) in rows.into_values() {
        let row = v.store.dev.holders(b);
        if !row.iter().all(|p| online(p.0)) {
            continue;
        }
        let have: Option<Vec<_>> = row.iter().map(|p| read(p.0, p.1)).collect();
        let Some(have) = have else {
            bad.push(format!("a place in the row of block {b} cannot be read"));
            continue;
        };
        for k in 0..z.p {
            if have[k] != Pool::<D>::rz_parity(&have[z.p..], k) {
                bad.push(format!(
                    "parity {k} of the row of block {b} on {:?}",
                    row[k]
                ));
            }
        }
    }
    bad
}

/// All of it is right, for `check`, for a scrub and on the devices.
pub(super) fn sound<D: BlockDevice>(v: &mut Volume<Pool<D>>, what: &str) {
    let r = v.check();
    assert!(r.ok(), "{what}: {:#?}", r.problems);
    let bad = bad_copies(v);
    assert!(bad.is_empty(), "{what}: {bad:#?}");
    let r = v.scrub().unwrap();
    assert_eq!((r.bad, r.unrecoverable), (0, 0), "{what}: {r:?}");
}
