// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Reference volumes (COMPATIBILITY 7.1): small volumes that the released versions
//! have made, in `tests/fixtures/<version>`. Every later version reads them, writes to
//! them, checks and repairs them.
//!
//! For each volume there is `NAME.nxref` (see `pack`), `NAME.txt` with a list of what
//! it holds, and sometimes `NAME.stream`, a change that it can still receive. Files of
//! a released version are never changed.

mod change;
mod look;
mod make;
mod numbers;
mod pack;

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use std::path::PathBuf;

use super::crypt_store_tests::{keyfile_spec, recovery_spec};
use super::format::*;
use super::fs::*;
use super::node::Body;
use super::pool::{MemberState, Pool, PoolOptions};
use super::send::ReceiveOptions;
use crate::format::items::extent::GroupRef;
use crate::storage::{BlockDevice, MemoryDisk};
use look::{List, assert_same, but_blocks, contents, to_text};
use make::{ARGON, KEY, passphrase_key};

const NOW: (u64, u32) = (1_900_000_000, 0);

const SALVAGE: RepairOptions = RepairOptions {
    raise_refcounts: false,
    trust_data: false,
    salvage: true,
    drop_tree: None,
};

fn encrypted_ids<D: BlockDevice>(v: &mut Volume<D>) -> Vec<u64> {
    let all = v.list_subvols().unwrap();
    let all = all.iter().filter(|s| s.encrypted && !s.deleting);
    all.map(|s| s.id).collect()
}

/// Unlock all that can be, each with another one of its three keys.
fn unlock<D: BlockDevice>(v: &mut Volume<D>) {
    for id in encrypted_ids(v) {
        for key in [
            recovery_spec(KEY + 1).1,
            passphrase_key(&ARGON),
            keyfile_spec(KEY).1,
        ] {
            v.crypt_unlock(id, &key).unwrap();
            assert!(v.crypt_is_unlocked(id));
            v.crypt_lock(id).unwrap();
        }
        assert!(v.crypt_unlock(id, &keyfile_spec(KEY + 1).1).is_err());
        v.crypt_unlock(id, &keyfile_spec(KEY).1).unwrap();
    }
}

/// `want`: the list. Lost data stays reported until the file is written or deleted.
fn check<D: BlockDevice>(v: &mut Volume<D>, want: &List, ctx: &str) {
    let lossy = want.values().any(|l| l.contains(" at "));
    let r = v.check();
    let lost = |p: &String| lossy && p.contains(": lost data, bytes ");
    let real: Vec<_> = r.problems.iter().filter(|p| !lost(p)).collect();
    assert!(real.is_empty(), "{ctx}: {real:#?}");
}

/// What a volume holds: everything that a user of it can come to.
fn look<D: BlockDevice>(v: &mut Volume<D>) -> List {
    let locked = contents(v);
    unlock(v);
    let open = contents(v);
    assert!(locked.iter().all(|(k, l)| open.get(k) == Some(l)));
    open
}

/// A salvage that was begun is ended.
fn needs_salvage<D: BlockDevice>(v: &mut Volume<D>) -> bool {
    !v.store.new_trees().unwrap().is_empty()
}

/// Do the work that a deletion has left.
fn finish<D: BlockDevice>(v: &mut Volume<D>) {
    while v.reclaim_pending().unwrap() {
        v.reclaim(1000).unwrap();
    }
}

/// The list next to the volume: how it looks once nothing is left to be repaired.
fn list_of<D: BlockDevice>(mut v: Volume<D>) -> List {
    if needs_salvage(&mut v) {
        let log = v.repair(SALVAGE).unwrap();
        assert!(log.refused.is_empty(), "{log:?}");
    }
    finish(&mut v);
    look(&mut v)
}

/// Everything that is done to a volume of one or more devices. `mount`: the volume as
/// it is in the file.
fn use_volume<D: BlockDevice>(
    name: &str,
    want: &List,
    stream: Option<&[u8]>,
    mount: &dyn Fn(bool) -> Volume<D>,
    again: &dyn Fn(D) -> Volume<D>,
) {
    let mut v = mount(true);
    let broken = needs_salvage(&mut v);
    if !broken {
        let got = but_blocks(&look(&mut v));
        assert_same(&got, &but_blocks(want), &format!("{name}, read only"));
        check(&mut v, want, name);
    }
    let mut v = mount(false);
    assert!(!v.is_read_only(), "{name}: {:?}", v.why_read_only());
    if broken {
        v.repair(SALVAGE).unwrap();
    }
    let got = but_blocks(&look(&mut v));
    assert_same(&got, &but_blocks(want), &format!("{name}, mounted"));
    check(&mut v, want, name);
    finish(&mut v);
    assert_same(
        &contents(&mut v),
        want,
        &format!("{name}, nothing left to do"),
    );
    let log = v.repair(RepairOptions::default()).unwrap();
    super::repair_lost_tests::assert_idle(&log, name);
    if let Some(mut s) = stream {
        let id = v.receive(&mut s, &ReceiveOptions::new()).unwrap();
        let all = v.list_subvols().unwrap();
        assert!(all.iter().any(|s| s.id == id && s.read_only));
        v.delete_subvol(id).unwrap();
        assert_same(&contents(&mut v), want, &format!("{name}, received"));
    }
    let changed = change::change(&mut v);
    check(&mut v, want, name);
    let mut v = again(v.unmount().unwrap());
    unlock(&mut v);
    changed.check(&mut v, want, name);
    check(&mut v, want, name);
    change::remove_all(&mut v, name);
    check(&mut v, want, name);
    let mut v = again(v.unmount().unwrap());
    check(&mut v, want, name);
}

