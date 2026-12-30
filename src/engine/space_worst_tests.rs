// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The worst cases of a full volume (SPACE 9, tests 4, 5 and 8). Each is done with
//! every small number of blocks above the floor of deletions, so also with exactly
//! what it needs, and afterwards everything can be deleted. (Every commit compares
//! what it wrote with its limit.)

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::crypt::SlotKey;
use super::crypt_store_tests::create_enc_root;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::node::Body;
use super::tests::{HKEY, Rng, UUID};
use crate::error::{NxfsError, Result};
use crate::storage::MemoryDisk;

type Vol = Volume<MemoryDisk>;

const B: u64 = BLOCK as u64;
const PUNCH: u32 = FALLOC_PUNCH_HOLE | FALLOC_KEEP_SIZE;
const BATCHED: Durability = Durability::Batched {
    max_dirty_nodes: 1 << 20,
};
/// Only what has to stay after it counts.
fn any() -> Cost {
    Cost::NONE.guessed()
}

/// `true` if there was room.
fn fits<T>(what: &str, r: Result<T>) -> bool {
    match r {
        Ok(_) => true,
        Err(NxfsError::NoSpace) => false,
        Err(e) => panic!("{what}: {e:?}"),
    }
}

fn mount(disk: &MemoryDisk, mode: Durability) -> Vol {
    let mut v = Volume::mount(disk.clone(), false, (5000, 0)).unwrap();
    v.set_durability(mode).unwrap();
    v
}

fn free(v: &Vol) -> u64 {
    let (total, used, _) = v.statfs();
    total - used
}

/// Preallocate for `f` until about `more` blocks are free above the floor of
/// deletions. This changes next to nothing in the trees. (With the class of deletions,
/// or the last blocks could not be reached.)
fn leave(v: &mut Vol, f: InodeRef, more: u64) {
    v.sync().unwrap();
    let mut at = v.getattr(f).unwrap().size;
    let mut most = 400;
    while most > 0 {
        let spare = free(v).saturating_sub(v.store.test_floor(Class::Giving) + more);
        // (Block by block at the end: a commit can take some, too.)
        let len = if spare > 24 { spare - 12 } else { spare.min(1) }.min(most);
        if len == 0 {
            break;
        }
        let r = v.grouped(Class::Freeing, any(), |v| v.fallocate(f, 0, at, len * B));
        if fits("fill", r) {
            at += len * B;
        } else {
            // (The commit needs some of them for itself.)
            most = len / 2;
        }
        v.sync().unwrap();
    }
    let left = free(v).saturating_sub(v.store.test_floor(Class::Giving));
    assert!(
        left <= more + 2,
        "{left} blocks above the floor, not {more}"
    );
}

/// Delete all files of the plain subvolume, `first` before the others.
fn empty(v: &mut Vol, first: &str, base: u64, what: &str) {
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let root = v.root().unwrap();
    let names = v.readdir(root, 0, usize::MAX).unwrap();
    let mut names: Vec<Vec<u8>> = names.into_iter().map(|e| e.name).collect();
    names.retain(|n| n != b"." && n != b"..");
    names.sort_by_key(|n| n != first.as_bytes());
    for n in names {
        v.unlink(root, &n)
            .unwrap_or_else(|e| panic!("{what}: {:?}: {e:?}", String::from_utf8_lossy(&n)));
    }
    v.sync().unwrap_or_else(|e| panic!("{what}: {e:?}"));
    v.reclaim(u64::MAX).unwrap();
    assert_eq!(v.deferred_reclaim_errors, 0, "{what}");
    clean(v);
    let used = v.statfs().1;
    assert!(
        used <= base + 8,
        "{what}: {used} blocks used, {base} before"
    );
}

/// Writes into preallocated space, `len` blocks at the start of each of `windows`
/// pieces of `step` blocks.
#[derive(Clone, Copy, Debug)]
struct Writes {
    windows: u64,
    step: u64,
    len: usize,
    encrypted: bool,
}

