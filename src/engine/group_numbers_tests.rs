// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Block groups, group commit, and files that shrink.

use super::format::*;
use super::fs_tests::{clean, vol};

/// G6: block-group counters track every allocation and free, survive
/// remounts, and fsck reports a counter that disagrees with the trees.
#[test]
fn block_group_counters_are_maintained_and_checked() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    for i in 0..50u64 {
        v.write_at(f, i * 8192, &[1u8; 4096]).unwrap();
    }
    v.truncate(f, 8192 * 10).unwrap();
    clean(&mut v);
    let groups = v.store.test_counts();
    assert_eq!(groups.len(), 4);
    let sum: u64 = groups.iter().map(|g| g.2).sum();
    assert_eq!(sum, v.store.used_blocks());
    let mut v = super::audit5_remount(v);
    clean(&mut v);
    // Corrupt one counter: fsck must report it.
    let (start, _, used) = v.store.test_counts()[0];
    v.store.test_count(&[(start, used + 5)]).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("the item counts")),
        "{:#?}",
        r.problems
    );
}

use super::fs::{Durability, InodeRef, Volume};
use crate::error::NxfsError;
use crate::storage::MemoryDisk;

fn crash(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    // Drop without sync: only committed state survives.
    let dev = v.into_dev();
    Volume::mount(dev, false, (7000, 0)).unwrap()
}

#[test]
fn batched_calls_are_durable_only_after_sync() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    let g0 = v.store.generation();
    let a = v.create(root, b"a", 0o644).unwrap();
    v.write_at(a, 0, b"batched").unwrap();
    assert_eq!(v.store.generation(), g0, "nothing committed before sync");
    assert_eq!(
        v.lookup(root, b"a").unwrap(),
        a,
        "batch is visible to readers"
    );
    let mut v2 = crash(v);
    assert_eq!(v2.lookup(root, b"a"), Err(NxfsError::NotFound));
    clean(&mut v2);
    v2.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    let a = v2.create(root, b"a", 0o644).unwrap();
    v2.write_at(a, 0, b"batched").unwrap();
    v2.sync().unwrap();
    let mut v3 = crash(v2);
    let a2 = v3.lookup(root, b"a").unwrap();
    let mut b = [0u8; 7];
    v3.read_at(a2, 0, &mut b).unwrap();
    assert_eq!(&b, b"batched");
    clean(&mut v3);
}

#[test]
fn failing_call_in_a_batch_rolls_back_only_itself() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    v.create(root, b"a", 0o644).unwrap();
    assert_eq!(v.create(root, b"a", 0o644), Err(NxfsError::Exist));
    let stale = InodeRef {
        ino: 99_999,
        generation: 1,
    };
    assert_eq!(v.write_at(stale, 0, b"x"), Err(NxfsError::Stale));
    // A call that fails part-way (rename onto a non-empty directory).
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    v.create(d, b"inner", 0o644).unwrap();
    v.mkdir(root, b"e", 0o755).unwrap();
    assert_eq!(v.rename(root, b"e", root, b"d", 0), Err(NxfsError::NotEmp));
    v.sync().unwrap();
    let mut v = crash(v);
    assert!(v.lookup(root, b"a").is_ok());
    assert!(v.lookup(root, b"e").is_ok());
    assert!(v.lookup(d, b"inner").is_ok());
    clean(&mut v);
}

#[test]
fn batch_commits_at_the_dirty_threshold() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    v.set_durability(Durability::Batched { max_dirty_nodes: 4 })
        .unwrap();
    let g0 = v.store.generation();
    for i in 0..60 {
        v.create(
            root,
            alloc::format!("file-with-long-name-{i:03}").as_bytes(),
            0o644,
        )
        .unwrap();
    }
    assert!(
        v.store.generation() > g0,
        "threshold must commit without sync"
    );
    v.sync().unwrap();
    clean(&mut v);
}

#[test]
fn orphans_wait_for_the_batch_then_reclaim() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 40_000]).unwrap();
    let used = v.statfs().1;
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 10_000,
    })
    .unwrap();
    v.unlink(root, b"f").unwrap();
    // Not reclaimed before the unlink is durable.
    assert_eq!(v.statfs().1, used);
    v.sync().unwrap();
    assert!(v.statfs().1 < used);
    clean(&mut v);
}