fn mount_one(d: &MemoryDisk, read_only: bool) -> Volume<MemoryDisk> {
    Volume::mount(d.clone(), read_only, NOW).unwrap()
}

/// What one device can lose, and repair makes again without any option: labels, a
/// ring, a bitmap, the top of a tree.
fn repair_one(name: &str, d: &MemoryDisk, want: &List) {
    let mut v = mount_one(d, false);
    if needs_salvage(&mut v) {
        v.repair(SALVAGE).unwrap();
    }
    finish(&mut v);
    let mut v = mount_one(&v.unmount().unwrap(), true);
    let total = v.store.dev.total_blocks();
    let mut bitmaps = Vec::new();
    v.store
        .walk(GROUP_TREE, &mut |_, n| {
            if let Body::Leaf(items) = &n.body {
                let g = GroupRef::over(&items[0].1).unwrap();
                bitmaps.extend([g.bitmap_start(), g.bitmap_start() + 1]);
            }
            Ok(())
        })
        .unwrap();
    let top = v.store.root_of(FIRST_SUBVOL).unwrap();
    let top = (top.level > 0).then_some(top.block);
    let d = v.into_dev();
    for (what, blocks) in [
        ("labels", label_blocks(total)[..2].to_vec()),
        ("ring A", (RING_A..RING_A + RING_SLOTS).collect()),
        ("ring B", (total - RING_SLOTS..total).collect()),
        ("a bitmap", bitmaps),
        ("the top of a tree", top.into_iter().collect()),
    ] {
        let ctx = format!("{name} without {what}");
        let mut bad = d.clone();
        if blocks.is_empty() {
            continue;
        }
        for b in blocks {
            bad.write_block(b, &[0; BLOCK]).unwrap();
        }
        let mut v = mount_one(&bad, false);
        for id in encrypted_ids(&mut v) {
            let key = keyfile_spec(KEY).1;
            let unlocked = v.crypt_unlock_check(id, &key).unwrap();
            v.crypt_unlock_for_repair(&unlocked).unwrap();
        }
        let log = v.repair(RepairOptions::default());
        let log = log.unwrap_or_else(|e| panic!("{ctx}: {e:?}: {:#?}", v.check()));
        assert!(log.refused.is_empty(), "{ctx}: {log:?}");
        check(&mut v, want, &ctx);
        let mut v = mount_one(&v.unmount().unwrap(), false);
        assert!(!v.is_read_only(), "{ctx}: {:?}", v.why_read_only());
        assert_same(&look(&mut v), want, &ctx);
        check(&mut v, want, &ctx);
    }
}

fn mount_all(devs: Vec<MemoryDisk>, read_only: bool) -> make::PoolVol {
    let opts = PoolOptions {
        read_only,
        degraded: true,
        ..PoolOptions::default()
    };
    Volume::<Pool<MemoryDisk>>::mount_pool_with(devs, NOW, &MountOptions::default(), &opts).unwrap()
}

/// Without any one of its members, and then with a new one in its place.
fn replace_in_pool(name: &str, devs: &[MemoryDisk], want: &List) {
    let v = mount_all(devs.to_vec(), true);
    let whole = v
        .pool()
        .members
        .iter()
        .all(|m| m.state == MemberState::Online);
    let seats: Vec<_> = v.pool().members.iter().map(|m| (m.seat, m.uuid)).collect();
    if name.contains("single") || !whole {
        return;
    }
    for (i, (seat, uuid)) in seats.into_iter().enumerate() {
        let ctx = format!("{name} without member {seat}");
        let mut some = devs.to_vec();
        some.retain(|d| Volume::device_uuid(d) != Some(uuid));
        assert_eq!(some.len(), devs.len() - 1);
        let mut v = mount_all(some, false);
        assert_same(&look(&mut v), want, &ctx);
        if i > 0 {
            continue;
        }
        let new = MemoryDisk::new(devs[0].total_blocks() as usize);
        v.replace_member(seat, new, [0xee; 16]).unwrap();
        while !v.rebuild(1 << 20).unwrap().done {}
        check(&mut v, want, &ctx);
        let mut v = mount_all(v.unmount().unwrap().into_devices(), false);
        assert!(
            v.pool()
                .members
                .iter()
                .all(|m| m.state == MemberState::Online),
            "{ctx}"
        );
        assert_same(&look(&mut v), want, &ctx);
    }
}