/// Nothing was written on the volume before: there is no checksum tree (a new volume has
/// an empty one, which is taken away), and no tag tree. The writes make both, with as
/// much room as is left.
fn first_writes(w: Writes, mode: Durability, all: &[u64]) {
    let blocks = (w.windows * w.step + 8000) as usize;
    let dev = MemoryDisk::new(blocks);
    let mut v = Volume::format_with(dev, UUID, HKEY, (1, 0), 4096).unwrap();
    let mut key: Option<(u64, SlotKey)> = None;
    let mut of = FIRST_SUBVOL;
    if w.encrypted {
        let e = create_enc_root(&mut v, b"e", 3, 4);
        v.crypt_unlock(e.0, &e.1).unwrap();
        of = e.0;
        key = Some(e);
    }
    v.sync().unwrap();
    let base = v.statfs().1;
    let root = v.root().unwrap();
    let ballast = v.create(root, b"ballast", 0o644).unwrap();
    v.select_subvol(of).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.fallocate(f, 0, 0, w.windows * w.step * B).unwrap();
    v.sync().unwrap();
    v.store.test_remove_csum_tree(true).unwrap();
    let disk = v.into_dev();
    let mut most = 0;
    let mut least = u64::MAX;
    let mut first = u64::MAX;
    for &more in all {
        let what = format!("{w:?}, {mode:?}, {more} above the floor");
        let mut v = mount(&disk, mode);
        leave(&mut v, ballast, more);
        if let Some((id, key)) = &key {
            v.crypt_unlock(*id, key).unwrap();
        }
        v.select_subvol(of).unwrap();
        let mut done = 0;
        for i in 0..w.windows {
            let data = vec![i as u8 | 1; w.len * BLOCK];
            match v.write_at(f, i * w.step * B, &data) {
                Ok(n) if n == data.len() => done += 1,
                r => {
                    assert!(!fits(&what, r) || w.len > 1);
                    break;
                }
            }
        }
        v.sync().unwrap();
        clean(&mut v);
        // (`leave` can take a block too many.)
        let spare = free(&v).checked_sub(v.store.test_floor(Class::Giving));
        assert!(done == 0 || spare.is_some(), "{what}");
        if done > 0 {
            first = first.min(more);
        }
        for i in 0..done {
            let mut b = [0; BLOCK];
            v.read_at(f, i * w.step * B, &mut b).unwrap();
            assert_eq!(b, [i as u8 | 1; BLOCK], "{what}");
        }
        (least, most) = (least.min(done), most.max(done));
        // The subvolume first or last, also without its key; or only its file.
        match (of, more % 3) {
            (FIRST_SUBVOL, _) => {}
            (_, 0) => {
                v.unlink(root, b"f")
                    .unwrap_or_else(|e| panic!("{what}: {e:?}"));
                v.select_subvol(FIRST_SUBVOL).unwrap();
            }
            _ => {
                v.select_subvol(FIRST_SUBVOL).unwrap();
                v.crypt_lock(of).unwrap();
                v.delete_subvol(of)
                    .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            }
        }
        let first = if more % 2 == 0 { "f" } else { "ballast" };
        empty(&mut v, first, base, &what);
    }
    std::println!("{w:?}, {mode:?}: {least} to {most} writes had room, the first with {first}");
    assert!(least < w.windows, "{w:?}: never full");
    assert_eq!(most, w.windows, "{w:?}: always full");
}

/// The first data of a volume, plain and encrypted: at first there is no room, then
/// exactly enough.
#[test]
fn the_first_data_on_a_full_volume() {
    for encrypted in [false, true] {
        // (Every number about where it begins to be enough.)
        let near = if encrypted { 98..122 } else { 55..70 };
        let all: Vec<u64> = [0, 1, 2, 20].into_iter().chain(near).collect();
        for (step, len) in [(1, 1), (200, 200)] {
            for mode in [Durability::PerCall, BATCHED] {
                let w = Writes {
                    windows: 1,
                    step,
                    len,
                    encrypted,
                };
                first_writes(w, mode, &all);
            }
        }
    }
}

/// One batch writes in many windows of the checksum tree, or of the tag tree.
#[test]
fn a_batch_in_many_windows_on_a_full_volume() {
    let all: &[u64] = match cfg!(debug_assertions) {
        true => &[0, 1, 64, 90, 110, 130, 160, 200, 500, 7000],
        false => &[
            0, 1, 2, 3, 5, 16, 64, 80, 90, 100, 110, 130, 150, 160, 180, 200, 220, 240, 500, 1000,
            2000, 4000, 7000,
        ],
    };
    for (windows, step, encrypted) in [
        (139, 64, true),
        (300, 256, false),
        (300, 256, true),
        (1000, 256, false),
    ] {
        let w = Writes {
            windows,
            step,
            len: 1,
            encrypted,
        };
        first_writes(w, BATCHED, all);
    }
}