#[test]
fn clean_unmount_and_mount_count() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    v.create(root, b"a", 0o644).unwrap();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (8000, 0)).unwrap();
    assert!(v.was_clean());
    let m0 = v.store.committed.mount_count;
    v.create(root, b"b", 0o644).unwrap();
    assert_eq!(
        v.store.committed.mount_count,
        m0 + 1,
        "a writing session counts"
    );
    // Crash (no unmount): the next mount sees an unclean volume.
    let mut v = crash(v);
    assert!(!v.was_clean());
    clean(&mut v);
    // A read-only mount writes nothing, not even the clean flag.
    let g = v.store.generation();
    let dev = v.unmount().unwrap();
    let v = Volume::mount(dev, true, (9000, 0)).unwrap();
    assert!(v.was_clean());
    let dev = v.unmount().unwrap();
    let v = Volume::mount(dev, true, (9000, 0)).unwrap();
    assert_eq!(
        v.store.generation(),
        g + 1,
        "only the clean-flag slot was added"
    );
}

use super::fs::RECLAIM_ITEMS_PER_TXN;

/// A file with `n` single-block extents at every other block.
fn fragmented(v: &mut Volume<MemoryDisk>, name: &[u8], n: u64) -> InodeRef {
    let root = v.root().unwrap();
    let f = v.create(root, name, 0o644).unwrap();
    for i in (0..n).rev() {
        v.write_at(f, i * 8192, &[(i % 200) as u8 + 1; 4096])
            .unwrap();
    }
    f
}

fn extent_items(v: &mut Volume<MemoryDisk>, ino: u64) -> usize {
    v.store
        .range(
            FIRST_SUBVOL,
            Key::new(ino, T_EXTENT_DATA, 0),
            Key::new(ino, T_EXTENT_DATA + 1, 0),
            usize::MAX,
        )
        .unwrap()
        .len()
}

fn has_marker(v: &mut Volume<MemoryDisk>, ino: u64) -> bool {
    v.store.mark_has(FIRST_SUBVOL, ino).unwrap()
}

/// G7b, I7: a shrinking truncate does bounded work in its commit; the
/// rest is tail under a marker, reclaimed in later batches.
#[test]
fn shrink_is_bounded_and_the_tail_is_reclaimed_in_batches() {
    let mut v = vol(8192, 1024);
    let f = fragmented(&mut v, b"big", 300);
    let base_used = v.statfs().1;
    // Batched mode keeps the shrink's state visible before reclamation.
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v.truncate(f, 0).unwrap();
    assert_eq!(extent_items(&mut v, f.ino), 300 - RECLAIM_ITEMS_PER_TXN);
    assert!(has_marker(&mut v, f.ino));
    assert_eq!(v.getattr(f).unwrap().size, 0);
    let g0 = v.store.generation();
    v.sync().unwrap(); // commits the shrink, then reclaims the tail
    assert!(v.store.generation() - g0 > (300 - 64) / 64);
    assert_eq!(extent_items(&mut v, f.ino), 0);
    assert!(!has_marker(&mut v, f.ino));
    assert!(v.statfs().1 < base_used);
    assert_eq!(v.getattr(f).unwrap().blocks, 0);
    clean(&mut v);
}

/// G7b, I2: growth after a shrink never exposes tail contents.
#[test]
fn growth_after_shrink_reads_zeros() {
    let mut v = vol(8192, 1024);
    let f = fragmented(&mut v, b"big", 200);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v.truncate(f, 10 * 4096 + 7).unwrap();
    assert!(has_marker(&mut v, f.ino));
    // Extending truncate over the tail region.
    v.truncate(f, 100 * 4096).unwrap();
    let mut b = alloc::vec![0xAAu8; 100 * 4096];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(
        b[10 * 4096 + 7..].iter().all(|&x| x == 0),
        "extend exposed old data"
    );
    // A write far past EOF, with a partial block, over remaining tail.
    v.truncate(f, 20 * 4096).unwrap();
    v.write_at(f, 300 * 4096 + 100, b"new").unwrap();
    let mut b = alloc::vec![0xAAu8; 301 * 4096];
    let n = v.read_at(f, 0, &mut b).unwrap();
    assert_eq!(n, 300 * 4096 + 103);
    assert!(
        b[20 * 4096..300 * 4096 + 100].iter().all(|&x| x == 0),
        "write exposed old data"
    );
    assert_eq!(&b[300 * 4096 + 100..300 * 4096 + 103], b"new");
    v.sync().unwrap();
    clean(&mut v);
    let mut v = crash(v);
    let mut b2 = alloc::vec![0u8; 301 * 4096];
    v.read_at(f, 0, &mut b2).unwrap();
    assert_eq!(b2[..n], b[..n]);
    clean(&mut v);
}

