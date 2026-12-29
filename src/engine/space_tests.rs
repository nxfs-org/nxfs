// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A full volume (docs/v1/SPACE.md 5 and 9): everything on it can be deleted, a
//! call without room changes nothing, and an extent can go in pieces.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crash_tests::CrashDisk;
use super::crypt_store_tests::{create_enc_root, vol_features};
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::pool::{Pool, PoolShape};
use super::store::TEST_NO_SPACE_IN;
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

const B: u64 = BLOCK as u64;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 2048,
};

fn check<D: BlockDevice>(v: &mut Volume<D>, what: &str) {
    let r = v.check();
    assert!(r.ok(), "{what}: {:#?}", r.problems);
}

fn raidz(blocks: usize) -> Volume<Pool<MemoryDisk>> {
    let disks = (0..3).map(|_| MemoryDisk::new(blocks)).collect();
    let shape = PoolShape::of(PROFILE_RAIDZ1, 2048).unwrap();
    Volume::format_pool(disks, &shape, UUID, HKEY, (1, 0), 0).unwrap()
}

/// `true` if there was room.
pub(super) fn fits(what: &str, r: Result<()>) -> bool {
    match r {
        Ok(()) => true,
        Err(NxfsError::NoSpace) => false,
        Err(e) => panic!("{what}: {e:?}"),
    }
}

/// Use what work that gives space back may use, with writes to `f` behind its end
/// and then with new files; their names.
pub(super) fn down_to_the_floor<D: BlockDevice>(v: &mut Volume<D>, f: InodeRef) -> Vec<String> {
    let root = v.root().unwrap();
    // (No estimate: only what has to stay after it counts.)
    let any = Cost::NONE.guessed();
    let mut at = v.getattr(f).unwrap().size.next_multiple_of(B) + B;
    while fits(
        "write",
        v.grouped(Class::Giving, any, |v| {
            v.write_at(f, at, &[5; BLOCK]).map(|_| ())
        }),
    ) {
        at += 2 * B;
    }
    let mut names = Vec::new();
    loop {
        let name = format!("last{}", names.len());
        let r = v.grouped(Class::Giving, any, |v| {
            v.create(root, name.as_bytes(), 0o644).map(|_| ())
        });
        if !fits("create", r) {
            return names;
        }
        names.push(name);
    }
}

#[derive(Clone, Copy, Debug)]
struct Fill {
    snapshots: usize,
    /// Only names and attributes, no data.
    small: bool,
    seed: u64,
}