/// Every free block lies alone between the extents of a full leaf of the extent tree:
/// a new node there needs an item in this leaf, so the leaf is split, and that needs
/// more nodes. Then all is deleted, one commit for each file.
#[test]
fn free_blocks_alone_beside_full_leaves() {
    for seed in 1..=6 {
        let mut v = vol(6000, 1024);
        v.set_durability(BATCHED).unwrap();
        let what = format!("seed {seed}");
        let mut rng = Rng(seed * 77);
        let root = v.root().unwrap();
        v.sync().unwrap();
        let base = v.statfs().1;
        // Extents of five blocks, side by side, but not in their file. (Neighbours are in
        // the same few leaves of all trees, so that a commit writes few nodes.)
        let files: Vec<InodeRef> = (0..10)
            .map(|i| v.create(root, format!("f{i}").as_bytes(), 0o644).unwrap())
            .collect();
        let last = v.create(root, b"last", 0o644).unwrap();
        let place = |n: usize| (files[n / 200], 6 * (n % 200) as u64 * B);
        let mut n = 0;
        while free(&v) > 1000 {
            let (f, off) = place(n);
            v.write_at(f, off, &[1; 5 * BLOCK]).unwrap();
            n += 1;
        }
        v.sync().unwrap();
        // The leaves of the extent tree: first and last block, and how many items.
        let leaves = |v: &mut Vol| {
            let mut out = Vec::new();
            v.store
                .walk(EXTENT_TREE, &mut |_, n| {
                    if let Body::Leaf(items) = &n.body {
                        let ends = [&items[0], items.last().unwrap()].map(|i| i.0.objectid);
                        out.push((ends[0], ends[1], items.len()));
                    }
                    Ok(())
                })
                .unwrap();
            out
        };
        // (Full, or with room for two more items.)
        let alone = |v: &mut Vol| {
            let full: Vec<_> = leaves(v).into_iter().filter(|l| l.2 >= 49).collect();
            let runs = v.store.free_runs().unwrap();
            let alone = runs.iter().filter(|r| r.1 == 1);
            alone
                .filter(|r| full.iter().any(|l| l.0 < r.0 && r.0 < l.1))
                .count() as u64
        };
        // The second block goes, or the fourth: a free block, and one item more, so the
        // leaf becomes full. This is done with some leaves in one commit. Then all other free blocks
        // are preallocated.
        let mut whole: Vec<(u64, usize)> = Vec::new();
        for i in 0..n {
            let (f, off) = place(i);
            let map = v.store.get(SV, &Key::new(f.ino, T_EXTENT_DATA, off));
            let map = FileExtent::decode(&map.unwrap().unwrap()).unwrap();
            whole.push((map.disk_start, i));
        }
        let mut leaves_now = leaves(&mut v);
        for _ in 0..if seed.is_multiple_of(2) { 7 } else { 14 } {
            let leaf = leaves_now.swap_remove(rng.below(leaves_now.len() as u64) as usize);
            let inside = whole.iter().filter(|w| leaf.0 <= w.0 && w.0 + 4 < leaf.1);
            let holes = inside.flat_map(|w| [(w.1, 1), (w.1, 3)]);
            for (i, block) in holes.take(51usize.saturating_sub(leaf.2)) {
                let (f, off) = place(i);
                v.fallocate(f, PUNCH, off + block * B, B).unwrap();
            }
        }
        v.sync().unwrap();
        let commits = v.store.generation();
        let mut at = 0;
        for (_, mut len) in v.store.free_runs().unwrap() {
            while len > 1 {
                let spare = free(&v).saturating_sub(v.store.test_floor(Class::Giving));
                let now = len.min(spare).min(200);
                let r = v.grouped(Class::Freeing, any(), |v| v.fallocate(last, 0, at, now * B));
                if now == 0 || !fits(&what, r) {
                    break;
                }
                at += now * B;
                len -= now;
            }
        }
        v.sync().unwrap();
        // (One call may have found no room beside the open transaction.)
        assert!(v.store.generation() <= commits + 2, "{what}");
        let beside = alone(&mut v);
        let runs = v.store.free_runs().unwrap();
        let single = runs.iter().filter(|r| r.1 == 1).count() as u64;
        let (before, floor) = (free(&v), v.store.test_floor(Class::Giving));
        // The rest is taken block by block, each in one of these leaves.
        while free(&v) > v.store.test_floor(Class::Giving) {
            let r = v.grouped(Class::Freeing, any(), |v| v.write_at(last, at, &[3; BLOCK]));
            if !fits(&what, r) {
                break;
            }
            v.sync().unwrap();
            at += 2 * B;
        }
        std::println!(
            "{what}: {before} blocks free, floor {floor}, {single} alone, {beside} of them beside a full leaf; at last {} and {}",
            free(&v),
            v.store.test_floor(Class::Giving),
        );
        assert!(single > before / 2 && beside >= 20, "{what}");
        clean(&mut v);
        let mode = [Durability::PerCall, BATCHED][seed as usize % 2];
        v.set_durability(mode).unwrap();
        let mut names: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        names.push("last".into());
        while !names.is_empty() {
            let name = names.swap_remove(rng.below(names.len() as u64) as usize);
            v.unlink(root, name.as_bytes())
                .unwrap_or_else(|e| panic!("{what}: {name}: {e:?}"));
        }
        empty(&mut v, "", base, &what);
    }
}