/// G7b, I3: fsck reports a tail extent without a mark, a mark of nothing, and
/// marks that nobody would look for.
#[test]
fn fsck_checks_the_marks_of_unfinished_work() {
    let mut v = vol(8192, 1024);
    let f = fragmented(&mut v, b"big", 100);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v.truncate(f, 0).unwrap();
    v.store.commit((1, 0)).unwrap(); // durable shrink, tail not reclaimed
    clean(&mut v);
    v.store.begin().unwrap();
    assert!(v.store.mark_clear(FIRST_SUBVOL, f.ino).unwrap());
    v.store.mark_set(FIRST_SUBVOL, 5000).unwrap();
    v.store.work_flag(FIRST_SUBVOL, false).unwrap();
    v.store.commit((2, 0)).unwrap();
    let r = v.check();
    for what in [
        "without a mark",
        "missing inode 5000",
        "its flag is not set",
    ] {
        assert!(
            r.problems.iter().any(|p| p.contains(what)),
            "{what}: {:#?}",
            r.problems
        );
    }
}

/// A pending tail goes with its file when the file is unlinked.
#[test]
fn unlink_with_pending_tail_frees_everything() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = fragmented(&mut v, b"big", 150);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: usize::MAX,
    })
    .unwrap();
    v.truncate(f, 4096).unwrap();
    v.store.commit((1, 0)).unwrap();
    v.set_durability(Durability::PerCall).unwrap();
    v.unlink(root, b"big").unwrap();
    assert_eq!(v.statfs().1, base);
    assert!(!has_marker(&mut v, f.ino));
    clean(&mut v);
}

use super::fs::{
    Chain, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFCHR, S_IFIFO, S_IFMT, decode_hash, encode_hash,
};

/// G2: names whose hashes collide continue in later items; lookups,
/// removal and fsck follow the chain, across remounts.
#[test]
fn hash_collision_chains() {
    let mut v = vol(4096, 1024);
    v.set_hash_mask_for_tests(0); // every name hashes to 0
    let root = v.root().unwrap();
    let names: alloc::vec::Vec<alloc::vec::Vec<u8>> = (0..200)
        .map(|i| alloc::format!("colliding-name-{i:04}-{}", "x".repeat(i % 50)).into_bytes())
        .collect();
    let mut refs = alloc::vec::Vec::new();
    for n in &names {
        refs.push(v.create(root, n, 0o644).unwrap());
    }
    // The chain spans several items.
    let items = v
        .store
        .range(
            FIRST_SUBVOL,
            Key::new(ROOT_INO, T_DIR_HASH, 0),
            Key::new(ROOT_INO, T_DIR_HASH + 1, 0),
            usize::MAX,
        )
        .unwrap();
    assert!(items.len() >= 3, "chain of {} items", items.len());
    for (n, r) in names.iter().zip(&refs) {
        assert_eq!(v.lookup(root, n).unwrap(), *r);
    }
    assert_eq!(v.create(root, &names[150], 0o644), Err(NxfsError::Exist));
    for n in names.iter().step_by(2) {
        v.unlink(root, n).unwrap();
    }
    for (i, n) in names.iter().enumerate() {
        assert_eq!(v.lookup(root, n).is_ok(), i % 2 == 1, "{i}");
    }
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    v.set_hash_mask_for_tests(0);
    for (i, n) in names.iter().enumerate() {
        assert_eq!(v.lookup(root, n).is_ok(), i % 2 == 1, "{i} after remount");
    }
    clean(&mut v);
    // Breaking the chain (clearing the first item's continued flag) leaves
    // later entries off their chain: fsck reports it.
    let k = Key::new(ROOT_INO, T_DIR_HASH, 0);
    let (_, list) = decode_hash(&v.store.get(FIRST_SUBVOL, &k).unwrap().unwrap()).unwrap();
    v.store.begin().unwrap();
    v.store
        .insert(FIRST_SUBVOL, k, &encode_hash(Chain::default(), &list))
        .unwrap();
    v.store.commit((1, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("collision chain")),
        "{:#?}",
        r.problems
    );
}

/// G3: hard links beyond one INODE_REF item go to extended refs.
#[test]
fn many_hard_links_from_one_directory() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"target", 0o644).unwrap();
    v.write_at(f, 0, b"shared").unwrap();
    let n = 300;
    for i in 0..n {
        v.link(
            f,
            root,
            alloc::format!("link-{i:04}-{}", "y".repeat(40)).as_bytes(),
        )
        .unwrap();
    }
    assert_eq!(v.getattr(f).unwrap().nlink, n + 1);
    let ext = v
        .store
        .range(
            FIRST_SUBVOL,
            Key::new(f.ino, T_INODE_EXTREF, 0),
            Key::new(f.ino, T_INODE_EXTREF + 1, 0),
            usize::MAX,
        )
        .unwrap();
    assert!(!ext.is_empty(), "links must spill into extended refs");
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    for i in 0..n {
        v.unlink(
            root,
            alloc::format!("link-{i:04}-{}", "y".repeat(40)).as_bytes(),
        )
        .unwrap();
    }
    assert_eq!(v.getattr(f).unwrap().nlink, 1);
    clean(&mut v);
}