/// Fill the volume with files of all kinds, use all that may be used, and then
/// delete everything in a random order. Without a snapshot no deletion ever fails,
/// and a snapshot can always be deleted.
fn fill_and_empty<D: BlockDevice>(v: &mut Volume<D>, run: Fill) {
    let what = format!("{run:?}");
    let mut rng = Rng(run.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    if run.seed % 2 == 1 {
        v.set_durability(BATCHED).unwrap();
    }
    let root = v.root().unwrap();
    let used = |v: &Volume<D>| v.statfs().1;
    v.sync().unwrap();
    let (total, base, _) = v.statfs();
    let mut files: Vec<(String, InodeRef)> = Vec::new();
    let mut snaps: Vec<u64> = Vec::new();
    let mut refused = 0;
    let mut step = 0;
    while refused < 12 {
        step += 1;
        let make = files.len() < 6 || run.small || rng.below(12) == 0;
        let r = if make {
            let name = format!("f{step}");
            v.create(root, name.as_bytes(), 0o644)
                .map(|f| files.push((name, f)))
                .and_then(|()| {
                    let f = files[files.len() - 1].1;
                    match rng.below(4) {
                        0 => v.set_xattr(f, b"user.long", &[7; 20_000], 0),
                        1 => v.fallocate(f, 0, 8 * B, 48 * B),
                        _ => v.set_xattr(f, b"user.short", &[7; 900], 0),
                    }
                })
        } else {
            let f = files[rng.below(files.len() as u64) as usize].1;
            let at = rng.below(200) * B;
            match rng.below(10) {
                0 => v.fallocate(f, PUNCH, at, rng.below(9) * B + B),
                1 => v.write_at(f, at, &[8; 40 * BLOCK]).map(|_| ()),
                _ => v.write_at(f, at, &[9; BLOCK]).map(|_| ()),
            }
        };
        refused += u64::from(!fits(&what, r));
        let part = (used(v) - base) * (run.snapshots as u64 + 1) / (total - base);
        if snaps.len() < run.snapshots && part > snaps.len() as u64 {
            let name = format!("s{}", snaps.len());
            match v.snapshot(name.as_bytes(), rng.below(2) == 0) {
                Ok(id) => snaps.push(id),
                Err(e) => assert_eq!(e, NxfsError::NoSpace, "{what}"),
            }
        }
    }
    // Some are deleted and still open.
    let mut open = Vec::new();
    for _ in 0..files.len() / 4 {
        let (name, f) = files[0].clone();
        v.open(f).unwrap();
        if !fits(&what, v.unlink(root, name.as_bytes())) {
            v.release(f).unwrap();
            break;
        }
        files.remove(0);
        open.push(f);
    }
    let f = files[0].1;
    let last = down_to_the_floor(v, f);
    v.sync().unwrap();
    check(v, &what);
    for f in open {
        v.release(f).unwrap();
    }
    let mut names: Vec<String> = files.into_iter().map(|(n, _)| n).chain(last).collect();
    let mut waiting = Vec::new();
    while !names.is_empty() || !snaps.is_empty() {
        // (Changes that insert nothing do not use up what the deletions need.)
        if !names.is_empty() && rng.below(3) == 0 {
            let name = &names[rng.below(names.len() as u64) as usize];
            let f = v.lookup(root, name.as_bytes()).unwrap();
            let mode = Some(rng.below(0o1000) as u32);
            let r = v.setattr(f, mode, None, None, None, None);
            let done = fits(&what, r.map(|_| ()));
            assert!(done || !snaps.is_empty(), "{what}: chmod of {name}");
            if let Ok(old) = v.get_xattr(f, b"user.short") {
                let done = fits(&what, v.set_xattr(f, b"user.short", &old, 0));
                assert!(done || !snaps.is_empty(), "{what}: value of {name}");
            }
        }
        let n = rng.below((names.len() + snaps.len() * 8) as u64) as usize;
        if n < names.len() {
            let name = names.swap_remove(n);
            if !fits(&what, v.unlink(root, name.as_bytes())) {
                assert!(!snaps.is_empty(), "{what}: {name} stays");
                waiting.push(name);
            }
        } else {
            let id = snaps.swap_remove((n - names.len()) / 8);
            v.delete_subvol(id)
                .unwrap_or_else(|e| panic!("{what}: snapshot: {e:?}"));
            v.sync().unwrap_or_else(|e| panic!("{what}: {e:?}"));
            names.append(&mut waiting);
        }
    }
    assert!(waiting.is_empty(), "{what}");
    v.sync().unwrap();
    check(v, &what);
    let now = used(v);
    assert!(now < base + 40, "{what}: {now} blocks used, {base} before");
    // And it can be used again.
    v.create(root, b"new", 0o644).unwrap();
}

#[test]
fn a_full_volume_can_be_emptied_in_every_order() {
    for seed in 0..6 {
        for snapshots in [0, 1, 4] {
            let run = Fill {
                snapshots,
                small: false,
                seed,
            };
            fill_and_empty(&mut vol(4096, 512), run);
        }
    }
    let run = Fill {
        snapshots: 20,
        small: false,
        seed: 7,
    };
    fill_and_empty(&mut vol(8192, 1024), run);
}

#[test]
fn a_volume_full_of_names_can_be_emptied() {
    for (seed, snapshots) in [(1, 0), (2, 0), (3, 2)] {
        let run = Fill {
            snapshots,
            small: true,
            seed,
        };
        fill_and_empty(&mut vol(2048, 512), run);
    }
}

#[test]
fn a_full_encrypted_subvolume_can_be_emptied() {
    for seed in 0..4 {
        let mut v = vol_features(4096, 512, WITH_INLINE);
        let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        let run = Fill {
            snapshots: 0,
            small: false,
            seed,
        };
        fill_and_empty(&mut v, run);
    }
}

/// In RAID-Z, data and metadata have space of their own: one can be full while the
/// other is empty.
#[test]
fn a_raidz_pool_that_is_full_of_one_kind_can_be_emptied() {
    for (seed, small, snapshots) in [(1, true, 0), (2, true, 2), (3, false, 0), (4, false, 2)] {
        let run = Fill {
            snapshots,
            small,
            seed,
        };
        fill_and_empty(&mut raidz(6000), run);
    }
}

/// The mark of a deleted file is an insertion. Without room for that the field of
/// the subvolume is used, and what stood there is finished first.
#[test]
fn the_last_deletions_use_the_field_for_their_mark() {
    let mut v = vol(4096, 512);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut at = 0;
    while fits("write", v.write_at(f, at, &[1; BLOCK]).map(|_| ())) {
        at += 2 * B;
    }
    let names = down_to_the_floor(&mut v, f);
    assert!(names.len() > 2, "{names:?}");
    v.reclaim_on_request = true;
    let sv = v.store.selected();
    let mut before = 0;
    for name in &names[..3] {
        let ino = v.lookup(root, name.as_bytes()).unwrap().ino;
        v.unlink(root, name.as_bytes()).unwrap();
        let now = v.store.pending_ino(sv).unwrap();
        if now != ino {
            break; // there is room for an item by now
        }
        // The one before is gone.
        assert!(before == 0 || v.store.marks(sv) == [ino]);
        before = ino;
    }
    assert!(before != 0, "the field was never used");
    v.reclaim_on_request = false;
    v.truncate(f, 0).unwrap();
    v.sync().unwrap();
    assert_eq!(v.store.pending_ino(sv), Ok(0));
    clean(&mut v);
}

/// Files with long extents, some of them with a hole or with a part that nothing
/// maps any more.
fn long_extents<D: BlockDevice>(v: &mut Volume<D>) -> Vec<InodeRef> {
    let root = v.root().unwrap();
    let mut files = Vec::new();
    for i in 0..4u8 {
        let f = v.create(root, &[b'a' + i], 0o644).unwrap();
        assert_eq!(
            v.write_at(f, 0, &vec![i + 1; 1000 * BLOCK]),
            Ok(1000 * BLOCK)
        );
        files.push(f);
    }
    v.fallocate(files[1], PUNCH, 300 * B, 400 * B).unwrap();
    v.fallocate(files[2], 0, 1000 * B, 700 * B).unwrap();
    match v.clone_range(files[3], 100 * B, files[2], 3000 * B, 600 * B) {
        // (An encrypted subvolume has no clones.)
        Err(NxfsError::NotSupported) => v.fallocate(files[2], 0, 3000 * B, 600 * B).unwrap(),
        r => assert_eq!(r, Ok(600 * B)),
    }
    v.sync().unwrap();
    files
}

fn free_in_pieces<D: BlockDevice>(v: &mut Volume<D>, what: &str, with_snapshot: bool) {
    TEST_PIECES.with(|n| n.set(0));
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let files = long_extents(v);
    let snap = with_snapshot.then(|| v.snapshot(b"snap", true).unwrap());
    TEST_ONLY_PIECES.with(|c| c.set(true));
    v.reclaim_on_request = true;
    v.truncate(files[0], 437 * B).unwrap();
    v.truncate(files[2], 3300 * B).unwrap();
    for name in [b"b", b"d"] {
        v.unlink(root, name).unwrap();
    }
    // One commit after the other.
    let mut steps = 0;
    while v.reclaim_pending().unwrap() {
        v.reclaim(1).unwrap();
        check(v, what);
        steps += 1;
        assert!(steps < 200, "{what}");
    }
    let mut have = vec![0; 437 * BLOCK];
    assert_eq!(v.read_at(files[0], 0, &mut have), Ok(have.len()), "{what}");
    assert!(have.iter().all(|&b| b == 1), "{what}");
    v.reclaim_on_request = false;
    for name in [b"a", b"c"] {
        v.unlink(root, name).unwrap();
    }
    let pieces = || TEST_PIECES.with(core::cell::Cell::get);
    if let Some(id) = snap {
        // The snapshot has all of it, and nothing was freed under it.
        check(v, what);
        let sv = v.store.selected();
        v.select_subvol(id).unwrap();
        for (i, name) in [b"a", b"b", b"c", b"d"].into_iter().enumerate() {
            let dir = v.root().unwrap();
            let f = v.lookup(dir, name).unwrap();
            let mut have = vec![0; 300 * BLOCK];
            assert_eq!(v.read_at(f, 0, &mut have), Ok(have.len()), "{what}");
            assert!(have.iter().all(|&b| b == i as u8 + 1), "{what}");
        }
        v.select_subvol(sv).unwrap();
        v.delete_subvol(id).unwrap();
    } else {
        assert!(pieces() >= 10, "{what}: {} pieces", pieces());
    }
    TEST_ONLY_PIECES.with(|c| c.set(false));
    v.sync().unwrap();
    check(v, what);
    let now = v.statfs().1;
    assert!(now < base + 20, "{what}: {now} blocks used, {base} before");
}

#[test]
fn extents_are_freed_in_pieces() {
    for snapshot in [false, true] {
        free_in_pieces(&mut vol(16_384, 4096), "single", snapshot);
        free_in_pieces(&mut raidz(16_384), "raidz", snapshot);
    }
    let mut v = vol_features(16_384, 4096, WITH_INLINE);
    let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    free_in_pieces(&mut v, "encrypted", false);
}

/// A long extent of an encrypted file has many items with tags. On a full volume
/// there is no room to remove all of them in one commit.
#[test]
fn a_long_encrypted_extent_goes_in_pieces_on_a_full_volume() {
    let mut v = vol_features(5500, 8192, WITH_INLINE);
    let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
    v.crypt_unlock(enc, &key).unwrap();
    v.select_subvol(enc).unwrap();
    let root = v.root().unwrap();
    let long = v.create(root, b"long", 0o644).unwrap();
    let len = 4000 * BLOCK;
    assert_eq!(v.write_at(long, 0, &vec![1; len]), Ok(len));
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut to = 0;
    while fits("write", v.write_at(f, to, &[1; BLOCK]).map(|_| ())) {
        to += 2 * B;
    }
    let names = down_to_the_floor(&mut v, f);
    // Deletions can bring it down to what one step takes.
    let free = |v: &Volume<MemoryDisk>| v.statfs().0 - v.statfs().1;
    while free(&v) > v.store.test_floor(Class::Freeing) + 1 {
        v.grouped(Class::Freeing, Cost::NONE.guessed(), |v| {
            v.write_at(f, to, &[1; BLOCK]).map(|_| ())
        })
        .unwrap();
        to += 2 * B;
    }
    TEST_PIECES.with(|n| n.set(0));
    v.unlink(root, b"long").unwrap();
    v.sync().unwrap();
    assert_eq!(v.deferred_reclaim_errors, 0);
    assert!(TEST_PIECES.with(core::cell::Cell::get) > 0);
    clean(&mut v);
    v.unlink(root, b"f").unwrap();
    for name in names {
        v.unlink(root, name.as_bytes()).unwrap();
    }
    v.sync().unwrap();
    clean(&mut v);
}

/// Bring the free space down to what one step of a deletion takes.
fn down_to_one_step(v: &mut Volume<MemoryDisk>, f: InodeRef, to: &mut u64) {
    while v.store.test_room() > v.store.test_floor(Class::Freeing) + 1 {
        v.grouped(Class::Freeing, Cost::NONE.guessed(), |v| {
            v.write_at(f, *to, &[1; BLOCK]).map(|_| ())
        })
        .unwrap();
        *to += 2 * B;
    }
}

/// An encrypted subvolume is deleted by its extent items, which are between those of
/// others. On a volume with room for one step only, a commit takes as many as fit.
#[test]
fn a_locked_subvolume_is_deleted_on_a_full_volume() {
    let mut v = vol_features(40_000, 8192, WITH_INLINE);
    let plain = v.store.selected();
    let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
    v.crypt_unlock(enc, &key).unwrap();
    let mut to = 0;
    let mut files = Vec::new();
    for sv in [plain, enc] {
        v.select_subvol(sv).unwrap();
        let root = v.root().unwrap();
        files.push(v.create(root, b"f", 0o644).unwrap());
    }
    // Some extents of each in turn.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 500,
    })
    .unwrap();
    for i in 0..400 {
        let own = [plain, enc][i % 2];
        v.select_subvol(own).unwrap();
        for _ in 0..40 {
            v.write_at(files[i % 2], to, &[1; BLOCK]).unwrap();
            to += 2 * B;
        }
    }
    v.set_durability(Durability::PerCall).unwrap();
    v.select_subvol(plain).unwrap();
    v.crypt_lock(enc).unwrap();
    while fits("write", v.write_at(files[0], to, &[1; BLOCK]).map(|_| ())) {
        to += 2 * B;
    }
    down_to_the_floor(&mut v, files[0]);
    down_to_one_step(&mut v, files[0], &mut to);
    v.reclaim_on_request = true;
    // (In a larger volume 64 of them are too much; here it takes more.)
    v.reclaim_items_per_txn = 5000;
    v.delete_subvol(enc).unwrap();
    v.reclaim(u64::MAX).unwrap();
    assert_eq!(v.deferred_reclaim_errors, 0);
    assert!(!v.reclaim_pending().unwrap());
    assert_eq!(v.list_subvols().unwrap().len(), 1);
    clean(&mut v);
}