/// In one batch most items go, so that trees shrink to a root with one child and to an
/// empty leaf, and the calls that may cost the most are made.
#[test]
fn trees_shrink_in_the_commit_of_the_largest_calls() {
    let all: &[u64] = match cfg!(debug_assertions) {
        true => &[0, 5, 1000, 8000],
        false => &[0, 1, 2, 5, 20, 60, 150, 400, 1000, 3000, 8000],
    };
    let mut rng = Rng(5);
    let mut noise = |n: usize| -> Vec<u8> { (0..n).map(|_| rng.next() as u8).collect() };
    let values: Vec<Vec<u8>> = (0..3).map(|_| noise(60_000)).collect();
    for encrypted in [false, true] {
        let mut v = Volume::format_with(MemoryDisk::new(30_000), UUID, HKEY, (1, 0), 4096).unwrap();
        v.set_durability(BATCHED).unwrap();
        let root = v.root().unwrap();
        let ballast = v.create(root, b"ballast", 0o644).unwrap();
        let mut key = None;
        let mut of = FIRST_SUBVOL;
        v.sync().unwrap();
        let base = v.statfs().1;
        if encrypted {
            let e = create_enc_root(&mut v, b"e", 3, 4);
            v.crypt_unlock(e.0, &e.1).unwrap();
            of = e.0;
            key = Some(e);
        }
        v.select_subvol(of).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &vec![4; 4000 * BLOCK]).unwrap();
        // (Scattered blocks: each run of the value is one block.)
        for i in 0..500 {
            let g = v.create(root, format!("g{i}").as_bytes(), 0o644).unwrap();
            v.write_at(g, 0, &[5; BLOCK]).unwrap();
        }
        v.set_xattr(f, b"user.v", &values[0], 0).unwrap();
        for i in 0..1500 {
            let g = v.create(root, format!("h{i}").as_bytes(), 0o644).unwrap();
            v.write_at(g, 0, &[5; 6 * BLOCK]).unwrap();
            v.set_xattr(g, b"user.w", &[7; 300], 0).unwrap();
        }
        v.sync().unwrap();
        clean(&mut v);
        let disk = v.into_dev();
        let height = |v: &Vol, tree| v.store.root_ptr_shared(tree).map_or(0, |p| p.level + 1);
        for &more in all {
            let what = format!("encrypted {encrypted}, {more} above the floor");
            let mut v = mount(&disk, BATCHED);
            leave(&mut v, ballast, more);
            if let Some((id, key)) = &key {
                v.crypt_unlock(*id, key).unwrap();
            }
            v.select_subvol(of).unwrap();
            let before = [of, EXTENT_TREE, CSUM_TREE].map(|t| height(&v, t));
            let mut had_room = 0;
            for (part, names) in [("h", 0..750), ("h", 750..1500), ("g", 0..500)] {
                let commits = v.store.generation();
                for i in names {
                    let name = format!("{part}{i}");
                    v.unlink(root, name.as_bytes())
                        .unwrap_or_else(|e| panic!("{what}: {name}: {e:?}"));
                    if i % 100 == 49 {
                        let value = &values[1 + i / 100 % 2];
                        let r = v.set_xattr(f, b"user.v", value, 0);
                        had_room += usize::from(fits(&what, r));
                        // A new mapping in the middle, and an end inside a block.
                        let at = (3990 - i as u64) * B;
                        fits(&what, v.write_at(f, at / 2, &[6; 3 * BLOCK]));
                        fits(&what, v.fallocate(f, PUNCH, at / 3, 2 * B));
                        fits(&what, v.truncate(f, at + 77));
                    }
                }
                if more == 8000 {
                    assert!(v.store.generation() <= commits + 1, "{what}: not one batch");
                }
                v.sync().unwrap();
            }
            clean(&mut v);
            v.unlink(root, b"f")
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            v.sync().unwrap();
            let after = [of, EXTENT_TREE, CSUM_TREE].map(|t| height(&v, t));
            std::println!("{what}: heights {before:?} to {after:?}, {had_room} values");
            v.select_subvol(FIRST_SUBVOL).unwrap();
            if encrypted {
                v.delete_subvol(of).unwrap();
            }
            empty(&mut v, "ballast", base, &what);
        }
    }
}