/// G4: RENAME_EXCHANGE swaps two names atomically.
#[test]
fn rename_exchange() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let a = v.create(root, b"a", 0o644).unwrap();
    let b = v.create(root, b"b", 0o644).unwrap();
    v.rename(root, b"a", root, b"b", RENAME_EXCHANGE).unwrap();
    assert_eq!(v.lookup(root, b"a").unwrap(), b);
    assert_eq!(v.lookup(root, b"b").unwrap(), a);
    // File <-> directory across directories: ".." moves with the directory.
    let d1 = v.mkdir(root, b"d1", 0o755).unwrap();
    let sub = v.mkdir(d1, b"sub", 0o755).unwrap();
    let d2 = v.mkdir(root, b"d2", 0o755).unwrap();
    let f = v.create(d2, b"f", 0o644).unwrap();
    v.rename(d1, b"sub", d2, b"f", RENAME_EXCHANGE).unwrap();
    assert_eq!(v.lookup(d2, b"f").unwrap(), sub);
    assert_eq!(v.lookup(d1, b"sub").unwrap(), f);
    assert_eq!(v.getattr(d1).unwrap().nlink, 2);
    assert_eq!(v.getattr(d2).unwrap().nlink, 3);
    // A directory cannot be swapped into its own subtree.
    let inner = v.mkdir(sub, b"inner", 0o755).unwrap();
    let _ = inner;
    assert_eq!(
        v.rename(d2, b"f", sub, b"inner", RENAME_EXCHANGE),
        Err(NxfsError::Invalid)
    );
    assert_eq!(
        v.rename(root, b"a", root, b"missing", RENAME_EXCHANGE),
        Err(NxfsError::NotFound)
    );
    assert_eq!(
        v.rename(root, b"a", root, b"b", RENAME_EXCHANGE | RENAME_NOREPLACE),
        Err(NxfsError::Invalid)
    );
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert_eq!(v.lookup(d2, b"f").unwrap(), sub);
    clean(&mut v);
}

/// mknod: FIFOs, sockets and device nodes are inodes without data.
#[test]
fn mknod_special_files() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let p = v.mknod(root, b"pipe", S_IFIFO | 0o600, 123).unwrap();
    let c = v
        .mknod(root, b"tty", S_IFCHR | 0o620, (4 << 8) | 1)
        .unwrap();
    assert_eq!(v.getattr(p).unwrap().rdev, 0, "rdev only for device nodes");
    let ca = v.getattr(c).unwrap();
    assert_eq!(ca.mode & S_IFMT, S_IFCHR);
    assert_eq!(ca.rdev, (4 << 8) | 1);
    assert_eq!(v.read_at(c, 0, &mut [0u8; 4]), Err(NxfsError::Invalid));
    assert_eq!(v.mknod(root, b"bad", 0o644, 0), Err(NxfsError::Invalid));
    v.unlink(root, b"pipe").unwrap();
    clean(&mut v);
    let mut v = super::audit5_remount(v);
    assert_eq!(v.getattr(c).unwrap().rdev, (4 << 8) | 1);
    clean(&mut v);
}

/// G1: a call whose worst case does not fit fails with NoSpace before any
/// change (no new generation, nothing allocated); deletions still work.
#[test]
fn up_front_reservation_refuses_before_any_change() {
    let mut v = vol(1024, 256);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    let mut i = 0u64;
    while v.write_at(f, i * 8192, &[1u8; 4096]).is_ok() {
        i += 1;
    }
    // A one-block write needs one block more than a create's metadata
    // estimate, so a create may still fit where the last write did not
    // (whether it does depends on where the writes stopped). Fill with
    // creates too, so the next one cannot fit.
    let mut n = 0u32;
    while v.create(root, format!("fill{n}").as_bytes(), 0o644).is_ok() {
        n += 1;
        assert!(n < 1000);
    }
    let g = v.store.generation();
    let used = v.store.used_blocks();
    // A large write is refused by the estimate, not by running out midway.
    assert_eq!(
        v.write_at(f, 1 << 30, &[2u8; 64 * 4096]),
        Err(NxfsError::NoSpace)
    );
    assert_eq!(v.create(root, b"more", 0o644), Err(NxfsError::NoSpace));
    assert_eq!(v.store.generation(), g);
    assert_eq!(v.store.used_blocks(), used);
    // Deletions count the reserve and succeed.
    v.truncate(f, 4096).unwrap();
    v.unlink(root, b"f").unwrap();
    clean(&mut v);
}