/// What a file has where it is cut, and behind that.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Hole,
    Preallocated,
    Written,
    Compressed,
}

const LEN: u64 = 24;

/// A file of `LEN` blocks and its content. `many`: no two blocks are in one mapping,
/// as far as possible.
fn cut_file<D: BlockDevice>(v: &mut Volume<D>, part: Part, many: bool) -> (InodeRef, Vec<u8>) {
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut want = vec![0; LEN as usize * BLOCK];
    v.set_compression(f, part == Part::Compressed).unwrap();
    match part {
        Part::Hole => {}
        Part::Preallocated if many => {
            for b in 0..LEN {
                v.fallocate(f, 0, b * B, B).unwrap();
                let g = v.create(root, format!("g{b}").as_bytes(), 0o644).unwrap();
                v.write_at(g, 0, &[1; BLOCK]).unwrap();
            }
        }
        Part::Preallocated => v.fallocate(f, 0, 0, LEN * B).unwrap(),
        _ => {
            let len = if many { 2 } else { LEN };
            for at in (0..LEN).step_by(len as usize) {
                let data = &mut want[(at * B) as usize..((at + len) * B) as usize];
                for (i, b) in data.iter_mut().enumerate() {
                    *b = (i / 64) as u8 | 1;
                }
                v.write_at(f, at * B, data).unwrap();
                let g = v.create(root, format!("g{at}").as_bytes(), 0o644).unwrap();
                v.write_at(g, 0, &[1; BLOCK]).unwrap();
            }
        }
    }
    // (A hole in between, and an end that is not preallocated.)
    v.truncate(f, LEN * B).unwrap();
    if part == Part::Hole {
        v.write_at(f, (LEN - 1) * B, &[3; BLOCK]).unwrap();
        want[(LEN as usize - 1) * BLOCK..].fill(3);
    }
    (f, want)
}