fn use_it(name: &str, devs: &[MemoryDisk], stream: Option<&[u8]>, want: &List) {
    std::println!("{name}");
    if Volume::is_pool_member(&devs[0]) {
        let mount = |read_only| mount_all(devs.to_vec(), read_only);
        let again = |p: Pool<MemoryDisk>| mount_all(p.into_devices(), false);
        use_volume(name, want, stream, &mount, &again);
        replace_in_pool(name, devs, want);
    } else {
        let mount = |read_only| mount_one(&devs[0], read_only);
        let again = |d: MemoryDisk| mount_one(&d, false);
        use_volume(name, want, stream, &mount, &again);
        repair_one(name, &devs[0], want);
    }
}

fn list_of_devs(devs: &[MemoryDisk]) -> List {
    if Volume::is_pool_member(&devs[0]) {
        list_of(mount_all(devs.to_vec(), false))
    } else {
        list_of(mount_one(&devs[0], false))
    }
}

fn dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"))
}

/// The volumes of all released versions. Until version 1 there is none. (The package on
/// crates.io is too small for them: only the repository has them.)
#[test]
fn volumes_of_released_versions_can_be_used() {
    let version = env!("CARGO_PKG_VERSION");
    if !dir().exists() {
        let packaged = concat!(env!("CARGO_MANIFEST_DIR"), "/.cargo_vcs_info.json");
        assert!(
            version.starts_with("0.") || PathBuf::from(packaged).exists(),
            "no volumes, but this is {version}"
        );
        return;
    }
    let mut count = 0;
    for version in std::fs::read_dir(dir()).unwrap() {
        let mut files: Vec<_> = std::fs::read_dir(version.unwrap().path())
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|f| f.extension().is_some_and(|e| e == "nxref"))
            .collect();
        files.sort();
        for f in files {
            let devs = pack::unpack(&std::fs::read(&f).unwrap());
            let text = std::fs::read_to_string(f.with_extension("txt")).unwrap();
            let lines = text.lines().filter(|l| !l.starts_with('#'));
            let pairs = lines.map(|l| l.split_once(" | ").unwrap());
            let want = pairs.map(|(k, v)| (k.into(), v.into())).collect();
            let stream = std::fs::read(f.with_extension("stream")).ok();
            use_it(f.to_str().unwrap(), &devs, stream.as_deref(), &want);
            count += 1;
        }
    }
    std::println!("{count} volumes");
    assert!(count > 0);
}

/// The volumes that this version makes. They go through a file, as those of a release.
#[test]
fn volumes_of_this_version_can_be_used() {
    for m in make::all() {
        let devs = pack::unpack(&pack::pack(&m.devs));
        let want = list_of_devs(&devs);
        use_it(m.name, &devs, m.stream.as_deref(), &want);
    }
}

/// Before a release: `NXFS_REFERENCE_DIR=tests/fixtures/v1.0.0-alpha cargo test
/// --release --lib write_reference_volumes -- --ignored`.
#[test]
#[ignore = "writes the files of a release"]
fn write_reference_volumes() {
    let dir = PathBuf::from(std::env::var("NXFS_REFERENCE_DIR").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    for m in make::all() {
        let to = |end: &str| dir.join(format!("{}.{end}", m.name));
        assert!(
            !to("nxref").exists(),
            "files of a release are never changed"
        );
        std::fs::write(to("nxref"), pack::pack(&m.devs)).unwrap();
        let list = make::about(&m) + &to_text(&list_of_devs(&m.devs));
        std::fs::write(to("txt"), list).unwrap();
        if let Some(s) = &m.stream {
            std::fs::write(to("stream"), s).unwrap();
        }
    }
}

/// A number that a new version adds to the registry needs a volume that has it.
#[test]
fn everything_registered_is_in_a_volume() {
    let mut found = BTreeSet::new();
    for m in make::all() {
        if m.devs.len() > 1 {
            numbers::numbers_in(&mut mount_all(m.devs, true), &mut found);
        } else {
            numbers::numbers_in(&mut mount_one(&m.devs[0], true), &mut found);
        }
    }
    let all = include_str!("../../format/registry.lock").lines();
    let missing: Vec<_> = all
        .filter(|l| !found.iter().any(|f| l.starts_with(f)))
        .collect();
    assert_eq!(missing, [""; 0]);
}