/// Without its key an encrypted subvolume can be deleted on a volume that is full, also
/// after deletions have used up what the floor leaves them. Its space comes back.
#[test]
fn a_locked_subvolume_is_deleted_on_a_full_volume() {
    for (large, mode) in [false, true]
        .into_iter()
        .flat_map(|l| [(l, Durability::PerCall), (l, BATCHED)])
    {
        let mut v = Volume::format_with(MemoryDisk::new(9000), UUID, HKEY, (1, 0), 2048).unwrap();
        v.set_durability(BATCHED).unwrap();
        v.sync().unwrap();
        let base = v.statfs().1;
        let (enc, key) = create_enc_root(&mut v, b"e", 3, 4);
        v.crypt_unlock(enc, &key).unwrap();
        v.select_subvol(enc).unwrap();
        let root = v.root().unwrap();
        for i in 0..if large { 300 } else { 4 } {
            let f = v.create(root, format!("s{i}").as_bytes(), 0o644).unwrap();
            for at in 0..4 {
                v.write_at(f, 5 * at * B, &[i as u8; 3 * BLOCK]).unwrap();
            }
            v.fallocate(f, 0, 100 * B, 4 * B).unwrap();
            if i % 40 == 0 {
                v.set_xattr(f, b"user.v", &[1; 50_000], 0).unwrap();
            }
        }
        v.select_subvol(FIRST_SUBVOL).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        let mut to = 0;
        while fits("write", v.write_at(f, to, &[1; BLOCK])) {
            to += 2 * B;
        }
        v.crypt_lock(enc).unwrap();
        super::space_tests::down_to_the_floor(&mut v, f);
        v.sync().unwrap();
        clean(&mut v);
        let disk = v.into_dev();
        let step = |v: &mut Vol, at: u64| {
            v.grouped(Class::Freeing, any(), |v| v.write_at(f, at, &[1; BLOCK]))
        };
        for (lowest, plain_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let what = format!("large {large}, {mode:?}, lowest {lowest}, plain {plain_first}");
            let mut v = mount(&disk, mode);
            let mut to = 1 << 30;
            while lowest && free(&v) > v.store.test_floor(Class::Freeing) + 1 {
                step(&mut v, to).unwrap();
                v.sync().unwrap();
                to += 2 * B;
            }
            let used = v.statfs().1;
            if plain_first {
                v.unlink(root, b"f")
                    .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            }
            v.delete_subvol(enc)
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            // One step at a time, and a new mount in between.
            for _ in 0..3 {
                v.reclaim(1).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                v = mount(&v.into_dev(), mode);
            }
            v.reclaim(u64::MAX)
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert_eq!(v.deferred_reclaim_errors, 0, "{what}");
            assert!(!v.list_subvols().unwrap().iter().any(|s| s.id == enc));
            v.sync().unwrap();
            clean(&mut v);
            let back = used - v.statfs().1;
            assert!(
                back > if large { 4500 } else { 50 },
                "{what}: {back} blocks"
            );
            empty(&mut v, "f", base, &what);
        }
    }
}