fn content<D: BlockDevice>(v: &mut Volume<D>, name: &[u8]) -> Vec<u8> {
    let root = v.root().unwrap();
    let f = v.lookup(root, name).unwrap();
    let mut b = vec![0; v.getattr(f).unwrap().size as usize];
    let n = v.read_at(f, 0, &mut b).unwrap();
    assert_eq!(n, b.len());
    b
}

/// Truncate to each kind of size, with as much free space as ordinary writes leave
/// and with as little as deletions leave: the file is the old one or the new one,
/// also after a power cut at any write, and it can be deleted.
#[test]
fn truncate_on_a_full_volume() {
    let parts = [
        Part::Hole,
        Part::Preallocated,
        Part::Written,
        Part::Compressed,
    ];
    let sizes = [0, 5 * B, 6 * B, 5 * B + 77];
    let mut no_room = BTreeSet::new();
    for (part, many, snapshot, floor) in parts
        .into_iter()
        .flat_map(|p| [(p, false), (p, true)])
        .flat_map(|(p, m)| [(p, m, false), (p, m, true)])
        .flat_map(|(p, m, s)| [(p, m, s, Class::Adding), (p, m, s, Class::Giving)])
    {
        for size in sizes {
            let what = format!("{part:?} many={many} snapshot={snapshot} {floor:?} to {size}");
            let mut v =
                Volume::format_features(CrashDisk::new(1200), UUID, HKEY, (1, 0), 512, WITH_LZ4)
                    .unwrap();
            let root = v.root().unwrap();
            let (f, want) = cut_file(&mut v, part, many);
            let snap = snapshot.then(|| v.snapshot(b"snap", true).unwrap());
            let full = v.create(root, b"full", 0o644).unwrap();
            let mut at = 0;
            while fits(&what, v.write_at(full, at, &[1; BLOCK]).map(|_| ())) {
                at += 2 * B;
            }
            let mut names = Vec::new();
            if floor == Class::Giving {
                names = down_to_the_floor(&mut v, full);
            }
            v.sync().unwrap();
            let base = v.store.dev.image();
            v.store.dev.clear_log();
            let generation = v.store.generation();
            let new = &want[..size as usize];
            if fits(&what, v.truncate(f, size)) {
                // (Beside a snapshot what is behind the end can have to wait.)
                if v.deferred_reclaim_errors != 0 {
                    assert!(snapshot, "{what}");
                    assert!(!fits(&what, v.reclaim(1).map(|_| ())), "{what}");
                }
                assert!(content(&mut v, b"f") == new, "{what}");
            } else {
                // Only what copies shared nodes or writes a block needs more.
                assert!(snapshot || !size.is_multiple_of(B), "{what}");
                assert_eq!(v.store.generation(), generation, "{what}");
                assert!(content(&mut v, b"f") == want, "{what}");
                no_room.insert((snapshot, floor));
            }
            check(&mut v, &what);
            if floor == Class::Giving {
                for (i, (k, img)) in v.store.dev.crash_images(&base).into_iter().enumerate() {
                    if i % 5 != 0 {
                        continue;
                    }
                    let what = format!("{what}, cut at {k} ({i})");
                    let mut v = Volume::mount(CrashDisk::from_image(img), false, (9, 0))
                        .unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    let have = content(&mut v, b"f");
                    assert!(have == new || have == want, "{what}");
                    check(&mut v, &what);
                }
            }
            if let Some(id) = snap {
                v.delete_subvol(id)
                    .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            }
            // Nothing old shows up when it gets longer again.
            v.unlink(root, b"full")
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            v.truncate(f, size).unwrap();
            v.truncate(f, LEN * B).unwrap();
            let mut longer = new.to_vec();
            longer.resize(want.len(), 0);
            assert!(content(&mut v, b"f") == longer, "{what}");
            for name in names {
                v.unlink(root, name.as_bytes()).unwrap();
            }
            v.unlink(root, b"f").unwrap();
            check(&mut v, &what);
        }
    }
    assert!(
        no_room.contains(&(true, Class::Giving)),
        "the volumes were not full: {no_room:?}"
    );
}

/// `NoSpace` at each allocation of each kind of call: a call that fails has changed
/// nothing (the savepoint compares the whole transaction), and the volume is whole.
#[test]
fn no_space_at_any_allocation_changes_nothing() {
    type Call = fn(&mut Volume<MemoryDisk>, InodeRef, InodeRef) -> Result<()>;
    let calls: [(&str, Call); 18] = [
        ("create", |v, _, _| {
            let root = v.root()?;
            v.create(root, b"new", 0o644).map(|_| ())
        }),
        ("mkdir", |v, _, _| {
            let root = v.root()?;
            v.mkdir(root, b"new", 0o755).map(|_| ())
        }),
        ("symlink", |v, _, _| {
            let root = v.root()?;
            v.symlink(root, b"new", &[b'x'; 3000]).map(|_| ())
        }),
        ("link", |v, f, _| {
            let root = v.root()?;
            v.link(f, root, b"new")
        }),
        ("unlink", |v, _, _| {
            let root = v.root()?;
            v.unlink(root, b"f")
        }),
        ("rename", |v, _, _| {
            let root = v.root()?;
            v.rename(root, b"f", root, b"g", 0)
        }),
        ("exchange", |v, _, _| {
            let root = v.root()?;
            v.rename(root, b"f", root, b"g", RENAME_EXCHANGE)
        }),
        ("chmod", |v, f, _| {
            v.setattr(f, Some(0o600), None, None, None, None)
                .map(|_| ())
        }),
        ("set_xattr", |v, f, _| {
            v.set_xattr(f, b"user.x", &[2; 9000], 0)
        }),
        ("remove_xattr", |v, f, _| v.remove_xattr(f, b"user.x")),
        ("write", |v, f, _| {
            v.write_at(f, 3 * B, &[7; 5 * BLOCK]).map(|_| ())
        }),
        ("append", |v, f, _| {
            v.write_at(f, 90 * B, &[7; 100]).map(|_| ())
        }),
        ("truncate", |v, f, _| v.truncate(f, 9 * B + 5)),
        ("truncate to 0", |v, f, _| v.truncate(f, 0)),
        ("punch", |v, f, _| v.fallocate(f, PUNCH, 3 * B + 9, 9 * B)),
        ("zero", |v, f, _| {
            v.fallocate(f, FALLOC_ZERO_RANGE, 2 * B + 9, 9 * B)
        }),
        ("preallocate", |v, f, _| v.fallocate(f, 0, 0, 80 * B)),
        ("clone", |v, f, g| {
            v.clone_range(g, 0, f, 4 * B, 12 * B).map(|_| ())
        }),
    ];
    for (i, (name, call)) in calls.into_iter().enumerate() {
        for (snapshot, mode) in [
            (false, BATCHED),
            (true, BATCHED),
            (true, Durability::PerCall),
        ] {
            let mut v = vol(8192, 1024);
            v.set_durability(mode).unwrap();
            let root = v.root().unwrap();
            let f = v.create(root, b"f", 0o644).unwrap();
            let g = v.create(root, b"g", 0o644).unwrap();
            for b in 0..32u64 {
                v.write_at(f, b * B, &[1; BLOCK]).unwrap();
                v.write_at(g, 2 * b * B, &[2; BLOCK]).unwrap();
            }
            v.set_xattr(f, b"user.x", &[1; 9000], 0).unwrap();
            v.sync().unwrap();
            if snapshot {
                v.snapshot(b"snap", true).unwrap();
            }
            let mut failed = 0;
            for n in 1.. {
                assert!(n < 500, "{name}");
                let what = format!("{name} {mode:?} snapshot={snapshot}: allocation {n}");
                let (was, generation) = (content(&mut v, b"f"), v.store.generation());
                TEST_NO_SPACE_IN.with(|c| c.set(n));
                let r = call(&mut v, f, g);
                let left = TEST_NO_SPACE_IN.with(|c| c.replace(0));
                if fits(&what, r) {
                    v.sync().unwrap();
                    check(&mut v, &what);
                    // One that works in steps has done less: go on with the rest.
                    if left == 0 && i >= 10 {
                        continue;
                    }
                    break;
                }
                failed += 1;
                assert!(content(&mut v, b"f") == was, "{what}");
                if mode == Durability::PerCall {
                    assert_eq!(v.store.generation(), generation, "{what}");
                }
                assert!(!v.store.needs_remount(), "{what}");
            }
            assert!(failed > 0 || i >= 10, "{name} {mode:?} snapshot={snapshot}");
            v.sync().unwrap();
            clean(&mut v);
        }
    }
}

/// Writes into preallocated space, each block alone, make many small extents out of
/// one. They stop in time: all can be deleted after it.
#[test]
fn preallocated_blocks_written_one_by_one_leave_room_to_delete() {
    for (seed, mode) in [(1, Durability::PerCall), (2, BATCHED)] {
        let mut v = vol(8192, 1024);
        v.set_durability(mode).unwrap();
        let root = v.root().unwrap();
        let base = v.statfs().1;
        let f = v.create(root, b"f", 0o644).unwrap();
        v.fallocate(f, 0, 0, 4000 * B).unwrap();
        let g = v.create(root, b"g", 0o644).unwrap();
        let mut at = 0;
        while fits("write", v.write_at(g, at, &[1; BLOCK]).map(|_| ())) {
            at += 2 * B;
        }
        let mut n = 0;
        while fits(
            "create",
            v.create(root, format!("n{n}").as_bytes(), 0o644)
                .map(|_| ()),
        ) {
            n += 1;
        }
        // Every second block first, in no order.
        let mut blocks: Vec<u64> = (0..4000).collect();
        let mut rng = Rng(seed);
        for i in (1..blocks.len()).rev() {
            blocks.swap(i, rng.below(i as u64 + 1) as usize);
        }
        blocks.sort_by_key(|b| b % 2);
        let mut done = 0;
        for b in blocks {
            done += u64::from(fits(
                "convert",
                v.write_at(f, b * B, &[2; BLOCK]).map(|_| ()),
            ));
        }
        assert!(done > 100, "{mode:?}: {done}");
        // Holes in the middle of what is left use more, too.
        for b in (1..4000).step_by(6) {
            fits("punch", v.fallocate(f, PUNCH, b * B, B));
        }
        v.sync().unwrap();
        clean(&mut v);
        for i in 0..n {
            v.unlink(root, format!("n{i}").as_bytes()).unwrap();
        }
        v.unlink(root, b"f").unwrap();
        v.truncate(g, 0).unwrap();
        v.unlink(root, b"g").unwrap();
        v.sync().unwrap();
        clean(&mut v);
        assert!(v.statfs().1 < base + 20, "{mode:?}: {:?}", v.statfs());
    }
}

/// Files that are deleted while they are open keep their blocks, and each has a mark.
#[test]
fn a_volume_full_of_open_deleted_files_can_be_emptied() {
    let mut v = vol(4096, 512);
    v.set_durability(BATCHED).unwrap();
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let mut files = Vec::new();
    loop {
        let name = format!("f{}", files.len());
        let Ok(f) = v.create(root, name.as_bytes(), 0o644) else {
            break;
        };
        if files.len() % 8 == 0 {
            fits("write", v.write_at(f, 0, &[1; 3 * BLOCK]).map(|_| ()));
        }
        files.push((name, f));
    }
    assert!(files.len() > 2000, "{}", files.len());
    let mut rest = Vec::new();
    let mut open = Vec::new();
    for (name, f) in files {
        v.open(f).unwrap();
        match fits("unlink", v.unlink(root, name.as_bytes())) {
            true => open.push(f),
            false => rest.push((name, f)),
        }
    }
    v.sync().unwrap();
    clean(&mut v);
    // Those that had no room for a mark are deleted once they are closed.
    for (name, f) in rest {
        v.release(f).unwrap();
        v.unlink(root, name.as_bytes()).unwrap();
    }
    for f in open {
        v.release(f).unwrap();
    }
    v.sync().unwrap();
    clean(&mut v);
    assert!(v.statfs().1 < base + 20, "{:?}", v.statfs());
}
