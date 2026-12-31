// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Namespace / data tests.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use super::format::{BLOCK, FIRST_SUBVOL, Key, T_INODE, T_PENDING, T_SUBVOL};
use super::fs::*;
use super::tests::{HKEY, Rng, UUID};
use crate::error::NxfsError;
use crate::storage::{BlockDevice, MemoryDisk};

pub(crate) fn vol(blocks: usize, group: u32) -> Volume<MemoryDisk> {
    Volume::format_with(MemoryDisk::new(blocks), UUID, HKEY, (1000, 0), group).unwrap()
}

pub(crate) fn clean<D: crate::storage::BlockDevice>(v: &mut Volume<D>) {
    let r = v.check();
    assert!(r.ok(), "fsck: {:#?}", r.problems);
}

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    let now = v.now();
    Volume::mount(v.into_dev(), false, now).unwrap()
}

fn read_all(v: &mut Volume<MemoryDisk>, f: InodeRef) -> Vec<u8> {
    let size = v.getattr(f).unwrap().size as usize;
    let mut b = vec![0u8; size + 10];
    let n = v.read_at(f, 0, &mut b).unwrap();
    b.truncate(n);
    b
}

#[test]
fn readlink_rejects_corrupt_unbounded_size_before_allocating() {
    let mut v = vol(4096, 256);
    let root = v.root().unwrap();
    let link = v.symlink(root, b"link", b"target").unwrap();
    let mut item = v.getattr(link).unwrap();
    item.size = u64::MAX;
    v.store.begin().unwrap();
    v.store
        .insert(
            super::store::CUR_SUBVOL,
            super::format::Key::new(link.ino, T_INODE, 0),
            &item.encode(),
        )
        .unwrap();
    v.store.commit((1001, 0)).unwrap();
    assert_eq!(v.readlink(link), Err(NxfsError::Corrupted));
}

fn batched_volume() -> Volume<MemoryDisk> {
    let mut v = vol(16_384, 1024);
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    v
}

fn batched_inline_volume() -> Volume<MemoryDisk> {
    let mut v = Volume::format_features(
        MemoryDisk::new(16_384),
        UUID,
        HKEY,
        (1000, 0),
        1024,
        super::format::WITH_INLINE,
    )
    .unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    v
}

fn measured<F: FnOnce(&mut Volume<MemoryDisk>)>(
    v: &mut Volume<MemoryDisk>,
    label: &str,
    limit: super::store::TestTreeOps,
    f: F,
) {
    super::store::Store::<MemoryDisk>::test_reset_tree_ops();
    f(v);
    let ops = super::store::Store::<MemoryDisk>::test_tree_ops();
    std::println!("META_OPS {label}: {ops:?}");
    assert!(
        ops.get <= limit.get,
        "{label}: get {} > {}",
        ops.get,
        limit.get
    );
    assert!(
        ops.seek <= limit.seek,
        "{label}: seek {} > {}",
        ops.seek,
        limit.seek
    );
    assert!(
        ops.insert <= limit.insert,
        "{label}: insert {} > {}",
        ops.insert,
        limit.insert
    );
    assert!(
        ops.delete <= limit.delete,
        "{label}: delete {} > {}",
        ops.delete,
        limit.delete
    );
    assert!(
        ops.cow_path <= limit.cow_path,
        "{label}: cow_path {} > {}",
        ops.cow_path,
        limit.cow_path
    );
}

#[test]
fn remaining_metadata_tree_operations_are_bounded() {
    use super::store::TestTreeOps;
    let ops = |get, seek, insert, delete, cow_path| TestTreeOps {
        get,
        seek,
        insert,
        delete,
        cow_path,
    };
    let mut v = batched_volume();
    let root = v.root().unwrap();

    // (One lookup is for the check that there is room.)
    measured(&mut v, "mkdir", ops(9, 2, 6, 0, 6), |v| {
        v.mkdir(root, b"new-dir", 0o755).unwrap();
    });
    measured(&mut v, "symlink", ops(5, 0, 7, 0, 7), |v| {
        v.symlink(root, b"sym", b"target").unwrap();
    });

    let link_file = v.create(root, b"link-file", 0o644).unwrap();
    measured(&mut v, "link", ops(5, 0, 5, 0, 5), |v| {
        v.link(link_file, root, b"link-name").unwrap();
    });

    v.mkdir(root, b"gone-dir", 0o755).unwrap();
    measured(&mut v, "rmdir", ops(4, 3, 1, 4, 5), |v| {
        v.rmdir(root, b"gone-dir").unwrap();
    });

    let attr = v.create(root, b"attr", 0o644).unwrap();
    measured(&mut v, "chmod", ops(1, 0, 1, 0, 1), |v| {
        v.setattr(attr, Some(0o600), None, None, None, None)
            .unwrap();
    });
    measured(&mut v, "chown", ops(1, 0, 1, 0, 1), |v| {
        v.setattr(attr, None, Some(12), Some(34), None, None)
            .unwrap();
    });
    measured(&mut v, "utimes", ops(1, 0, 1, 0, 1), |v| {
        v.setattr(attr, None, None, None, Some((1_234, 0)), Some((1_235, 0)))
            .unwrap();
    });
    v.write_at(attr, 0, &[1; 32]).unwrap();
    measured(&mut v, "truncate", ops(7, 2, 4, 2, 5), |v| {
        v.truncate(attr, 16).unwrap();
    });

    v.create(root, b"ex-a", 0o644).unwrap();
    v.create(root, b"ex-b", 0o644).unwrap();
    measured(&mut v, "exchange", ops(11, 0, 9, 6, 15), |v| {
        v.rename(root, b"ex-a", root, b"ex-b", RENAME_EXCHANGE)
            .unwrap();
    });

    let x = v.create(root, b"x", 0o644).unwrap();
    measured(&mut v, "setxattr", ops(2, 0, 2, 0, 2), |v| {
        v.set_xattr(x, b"user.k", b"value", 0).unwrap();
    });
    measured(&mut v, "replacexattr", ops(3, 0, 3, 1, 4), |v| {
        v.set_xattr(x, b"user.k", b"other", 0).unwrap();
    });
    measured(&mut v, "removexattr", ops(3, 0, 1, 1, 2), |v| {
        v.remove_xattr(x, b"user.k").unwrap();
    });

    let mut inline = batched_inline_volume();
    let inline_root = inline.root().unwrap();
    let writer = inline.create(inline_root, b"writer", 0o644).unwrap();
    inline.write_at(writer, 0, &[2; 16]).unwrap();
    measured(
        &mut inline,
        "small-write-existing",
        ops(2, 2, 2, 1, 3),
        |v| {
            v.write_at(writer, 0, &[3; 8]).unwrap();
        },
    );
    measured(&mut inline, "small-write-append", ops(2, 2, 2, 1, 3), |v| {
        v.write_at(writer, 16, &[4; 8]).unwrap();
    });
}

#[test]
fn metadata_tree_operations_are_bounded() {
    use super::store::TestTreeOps;
    let ops = |get, seek, insert, delete, cow_path| TestTreeOps {
        get,
        seek,
        insert,
        delete,
        cow_path,
    };
    let mut v = batched_volume();
    let root = v.root().unwrap();
    // The first one in a mount also checks the inode counter.
    v.create(root, b"first", 0o644).unwrap();
    measured(&mut v, "create", ops(8, 2, 6, 0, 6), |v| {
        v.create(root, b"created", 0o644).unwrap();
    });
    let mut opened = batched_volume();
    let opened_root = opened.root().unwrap();
    opened.create(opened_root, b"first", 0o644).unwrap();
    let mut opened_ref = None;
    measured(&mut opened, "create-open", ops(8, 2, 6, 0, 6), |v| {
        let (r, i) = v.create_open(opened_root, b"created-open", 0o640).unwrap();
        assert_eq!(i.generation, r.generation);
        assert_eq!(i.mode, S_IFREG | 0o640);
        opened_ref = Some(r);
    });
    opened.release(opened_ref.unwrap()).unwrap();

    for i in 0..6 {
        v.create(root, alloc::format!("same-{i}").as_bytes(), 0o644)
            .unwrap();
    }
    measured(&mut v, "rename-same-dir", ops(8, 0, 5, 1, 6), |v| {
        v.rename(root, b"same-0", root, b"renamed", 0).unwrap();
    });
    // (The first mark of unfinished work also sets the flag of the subvolume.)
    measured(
        &mut v,
        "rename-same-dir-replace",
        ops(14, 1, 8, 4, 12),
        |v| {
            v.rename(root, b"same-1", root, b"same-2", 0).unwrap();
        },
    );

    let left = v.mkdir(root, b"left", 0o755).unwrap();
    let right = v.mkdir(root, b"right", 0o755).unwrap();
    v.create(left, b"cross", 0o644).unwrap();
    measured(&mut v, "rename-cross-dir", ops(12, 0, 7, 3, 10), |v| {
        v.rename(left, b"cross", right, b"moved", 0).unwrap();
    });
    v.create(left, b"cross-replace", 0o644).unwrap();
    v.create(right, b"victim", 0o644).unwrap();
    measured(
        &mut v,
        "rename-cross-dir-replace",
        ops(18, 0, 9, 6, 15),
        |v| {
            v.rename(left, b"cross-replace", right, b"victim", 0)
                .unwrap();
        },
    );

    let last = v.create(root, b"last-link", 0o644).unwrap();
    v.write_at(last, 0, b"x").unwrap();
    measured(&mut v, "unlink-last-link", ops(7, 0, 3, 3, 6), |v| {
        v.unlink(root, b"last-link").unwrap();
    });
    let linked = v.create(root, b"linked", 0o644).unwrap();
    v.link(linked, root, b"linked-second").unwrap();
    measured(&mut v, "unlink-two-links", ops(4, 0, 3, 2, 5), |v| {
        v.unlink(root, b"linked").unwrap();
    });
}

#[test]
fn create_write_read_remount() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"hello.txt", 0o644).unwrap();
    assert_eq!(v.write_at(f, 0, b"hello world").unwrap(), 11);
    v.write_at(f, 10000, b"tail").unwrap();
    clean(&mut v);
    let mut v = remount(v);
    let f2 = v.lookup(root, b"hello.txt").unwrap();
    assert_eq!(f2, f);
    let data = read_all(&mut v, f);
    assert_eq!(data.len(), 10004);
    assert_eq!(&data[..11], b"hello world");
    assert!(data[11..10000].iter().all(|&b| b == 0));
    assert_eq!(&data[10000..], b"tail");
    let a = v.getattr(f).unwrap();
    assert_eq!(
        a.blocks, 2,
        "hole between block 0 and block 2 is not allocated"
    );
    clean(&mut v);
}

#[test]
fn directories_rename_link_symlink() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d1 = v.mkdir(root, b"a", 0o755).unwrap();
    let d2 = v.mkdir(d1, b"b", 0o755).unwrap();
    let f = v.create(d2, b"f", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 9000]).unwrap();
    v.link(f, root, b"f-link").unwrap();
    assert_eq!(v.getattr(f).unwrap().nlink, 2);
    let s = v.symlink(root, b"sym", b"a/b/f").unwrap();
    assert_eq!(v.readlink(s).unwrap(), b"a/b/f");
    assert_eq!(v.mkdir(root, b"a", 0o755), Err(NxfsError::Exist));
    assert_eq!(v.rmdir(root, b"a"), Err(NxfsError::NotEmp));
    // A directory cannot move under itself.
    assert_eq!(
        v.rename(root, b"a", d2, b"loop", 0),
        Err(NxfsError::Invalid)
    );
    v.rename(d1, b"b", root, b"b2", 0).unwrap();
    assert_eq!(v.getattr(d1).unwrap().nlink, 2);
    assert_eq!(v.getattr(root).unwrap().nlink, 4);
    // Replace a file by rename: the victim's last link is dropped.
    let g = v.create(root, b"g", 0o644).unwrap();
    v.write_at(g, 0, &[2u8; 5000]).unwrap();
    let used_before = v.statfs().1;
    v.rename(root, b"f-link", root, b"g", 0).unwrap();
    assert_eq!(v.getattr(g), Err(NxfsError::Stale));
    assert!(v.statfs().1 < used_before, "victim data reclaimed");
    assert_eq!(
        v.rename(root, b"g", root, b"sym", RENAME_NOREPLACE),
        Err(NxfsError::Exist)
    );
    let mut v = remount(v);
    clean(&mut v);
    let g2 = v.lookup(root, b"g").unwrap();
    assert_eq!(g2, f);
    assert_eq!(read_all(&mut v, g2), vec![1u8; 9000]);
    let names: Vec<Vec<u8>> = v
        .readdir(root, 0, 100)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        names,
        vec![
            b"a".to_vec(),
            b"sym".to_vec(),
            b"b2".to_vec(),
            // The replaced name keeps its place, not that of `f-link` before `sym`.
            b"g".to_vec(),
        ]
    );
    v.unlink(d2, b"f").unwrap();
    v.unlink(root, b"g").unwrap();
    v.rmdir(root, b"b2").unwrap();
    v.rmdir(root, b"a").unwrap();
    v.unlink(root, b"sym").unwrap();
    assert_eq!(v.getattr(root).unwrap().nlink, 2);
    clean(&mut v);
    assert!(v.readdir(root, 0, 100).unwrap().is_empty());
}

#[test]
fn stale_handles_and_never_reused_inode_numbers() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let a = v.create(root, b"x", 0o644).unwrap();
    v.unlink(root, b"x").unwrap();
    let b = v.create(root, b"x", 0o644).unwrap();
    assert!(b.ino > a.ino, "inode numbers are never reused (D8)");
    assert_eq!(v.getattr(a), Err(NxfsError::Stale));
    assert_eq!(v.write_at(a, 0, b"z"), Err(NxfsError::Stale));
    let forged = InodeRef {
        ino: b.ino,
        generation: b.generation + 1,
    };
    assert_eq!(v.read_at(forged, 0, &mut [0u8; 4]), Err(NxfsError::Stale));
    clean(&mut v);
}

#[test]
fn unlinked_open_file_keeps_data_until_release_and_across_crash() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"tmp", 0o644).unwrap();
    v.write_at(f, 0, &[7u8; 100_000]).unwrap();
    v.open(f).unwrap();
    v.unlink(root, b"tmp").unwrap();
    let mut b = vec![0u8; 100_000];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 100_000);
    assert!(b.iter().all(|&x| x == 7));
    clean(&mut v);
    // "Crash" with the handle open: the orphan is reclaimed at mount.
    let used_open = v.statfs().1;
    let mut v2 = remount(v);
    assert!(v2.statfs().1 < used_open);
    assert_eq!(v2.getattr(f), Err(NxfsError::Stale));
    clean(&mut v2);
    // Release path.
    let g = v2.create(root, b"tmp2", 0o644).unwrap();
    v2.write_at(g, 0, &[1u8; 50_000]).unwrap();
    v2.open(g).unwrap();
    v2.unlink(root, b"tmp2").unwrap();
    let held = v2.statfs().1;
    v2.release(g).unwrap();
    assert!(v2.statfs().1 < held);
    clean(&mut v2);
}

#[test]
fn overwrite_truncate_and_fragmented_reclaim() {
    let mut v = vol(8192, 1024);
    let root = v.root().unwrap();
    let base = v.statfs().1;
    let f = v.create(root, b"frag", 0o644).unwrap();
    // 300 single-block extents in reverse order (no merging).
    for i in (0..300u64).rev() {
        v.write_at(f, i * 4096 * 2, &[(i % 251) as u8; 4096])
            .unwrap();
    }
    clean(&mut v);
    // Partial overwrite across extent boundaries.
    v.write_at(f, 4096 * 2 - 100, &[0xAA; 300]).unwrap();
    let mut b = vec![0u8; 4096 * 3];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b[..4096 * 2 - 100].iter().take(4096).all(|&x| x == 0));
    assert!(b[4096 * 2 - 100..4096 * 2 + 200].iter().all(|&x| x == 0xAA));
    assert!(b[4096 * 2 + 200..4096 * 3].iter().all(|&x| x == 1));
    // Truncate into the middle of a block, then extend: tail reads zeros.
    v.truncate(f, 4096 * 2 + 10).unwrap();
    v.truncate(f, 4096 * 4).unwrap();
    let mut b = vec![0u8; 4096 * 4];
    v.read_at(f, 0, &mut b).unwrap();
    assert!(b[4096 * 2..4096 * 2 + 10].iter().all(|&x| x == 0xAA));
    assert!(b[4096 * 2 + 10..].iter().all(|&x| x == 0));
    clean(&mut v);
    for i in 0..300u64 {
        v.write_at(f, i * 4096 * 2, &[3u8; 4096]).unwrap();
    }
    // Unlink: reclamation spans several bounded transactions.
    let g0 = v.store.generation();
    v.unlink(root, b"frag").unwrap();
    assert!(v.store.generation() - g0 > 300 / RECLAIM_ITEMS_PER_TXN as u64);
    assert_eq!(v.statfs().1, base);
    clean(&mut v);
}

#[test]
fn full_volume_unlink_truncate_rename_never_fail_partially() {
    // Fill the volume, then every
    // space-freeing operation must succeed atomically.
    let mut v = vol(2048, 512);
    let root = v.root().unwrap();
    let mut files = Vec::new();
    let mut n = 0;
    loop {
        let name = alloc::format!("f{n}");
        let f = match v.create(root, name.as_bytes(), 0o644) {
            Ok(f) => f,
            Err(NxfsError::NoSpace) => break,
            Err(e) => panic!("{e:?}"),
        };
        files.push((name, f));
        n += 1;
        // Fragmented files: many extents each.
        let mut full = false;
        for i in 0..20u64 {
            match v.write_at(f, i * 8192, &[n as u8; 4096]) {
                Ok(_) => {}
                Err(NxfsError::NoSpace) => {
                    full = true;
                    break;
                }
                Err(e) => panic!("{e:?}"),
            }
        }
        if full {
            break;
        }
    }
    clean(&mut v);
    // A long write writes what fits. One that fails has changed nothing.
    let (name0, f0) = files[0].clone();
    let mut done = 0;
    loop {
        let before = read_all(&mut v, f0);
        let g0 = v.store.generation();
        match v.write_at(f0, done, &vec![9u8; 4 << 20]) {
            Ok(n) => {
                assert!(n > 0);
                done += n as u64;
                let now = read_all(&mut v, f0);
                assert!(now[..done as usize].iter().all(|&b| b == 9));
                if before.len() > done as usize {
                    assert_eq!(now[done as usize..], before[done as usize..]);
                }
            }
            Err(e) => {
                assert_eq!(e, NxfsError::NoSpace);
                assert_eq!(v.store.generation(), g0);
                assert_eq!(read_all(&mut v, f0), before);
                break;
            }
        }
    }
    clean(&mut v);
    // Truncate to whole blocks and unlink may use everything. What writes a block or
    // inserts an item leaves some of it: there it can be too early (SPACE 5), and
    // then it has changed nothing.
    let mut early = 0;
    let mut waits = |v: &mut Volume<MemoryDisk>, r: Result<(), NxfsError>, g0: u64| {
        if r == Err(NxfsError::NoSpace) {
            assert_eq!(v.store.generation(), g0);
            early += 1;
            return true;
        }
        r.unwrap();
        false
    };
    v.truncate(f0, 8192).unwrap();
    let mut rest = files.iter().skip(2);
    let mut unlink_next = |v: &mut Volume<MemoryDisk>| {
        let next = rest.next();
        if let Some((name, _)) = next {
            v.unlink(root, name.as_bytes()).unwrap();
        }
        next.is_some()
    };
    loop {
        let g0 = v.store.generation();
        let r = v.truncate(f0, 5000);
        if !waits(&mut v, r, g0) {
            break;
        }
        assert!(unlink_next(&mut v));
    }
    let (name1, f1) = files[1].clone();
    loop {
        let g0 = v.store.generation();
        let r = v.rename(root, name0.as_bytes(), root, name1.as_bytes(), 0);
        if !waits(&mut v, r, g0) {
            break;
        }
        assert!(unlink_next(&mut v));
    }
    assert!(early < 10, "{early}");
    assert_eq!(v.getattr(f1), Err(NxfsError::Stale));
    while unlink_next(&mut v) {}
    assert_eq!(v.deferred_reclaim_errors, 0);
    clean(&mut v);
    let mut v = remount(v);
    clean(&mut v);
}

#[test]
fn model_checked_random_namespace_ops() {
    let mut v = vol(16384, 2048);
    let root = v.root().unwrap();
    let mut rng = Rng(0xdead_beef_1234_5678);
    // name -> (handle, content)
    let mut model: BTreeMap<Vec<u8>, (InodeRef, Vec<u8>)> = BTreeMap::new();
    for step in 0..1500u64 {
        v.set_now((2000 + step, 0)).unwrap();
        let name = alloc::format!("n{}", rng.below(40)).into_bytes();
        match rng.below(6) {
            0 => match v.create(root, &name, 0o600) {
                Ok(f) => {
                    assert!(!model.contains_key(&name));
                    model.insert(name, (f, Vec::new()));
                }

                Err(NxfsError::Exist) => assert!(model.contains_key(&name)),
                Err(e) => panic!("{e:?}"),
            },
            1 | 2 => {
                if let Some((f, c)) = model.get_mut(&name) {
                    let off = rng.below(70_000) as usize;
                    let len = rng.below(20_000) as usize;
                    let byte = rng.below(256) as u8;
                    v.write_at(*f, off as u64, &vec![byte; len]).unwrap();
                    if len > 0 {
                        if c.len() < off + len {
                            c.resize(off + len, 0);
                        }
                        c[off..off + len].fill(byte);
                    }
                }
            }
            3 => {
                if let Some((f, c)) = model.get_mut(&name) {
                    let sz = rng.below(80_000) as usize;
                    v.truncate(*f, sz as u64).unwrap();
                    c.resize(sz, 0);
                }
            }
            4 => match v.unlink(root, &name) {
                Ok(()) => assert!(model.remove(&name).is_some()),
                Err(NxfsError::NotFound) => assert!(!model.contains_key(&name)),
                Err(e) => panic!("{e:?}"),
            },
            _ => {
                let to = alloc::format!("n{}", rng.below(40)).into_bytes();
                match v.rename(root, &name, root, &to, 0) {
                    Ok(()) => {
                        let e = model.remove(&name).unwrap();
                        model.insert(to, e);
                    }
                    Err(NxfsError::NotFound) => assert!(!model.contains_key(&name)),
                    Err(e) => panic!("{e:?}"),
                }
            }
        }
        if step % 100 == 99 {
            clean(&mut v);
            v = remount(v);
            for (n, (f, c)) in &model {
                assert_eq!(v.lookup(root, n).unwrap(), *f);
                assert_eq!(read_all(&mut v, *f), *c, "content of {n:?}");
            }
        }
    }
    clean(&mut v);
}

#[test]
fn hostile_terminal_inode_and_directory_counters_return_errors() {
    let mut bad = InodeItem::new(1, S_IFREG | 0o644, 1, (1, 0));
    bad.change_seq = u64::MAX;
    // (A counter at its end is no reason to lose the file.)
    let read = InodeItem::decode(&bad.encode()).unwrap();
    assert_eq!(read.change_seq, u64::MAX - 1);

    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"d", 0o755).unwrap();
    let mut item = v.getattr(d).unwrap();
    item.change_seq = u64::MAX;
    v.store.begin().unwrap();
    v.store
        .insert(
            super::store::CUR_SUBVOL,
            super::format::Key::new(d.ino, super::format::T_INODE, 0),
            &item.encode(),
        )
        .unwrap();
    v.store.commit((2, 0)).unwrap();
    let now = v.setattr(d, Some(0o700), None, None, None, None).unwrap();
    assert_eq!(now.change_seq, u64::MAX - 1);

    v.store.begin().unwrap();
    v.store
        .insert(
            super::store::CUR_SUBVOL,
            super::format::Key::new(d.ino, super::format::T_DIR_INDEX, u64::MAX),
            &encode_index(super::format::ROOT_INO, 0, b"x"),
        )
        .unwrap();
    v.store.commit((3, 0)).unwrap();
    assert!(v.readdir(d, u64::MAX, 8).is_err());
}

#[test]
fn damaged_leaf_reports_inode_path_and_still_checks_siblings() {
    let mut v = vol(65_536, 256);
    let root = v.root().unwrap();
    let mut targets = Vec::new();
    for i in 0..600usize {
        targets.push((
            alloc::format!("f{i:04}"),
            v.create(root, alloc::format!("f{i:04}").as_bytes(), 0o644)
                .unwrap(),
        ));
    }
    v.sync().unwrap();
    let mut leaves = Vec::new();
    v.store
        .walk(FIRST_SUBVOL, &mut |block, node| {
            if node.is_leaf()
                && let super::node::Body::Leaf(items) = &node.body
            {
                let inodes: Vec<u64> = items
                    .iter()
                    .filter(|(k, _)| k.ty == T_INODE)
                    .map(|(k, _)| k.objectid)
                    .collect();
                if !inodes.is_empty() {
                    leaves.push((block, inodes, node.low, node.high));
                }
            }
            Ok(())
        })
        .unwrap();
    let (bad1, inodes1, _, _) = leaves.first().unwrap();
    let (bad2, _, _, _) = leaves.last().unwrap();
    assert_ne!(bad1, bad2);
    let target = targets
        .iter()
        .find(|(_, r)| inodes1.contains(&r.ino))
        .expect("leaf contains created inode");
    let mut dev = v.unmount().unwrap();
    for block in [*bad1, *bad2] {
        let mut b = [0u8; BLOCK];
        dev.read_block(block, &mut b).unwrap();
        b[100] ^= 0x5a;
        dev.write_block(block, &b).unwrap();
    }
    let mut v = Volume::mount(dev, true, (9000, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems
            .iter()
            .filter(|p| p.contains("damaged node"))
            .count()
            >= 2,
        "{:#?}",
        r.problems
    );
    assert!(
        r.problems
            .iter()
            .any(|p| { p.contains(&format!("inode {}", target.1.ino)) && p.contains(&target.0) }),
        "inode/path not reported: {:#?}",
        r.problems
    );
}

#[test]
fn damaged_internal_node_reports_fence_range() {
    let mut v = vol(65_536, 256);
    let root = v.root().unwrap();
    for i in 0..4000usize {
        v.create(root, format!("i{i:04}").as_bytes(), 0o644)
            .unwrap();
    }
    v.sync().unwrap();
    let mut internal = None;
    let root_block = v.store.root_of(FIRST_SUBVOL).unwrap().block;
    v.store
        .walk(FIRST_SUBVOL, &mut |block, node| {
            if !node.is_leaf() && block != root_block && internal.is_none() {
                internal = Some((block, node.low, node.high));
            }
            Ok(())
        })
        .unwrap();
    let (block, low, high) = internal.expect("multi-leaf tree");
    let mut dev = v.unmount().unwrap();
    let mut b = [0u8; BLOCK];
    dev.read_block(block, &mut b).unwrap();
    b[100] ^= 1;
    dev.write_block(block, &b).unwrap();
    let mut v = Volume::mount(dev, true, (9000, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| {
            p.contains("damaged node")
                && p.contains(&format!("{low:?}"))
                && high.is_none_or(|h| p.contains(&format!("{h:?}")))
        }),
        "{:#?}",
        r.problems
    );
}

/// fsck must detect each injected inconsistency (it is not vacuous).
#[test]
fn fsck_detects_injected_inconsistencies() {
    use super::format::*;
    use super::store::BackRef;
    fn setup() -> (Volume<MemoryDisk>, InodeRef, InodeRef) {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"file", 0o644).unwrap();
        v.write_at(f, 0, &[5u8; 20_000]).unwrap();
        clean(&mut v);
        (v, root, f)
    }
    fn expect(v: &mut Volume<MemoryDisk>, needle: &str) {
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains(needle)),
            "expected a problem containing {needle:?}, got {:#?}",
            r.problems
        );
    }
    let now = (5000, 0);
    // 1. Leaked data block (allocated, never referenced).
    let (mut v, _, f) = setup();
    v.store.begin().unwrap();
    let (b, _) = v
        .store
        .alloc_data(
            1,
            None,
            BackRef::Data {
                subvol: FIRST_SUBVOL,
                ino: f.ino,
                offset: 1 << 30,
            },
        )
        .unwrap();
    v.store.write_data(b, &[0u8; BLOCK]).unwrap();
    v.store.commit(now).unwrap();
    expect(&mut v, "unreferenced (leak)");
    // 2. Missing directory index twin.
    let (mut v, root, _) = setup();
    v.store.begin().unwrap();
    v.store
        .delete(SV, &Key::new(root.ino, T_DIR_INDEX, FIRST_INDEX))
        .unwrap();
    v.store.commit(now).unwrap();
    expect(&mut v, "no index twin");
    // 3. Wrong nlink.
    let (mut v, _, f) = setup();
    let mut i = v.getattr(f).unwrap();
    i.nlink = 3;
    v.store.begin().unwrap();
    v.store
        .insert(SV, Key::new(f.ino, T_INODE, 0), &i.encode())
        .unwrap();
    v.store.commit(now).unwrap();
    expect(&mut v, "nlink 3");
    // 4. Freed block still referenced (space map double use).
    let (mut v, _, f) = setup();
    let (_, val) = v
        .store
        .seek_ge(SV, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    v.store.begin().unwrap();
    v.store.free_blocks(e.disk_start, 1).unwrap();
    v.store.commit(now).unwrap();
    expect(&mut v, "use after free");
    // 5. Data block corrupted on disk.
    let (mut v, _, f) = setup();
    let (_, val) = v
        .store
        .seek_ge(SV, &Key::new(f.ino, T_EXTENT_DATA, 0))
        .unwrap()
        .unwrap();
    let e = FileExtent::decode(&val).unwrap();
    let mut blk = [0u8; BLOCK];
    crate::storage::BlockDevice::read_block(&v.store.dev, e.disk_start, &mut blk).unwrap();
    blk[100] ^= 1;
    crate::storage::BlockDevice::write_block(&mut v.store.dev, e.disk_start, &blk).unwrap();
    expect(&mut v, "checksum mismatch");
    assert_eq!(v.read_at(f, 0, &mut [0u8; 10]), Err(NxfsError::Corrupted));
    // 6. Unreachable inode without an orphan item.
    let (mut v, root, _) = setup();
    v.store.begin().unwrap();
    let e = {
        let h = siphash24(&v.store.dir_hash_key_for_selected().unwrap(), b"file") & (u64::MAX >> 1);
        Key::new(root.ino, T_DIR_HASH, h)
    };
    v.store.delete(SV, &e).unwrap();
    v.store
        .delete(SV, &Key::new(root.ino, T_DIR_INDEX, FIRST_INDEX))
        .unwrap();
    v.store.commit(now).unwrap();
    expect(&mut v, "unreachable and not an orphan");
}

/// NAMESPACE.md §3: DIR_INDEX values come from a per-directory monotonic
/// counter and are never reused, even after the newest entry is removed.
#[test]
fn dir_index_is_monotonic_and_never_reused() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    v.create(root, b"a", 0o644).unwrap();
    v.create(root, b"b", 0o644).unwrap();
    let before = v.readdir(root, 0, 10).unwrap();
    let b_index = before[1].next - 1;
    v.unlink(root, b"b").unwrap();
    v.create(root, b"c", 0o644).unwrap();
    let after = v.readdir(root, 0, 10).unwrap();
    assert_eq!(after.len(), 2);
    assert!(
        after[1].next - 1 > b_index,
        "index of removed newest entry reused"
    );
    // A cookie taken before the removal does not resurface a new entry at
    // the old position.
    let cont = v.readdir(root, b_index + 1, 10).unwrap();
    assert_eq!(cont.len(), 1);
    assert_eq!(cont[0].name, b"c");
    let mut v2 = Volume::mount(v.into_dev(), false, (3000, 0)).unwrap();
    assert_eq!(v2.getattr(root).unwrap().next_index, after[1].next);
    clean(&mut v2);
}

#[test]
fn readdir_visit_matches_owned_batches_and_stops_early() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    for i in 0..20u8 {
        v.create(root, format!("f{i:02}").as_bytes(), 0o644)
            .unwrap();
    }
    let expected = v.readdir(root, 0, usize::MAX).unwrap();
    let mut visited = Vec::new();
    let mut cookie = 0;
    loop {
        let before = visited.len();
        v.readdir_visit(root, cookie, 3, |entry| {
            visited.push(DirEntry {
                name: entry.name.to_vec(),
                ino: entry.ino,
                ty: entry.ty,
                next: entry.next,
            });
            Ok(true)
        })
        .unwrap();
        if visited.len() == before {
            break;
        }
        cookie = visited.last().unwrap().next;
    }
    assert_eq!(visited, expected);

    let mut first = Vec::new();
    v.readdir_visit(root, 0, usize::MAX, |entry| {
        first.push(entry.ino);
        Ok(false)
    })
    .unwrap();
    assert_eq!(first, vec![expected[0].ino]);
}

#[test]
fn names_longer_than_255_bytes_are_name_too_long() {
    // (pjdfstest */02.t): ENAMETOOLONG, not EINVAL.
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let long = vec![b'n'; 256];
    assert_eq!(
        v.create(root, &long, 0o644).unwrap_err(),
        NxfsError::NameTooLong
    );
    assert_eq!(
        v.mkdir(root, &long, 0o755).unwrap_err(),
        NxfsError::NameTooLong
    );
    assert_eq!(
        v.symlink(root, &long, b"t").unwrap_err(),
        NxfsError::NameTooLong
    );
    assert_eq!(NxfsError::NameTooLong.errno(), 36);
    let ok = vec![b'n'; 255];
    v.create(root, &ok, 0o644).unwrap();
}

/// On a full volume a shrinking truncate together with a timestamp change (what FUSE sends
/// for ftruncate) is one transaction; it never fails after the size already changed. One
/// into the middle of a block writes that block again: it can need a small file to go first.
#[test]
fn truncate_with_attributes_on_a_full_volume_is_one_transaction() {
    let mut v = vol(32_768, 8192);
    let root = v.root().unwrap();
    let small = v.create(root, b"small", 0o644).unwrap();
    v.write_at(small, 0, &[1; 64 * 4096]).unwrap();
    let big = v.create(root, b"big", 0o644).unwrap();
    let chunk = vec![0x5Au8; 64 * 1024];
    let mut off = 0u64;
    while v.write_at(big, off, &chunk).is_ok() {
        off += chunk.len() as u64;
    }
    // Fill the last blocks one at a time.
    while v.write_at(big, off, &[0x5A; 4096]).is_ok() {
        off += 4096;
    }
    let sz = v.getattr(big).unwrap().size;
    let a = SetAttr {
        mtime: Some((7777, 0)),
        ..SetAttr::default()
    };
    if let Err(e) = v.truncate_setattr(big, sz - 1, &a) {
        assert_eq!(e, NxfsError::NoSpace);
        let i = v.getattr(big).unwrap();
        assert!(i.size == sz && i.mtime != (7777, 0));
        v.unlink(root, b"small").unwrap();
    }
    let i = v.truncate_setattr(big, sz - 1, &a).unwrap();
    assert_eq!((i.size, i.mtime), (sz - 1, (7777, 0)));
    let i = v.truncate_setattr(big, 0, &a).unwrap();
    assert_eq!(i.size, 0);
    clean(&mut v);
}

/// Every call that takes a name gives NameTooLong for a
/// name over 255 bytes, before any other check.
#[test]
fn every_named_call_gives_name_too_long() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.mkdir(root, b"d", 0o755).unwrap();
    let long = vec![b'n'; 256];
    let ntl = Err(NxfsError::NameTooLong);
    assert_eq!(v.lookup(root, &long).map(|_| ()), ntl, "lookup");
    assert_eq!(v.link(f, root, &long).map(|_| ()), ntl, "link");
    assert_eq!(v.unlink(root, &long), ntl, "unlink");
    assert_eq!(v.rmdir(root, &long), ntl, "rmdir");
    assert_eq!(v.rename(root, &long, root, b"x", 0), ntl, "rename (old)");
    assert_eq!(v.rename(root, b"f", root, &long, 0), ntl, "rename (new)");
    assert_eq!(
        v.mknod(root, &long, S_IFIFO | 0o644, 0).map(|_| ()),
        ntl,
        "mknod"
    );
    assert_eq!(v.snapshot(&long, false).map(|_| ()), ntl, "snapshot");
    clean(&mut v);
}

/// A device that refuses writes while `fail` is set, but for the first
/// `through`; with `slots_only`, only the commit-slot blocks are refused.
#[derive(Clone)]
struct Refusing {
    inner: MemoryDisk,
    fail: alloc::rc::Rc<core::cell::Cell<bool>>,
    slots_only: bool,
    through: u32,
}

impl crate::storage::BlockDevice for Refusing {
    fn read_block(
        &self,
        b: u64,
        buf: &mut [u8; crate::storage::BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(
        &mut self,
        b: u64,
        buf: &[u8; crate::storage::BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        if self.fail.get() {
            let total = self.inner.total_blocks();
            let slot = (0..super::format::RING_SLOTS)
                .any(|s| super::format::slot_blocks(total, s).contains(&b));
            if !self.slots_only || slot {
                self.through = self.through.checked_sub(1).ok_or(-5)?;
            }
        }
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
}

/// Mount-time reclamation is best effort. A committed orphan
/// (unlinked while open, then a crash) awaits reclamation; the device
/// refuses writes during the mount, after the slot and the labels were
/// written again. The mount succeeds read-write with
/// the orphan still pending (counted in `deferred_reclaim_errors`), and a
/// later `reclaim` finishes it once writes work. If only the commit-slot
/// write is refused, the mount falls back to read-only instead of failing;
/// likewise if the device refuses all writes.
#[test]
fn mount_time_reclamation_refused_by_the_device_does_not_fail_the_mount() {
    // Two copies of the slot, and of the label.
    for (slots_only, through) in [(false, 4), (true, 2), (false, 0)] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let f = v.create(root, b"orphan", 0o644).unwrap();
        v.write_at(f, 0, &[3u8; 40_000]).unwrap();
        v.open(f).unwrap();
        v.unlink(root, b"orphan").unwrap();
        let img = v.into_dev(); // crash with the handle open: a committed orphan
        let fail = alloc::rc::Rc::new(core::cell::Cell::new(true));
        let dev = Refusing {
            inner: img,
            fail: fail.clone(),
            slots_only,
            through,
        };
        let mut v = Volume::mount(dev, false, (5000, 0))
            .unwrap_or_else(|e| panic!("slots_only {slots_only}: mount failed: {e:?}"));
        assert!(
            through == 0 || v.deferred_reclaim_errors >= 1,
            "the refusal is counted"
        );
        let r = v.check();
        assert!(r.ok(), "{:#?}", r.problems);
        assert!(
            r.pending.iter().any(|p| p.contains("orphan")),
            "the orphan is still pending: {:?}",
            r.pending
        );
        if slots_only || through == 0 {
            assert!(v.is_read_only(), "a refused slot write mounts read-only");
            continue;
        }
        assert!(
            !v.is_read_only(),
            "a refusal before the commit point stays read-write"
        );
        fail.set(false);
        v.reclaim(u64::MAX).unwrap();
        let r = v.check();
        assert!(
            r.ok() && r.pending.is_empty(),
            "{:#?} {:?}",
            r.problems,
            r.pending
        );
        let dev = v.unmount().unwrap();
        let mut v = Volume::mount(dev, false, (6000, 0)).unwrap();
        let r = v.check();
        assert!(r.ok() && r.pending.is_empty());
    }
}

/// Something that waits for reclamation is damaged: the volume can be
/// mounted, written and synced, what else waits is reclaimed, and the damaged
/// thing keeps its space until a repair. (A subvolume with damage can be deleted:
/// `drop_tests`.)
#[test]
fn damaged_pending_work_stops_neither_a_mount_nor_a_sync() {
    for what in ["file", "tail", "inode"] {
        let mut v = vol(8192, 1024);
        let root = v.root().unwrap();
        let mut f = root;
        // The first and the last can be read.
        for name in ["before", "gone", "after"] {
            let x = super::repair_lost_tests::scattered(&mut v, name, 200);
            v.open(x).unwrap();
            if name == "gone" {
                f = x;
            }
        }
        let mk = match what {
            "file" | "inode" => {
                for name in ["before", "gone", "after"] {
                    v.unlink(root, name.as_bytes()).unwrap();
                }
                Key::new(FIRST_SUBVOL, T_PENDING, f.ino)
            }
            _ => {
                for name in ["before", "after"] {
                    v.unlink(root, name.as_bytes()).unwrap();
                }
                // As a truncate that was cut off leaves it.
                let mut i = v.getattr(f).unwrap();
                i.size = 5;
                v.store.begin().unwrap();
                let k = Key::new(f.ino, T_INODE, 0);
                v.store.insert(FIRST_SUBVOL, k, &i.encode()).unwrap();
                v.store.mark_set(FIRST_SUBVOL, f.ino).unwrap();
                v.store.commit((1, 0)).unwrap();
                Key::new(FIRST_SUBVOL, T_PENDING, f.ino)
            }
        };
        // The daemon ends here.
        let hit = super::repair_lost_tests::extent_leaves(&mut v, FIRST_SUBVOL, f.ino)[1].0;
        let dev = v.into_dev();
        let mut v = if what == "inode" {
            // The item is there, but wrong.
            let opts = MountOptions {
                reclaim_on_request: true,
                ..MountOptions::default()
            };
            let mut v = Volume::mount_with(dev, false, (4, 0), &opts).unwrap();
            v.store.begin().unwrap();
            let k = Key::new(f.ino, T_INODE, 0);
            v.store.insert(FIRST_SUBVOL, k, &[9; 20]).unwrap();
            v.store.commit((1, 0)).unwrap();
            Volume::mount(v.into_dev(), false, (5, 0)).unwrap()
        } else {
            super::repair_lost_tests::hurt(Volume::mount(dev, true, (5, 0)).unwrap(), &[hit])
        };
        assert_eq!(v.damaged_pending(), 1, "{what}");
        let batched = Durability::Batched {
            max_dirty_nodes: 1000,
        };
        assert_eq!(
            v.set_durability(batched),
            Ok(()),
            "{what}: nxfs mount fails"
        );
        let left = |v: &mut Volume<MemoryDisk>| {
            let marks = v.store.marks(FIRST_SUBVOL).into_iter();
            let mut left: Vec<Key> = marks
                .map(|i| Key::new(FIRST_SUBVOL, T_PENDING, i))
                .collect();
            for (id, flags) in v.subvol_entries().unwrap() {
                if flags & SUBVOL_DELETING != 0 {
                    left.push(Key::new(id, T_SUBVOL, 0));
                }
            }
            left
        };
        assert_eq!(left(&mut v), [mk], "{what}");
        assert_eq!(
            v.reclaim_pending(),
            Ok(false),
            "{what}: it would be tried forever"
        );
        let used = v.statfs().1;
        // New work and new files go on as ever.
        for i in 0..5u8 {
            let g = v.create(root, b"more", 0o644).unwrap();
            v.write_at(g, 0, &[i; 9000]).unwrap();
            assert_eq!(v.fsync(g), Ok(()), "{what}");
            v.unlink(root, b"more").unwrap();
            assert_eq!(v.sync(), Ok(()), "{what}");
        }
        assert_eq!(left(&mut v), [mk], "{what}");
        assert!(v.statfs().1 + 4 >= used, "{what}: its space was freed");
        let v = Volume::mount(v.unmount().unwrap(), false, (6, 0)).unwrap();
        assert_eq!(v.damaged_pending(), 1, "{what}: tried again at a mount");
        // A repair says so, and one that may rebuild the tree ends the work.
        let mut v = Volume::mount(v.into_dev(), false, (7, 0)).unwrap();
        let salvage = RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        };
        let log = v.repair(salvage).unwrap();
        if what == "inode" {
            // (Nobody knows whether it was a deleted one.)
            let told = alloc::format!("gone: inode {}, with 200 blocks", f.ino);
            assert!(log.lost.iter().any(|l| l.contains(&told)), "{log:#?}");
            assert!(log.after.ok(), "{log:#?}");
        }
        assert!(left(&mut v).is_empty(), "{what}: {log:#?}");
        if what == "file" {
            assert!(log.lost.is_empty() && log.after.ok(), "{what}: {log:#?}");
        }
    }
}

/// What a `Recording` device saw.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DevEv {
    Write(u64),
    Flush,
    Discard(u64, u64),
}

/// Records writes, flushes and discards; a discard zeroes its blocks, as
/// an overlay that drops its copy may expose stale or zero content.
#[derive(Clone)]
struct Recording {
    inner: MemoryDisk,
    log: alloc::rc::Rc<core::cell::RefCell<Vec<DevEv>>>,
}

impl crate::storage::BlockDevice for Recording {
    fn read_block(
        &self,
        b: u64,
        buf: &mut [u8; crate::storage::BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        self.inner.read_block(b, buf)
    }
    fn write_block(
        &mut self,
        b: u64,
        buf: &[u8; crate::storage::BLOCK_SIZE],
    ) -> core::result::Result<(), i32> {
        self.log.borrow_mut().push(DevEv::Write(b));
        self.inner.write_block(b, buf)
    }
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }
    fn flush(&mut self) -> core::result::Result<(), i32> {
        self.log.borrow_mut().push(DevEv::Flush);
        Ok(())
    }
    fn discard(&mut self, start: u64, count: u64) -> core::result::Result<(), i32> {
        self.log.borrow_mut().push(DevEv::Discard(start, count));
        for b in start..start + count {
            self.inner
                .write_block(b, &[0u8; crate::storage::BLOCK_SIZE])?;
        }
        Ok(())
    }
}

#[test]
fn large_write_then_append_fsync_io_is_bounded() {
    for locality in [false, true] {
        let log = alloc::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
        let dev = Recording {
            inner: MemoryDisk::new(65_536),
            log: log.clone(),
        };
        let mut v = Volume::format(dev, UUID, HKEY, (1000, 0)).unwrap();
        v.store.set_locality(locality);
        v.set_durability(Durability::Batched {
            max_dirty_nodes: 2048,
        })
        .unwrap();
        let root = v.root().unwrap();
        let large = v.create(root, b"large", 0o644).unwrap();
        let block = vec![0x5A; 1 << 20];
        for offset in (0..64 << 20).step_by(1 << 20) {
            v.write_at(large, offset, &block).unwrap();
        }
        v.fsync(large).unwrap();

        let append = v.create(root, b"append", 0o644).unwrap();
        let payload = [0xA5; crate::storage::BLOCK_SIZE];
        let mut per_fsync = Vec::new();
        for i in 0..200usize {
            v.write_at(
                append,
                i as u64 * crate::storage::BLOCK_SIZE as u64,
                &payload,
            )
            .unwrap();
            log.borrow_mut().clear();
            v.commit_batch().unwrap();
            let reclaim_steps = if v.reclaim_pending().unwrap() {
                v.reclaim(u64::MAX).unwrap()
            } else {
                0
            };
            let events = log.borrow();
            let writes = events
                .iter()
                .filter(|e| matches!(e, DevEv::Write(_)))
                .count();
            let flushes = events.iter().filter(|e| matches!(e, DevEv::Flush)).count();
            let discard_ranges = events
                .iter()
                .filter(|e| matches!(e, DevEv::Discard(..)))
                .count();
            let discarded_blocks: u64 = events
                .iter()
                .filter_map(|e| match e {
                    DevEv::Discard(_, blocks) => Some(*blocks),
                    _ => None,
                })
                .sum();
            per_fsync.push((
                writes,
                reclaim_steps,
                flushes,
                discard_ranges,
                discarded_blocks,
            ));
        }

        let max_writes = per_fsync.iter().map(|x| x.0).max().unwrap();
        let max_reclaim = per_fsync.iter().map(|x| x.1).max().unwrap();
        let max_flushes = per_fsync.iter().map(|x| x.2).max().unwrap();
        let max_discard_ranges = per_fsync.iter().map(|x| x.3).max().unwrap();
        let max_discarded: u64 = per_fsync.iter().map(|x| x.4).max().unwrap();
        let total_discarded: u64 = per_fsync.iter().map(|x| x.4).sum();
        std::println!(
            "BIG_IO_MEMORY locality={locality} fsyncs=200 max_writes={max_writes} \
             max_reclaim={max_reclaim} max_flushes={max_flushes} \
             max_discard_ranges={max_discard_ranges} max_discarded_blocks={max_discarded} \
             total_discarded_blocks={total_discarded}"
        );
        assert!(
            max_writes <= 32,
            "unexpected append commit writes: {max_writes}"
        );
        assert!(
            max_reclaim <= 1,
            "unexpected append reclaim work: {max_reclaim}"
        );
        assert!(
            max_flushes <= 2,
            "unexpected append flush count: {max_flushes}"
        );
        assert!(
            max_discard_ranges <= super::store::DISCARD_RANGES_PER_COMMIT,
            "discard cap exceeded: {max_discard_ranges}"
        );
    }
}

/// After each durable commit, the device is told which blocks
/// the commit freed. Discards come only after the commit-slot writes and
/// their flush, never name a label or slot block, and never anything still
/// referenced (the device zeroes discarded blocks, and every file and fsck
/// stay correct, also after remount). Batched: discards only at commits.
#[test]
fn freed_blocks_are_discarded_after_each_durable_commit() {
    for batched in [false, true] {
        let log = alloc::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
        let dev = Recording {
            inner: MemoryDisk::new(4096),
            log: log.clone(),
        };
        let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), 1024).unwrap();
        let total = v.store.data_end() + super::format::TAIL_BLOCKS;
        let fixed: Vec<u64> = super::format::label_blocks(total)
            .into_iter()
            .chain(
                (0..super::format::RING_SLOTS).flat_map(|s| super::format::slot_blocks(total, s)),
            )
            .collect();
        if batched {
            v.set_durability(Durability::Batched {
                max_dirty_nodes: 1 << 20,
            })
            .unwrap();
        }
        log.borrow_mut().clear();
        let root = v.root().unwrap();
        let mut keep = Vec::new();
        for i in 0..12u8 {
            let f = v
                .create(root, alloc::format!("f{i}").as_bytes(), 0o644)
                .unwrap();
            v.write_at(f, 0, &vec![i; 30_000]).unwrap();
            keep.push((i, f));
        }
        if batched {
            assert!(
                !log.borrow().iter().any(|e| matches!(e, DevEv::Discard(..))),
                "no discard inside a batch"
            );
            v.sync().unwrap();
        }
        for (i, f) in &keep {
            v.write_at(*f, 4096, &vec![i.wrapping_add(100); 8192])
                .unwrap(); // CoW
        }
        v.truncate(keep[0].1, 5000).unwrap();
        v.snapshot(b"s", true).unwrap();
        v.write_at(keep[1].1, 0, &[0xAA; 4096]).unwrap();
        v.unlink(root, b"f11").unwrap();
        v.sync().unwrap();
        let ev = log.borrow().clone();
        let discards: Vec<(u64, u64)> = ev
            .iter()
            .filter_map(|e| match e {
                DevEv::Discard(s, n) => Some((*s, *n)),
                _ => None,
            })
            .collect();
        assert!(
            !discards.is_empty(),
            "batched {batched}: freed blocks are discarded"
        );
        for (i, e) in ev.iter().enumerate() {
            if let DevEv::Discard(s, n) = e {
                assert!(*n > 0);
                assert!(
                    !fixed.iter().any(|b| *b >= *s && *b < s + n),
                    "a label or slot block discarded: {s}+{n}"
                );
                // The newest slot write before it, and a flush after that slot.
                let slot_at = ev[..i]
                    .iter()
                    .rposition(|x| matches!(x, DevEv::Write(b) if fixed.contains(b)))
                    .expect("a commit slot was written before the discard");
                assert!(
                    ev[slot_at..i].contains(&DevEv::Flush),
                    "the slot was flushed before the discard"
                );
            }
        }
        // Discarded blocks were really free: everything still reads back.
        let check_files = |v: &mut Volume<Recording>| {
            let root = v.root().unwrap();
            for (i, _) in &keep[..11] {
                let f = v.lookup(root, alloc::format!("f{i}").as_bytes()).unwrap();
                let a = v.getattr(f).unwrap();
                let mut b = vec![0u8; a.size as usize];
                v.read_at(f, 0, &mut b).unwrap();
                let mut want = vec![*i; 30_000];
                want[4096..4096 + 8192].fill(i.wrapping_add(100));
                if *i == 0 {
                    want.truncate(5000);
                }
                if *i == 1 {
                    want[..4096].fill(0xAA);
                }
                assert!(b == want, "file f{i}");
            }
            let r = v.check();
            assert!(r.ok(), "{:#?}", r.problems);
        };
        check_files(&mut v);
        let mut v = Volume::mount(v.unmount().unwrap(), false, (7000, 0)).unwrap();
        check_files(&mut v);
    }
}

/// Removing a *closed* empty
/// directory deleted only its inode item, so its extended attributes (and
/// an extent-backed value's blocks) and an empty continued hash item stayed
/// in the tree without an inode. rmdir and rename-over must leave nothing
/// of the directory behind, and give its space back.
#[test]
fn removing_a_closed_directory_with_xattrs_leaves_nothing_behind() {
    use super::format::{FIRST_SUBVOL, Key};
    for case in 0..3 {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        v.sync().unwrap();
        let base = v.statfs().1;
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        v.set_xattr(d, b"user.small", b"inline value", 0).unwrap();
        v.set_xattr(d, b"user.blob", &vec![0xAB; 8192], 0).unwrap();
        if case == 2 {
            // Entries in one collision chain, then removed: the chain's
            // continued items may stay, empty.
            v.set_hash_mask_for_tests(0);
            for i in 0..120 {
                let n = alloc::format!("chained-name-{i:03}-{}", "y".repeat(i % 40));
                v.create(d, n.as_bytes(), 0o644).unwrap();
            }
            for i in 0..120 {
                let n = alloc::format!("chained-name-{i:03}-{}", "y".repeat(i % 40));
                v.unlink(d, n.as_bytes()).unwrap();
            }
            v.set_hash_mask_for_tests(u64::MAX);
            let hash_items = v
                .store
                .range(
                    FIRST_SUBVOL,
                    Key::new(d.ino, super::format::T_DIR_HASH, 0),
                    Key::new(d.ino, super::format::T_DIR_HASH + 1, 0),
                    usize::MAX,
                )
                .unwrap();
            assert!(!hash_items.is_empty(), "an empty continued hash item stays");
        }
        let ino = d.ino;
        if case == 1 {
            let a = v.mkdir(root, b"a", 0o755).unwrap();
            v.rename(root, b"a", root, b"d", 0).unwrap();
            v.rmdir(root, b"d").unwrap();
            let _ = a;
        } else {
            v.rmdir(root, b"d").unwrap();
        }
        v.sync().unwrap();
        let left = v
            .store
            .range(
                FIRST_SUBVOL,
                Key::new(ino, 0, 0),
                Key::new(ino + 1, 0, 0),
                usize::MAX,
            )
            .unwrap();
        assert!(
            left.is_empty(),
            "case {case}: items of removed directory {ino} remain: {:?}",
            left.iter()
                .map(|(k, _)| (k.ty, k.offset))
                .collect::<Vec<_>>()
        );
        let r = v.check();
        assert!(r.ok(), "case {case}: {:#?}", r.problems);
        assert!(r.pending.is_empty(), "case {case}: {:?}", r.pending);
        assert!(
            v.statfs().1 <= base + 4,
            "case {case}: space not returned ({} used, {base} before)",
            v.statfs().1
        );
        let mut v = remount(v);
        clean(&mut v);
    }
}

/// `MemoryDisk` records discards only when asked: the log grew with every
/// freeing commit, and a clone's first append reallocated it
/// whole, which NexOS's heap measurements counted as the volume's.
#[test]
fn memory_disk_records_discards_only_when_asked() {
    // None: a plain `MemoryDisk::new`, never told either way.
    for setting in [None, Some(false), Some(true)] {
        let record = setting == Some(true);
        let mut dev = MemoryDisk::new(4096);
        if let Some(on) = setting {
            dev.record_discards(on);
        }
        let mut v = Volume::format_with(dev, UUID, HKEY, (1000, 0), 1024).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"f", 0o644).unwrap();
        v.write_at(f, 0, &vec![1u8; 64 * 1024]).unwrap();
        v.unlink(root, b"f").unwrap();
        let dev = v.unmount().unwrap();
        assert_eq!(!dev.discard_log.is_empty(), record, "setting {setting:?}");
    }
}

#[test]
fn setgid_directory_inheritance_and_normal_dirs() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();

    // Parent directory owned by (0, 65533) with S_ISGID (02755).
    v.set_creator(0, 65533);
    let sgid_parent = v.mkdir(root, b"sgid-parent", 0o2755).unwrap();
    let pa = v.getattr(sgid_parent).unwrap();
    assert_eq!((pa.uid, pa.gid, pa.mode & 0o7777), (0, 65533, 0o2755));

    // Switch creator to (65534, 65534) as FUSE does via with_creator().
    v.set_creator(65534, 65534);
    let child_file = v.create(sgid_parent, b"file", 0o644).unwrap();
    let cf = v.getattr(child_file).unwrap();
    assert_eq!(
        (cf.uid, cf.gid, cf.mode),
        (65534, 65533, S_IFREG | 0o644),
        "regular child inherits parent gid without setting S_ISGID"
    );

    // Mask permission bits (e.g. umask 0o027 -> 0o750) while inheriting S_ISGID.
    let child_dir = v.mkdir(sgid_parent, b"sub", 0o750).unwrap();
    let cd = v.getattr(child_dir).unwrap();
    assert_eq!(
        (cd.uid, cd.gid, cd.mode),
        (65534, 65533, S_IFDIR | 0o2750),
        "child directory inherits parent gid and S_ISGID"
    );

    // Nested directory and special files keep propagating gid (and S_ISGID for dirs).
    v.set_creator(65532, 65532);
    let nested_dir = v.mkdir(child_dir, b"deep", 0o755).unwrap();
    let nd = v.getattr(nested_dir).unwrap();
    assert_eq!((nd.uid, nd.gid, nd.mode), (65532, 65533, S_IFDIR | 0o2755));
    let sym = v.symlink(sgid_parent, b"sym", b"file").unwrap();
    assert_eq!(
        (v.getattr(sym).unwrap().uid, v.getattr(sym).unwrap().gid),
        (65532, 65533)
    );
    let fifo = v.mknod(sgid_parent, b"fifo", S_IFIFO | 0o640, 0).unwrap();
    assert_eq!(
        (
            v.getattr(fifo).unwrap().uid,
            v.getattr(fifo).unwrap().gid,
            v.getattr(fifo).unwrap().mode
        ),
        (65532, 65533, S_IFIFO | 0o640)
    );

    // Parent S_ISUID / S_ISVTX bits must not be copied onto children.
    v.set_creator(0, 65533);
    let multi_special = v.mkdir(root, b"all-special", 0o7755).unwrap();
    v.set_creator(65534, 65534);
    let reg2 = v.create(multi_special, b"reg2", 0o644).unwrap();
    let sub2 = v.mkdir(multi_special, b"sub2", 0o755).unwrap();
    assert_eq!(v.getattr(reg2).unwrap().mode & 0o7777, 0o644);
    assert_eq!(v.getattr(sub2).unwrap().mode & 0o7777, 0o2755);

    // Normal parent without S_ISGID preserves creator gid and does not set S_ISGID.
    v.set_creator(0, 65533);
    let normal_parent = v.mkdir(root, b"normal-parent", 0o755).unwrap();
    v.set_creator(65534, 65534);
    let norm_file = v.create(normal_parent, b"f", 0o644).unwrap();
    let norm_sub = v.mkdir(normal_parent, b"d", 0o755).unwrap();
    assert_eq!(
        (
            v.getattr(norm_file).unwrap().uid,
            v.getattr(norm_file).unwrap().gid,
            v.getattr(norm_file).unwrap().mode
        ),
        (65534, 65534, S_IFREG | 0o644)
    );
    assert_eq!(
        (
            v.getattr(norm_sub).unwrap().uid,
            v.getattr(norm_sub).unwrap().gid,
            v.getattr(norm_sub).unwrap().mode
        ),
        (65534, 65534, S_IFDIR | 0o755)
    );

    clean(&mut v);
    let mut v = remount(v);
    clean(&mut v);
    assert_eq!(v.getattr(child_dir).unwrap().gid, 65533);
    assert_eq!(v.getattr(child_dir).unwrap().mode, S_IFDIR | 0o2750);
}

#[test]
fn readdir_same_dir_rename_does_not_livelock_across_batch_sizes() {
    for batch_size in [1usize, 2, 7, 64] {
        let mut v = vol(4096, 1024);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"d", 0o755).unwrap();
        let mut expected = BTreeMap::new();
        for i in 0..17u8 {
            let name = format!("f{i:02}").into_bytes();
            let ino = v.create(d, &name, 0o644).unwrap();
            expected.insert(ino.ino, format!("r{i:02}").into_bytes());
        }
        let next_before = v.getattr(d).unwrap().next_index;

        let mut cookie = 0u64;
        let mut seen_inos = Vec::new();
        let mut steps = 0usize;
        loop {
            steps += 1;
            assert!(
                steps <= 64,
                "readdir + same-dir rename livelocked (batch={batch_size})"
            );
            let ents = v.readdir(d, cookie, batch_size).unwrap();
            if ents.is_empty() {
                break;
            }
            for e in &ents {
                seen_inos.push(e.ino);
                let new_name = expected.get(&e.ino).unwrap().clone();
                v.rename(d, &e.name, d, &new_name, 0).unwrap();
                cookie = e.next;
            }
        }
        seen_inos.sort_unstable();
        let mut exp_inos: Vec<u64> = expected.keys().copied().collect();
        exp_inos.sort_unstable();
        assert_eq!(
            seen_inos, exp_inos,
            "batch={batch_size} skipped or duplicated entries"
        );
        assert_eq!(
            v.getattr(d).unwrap().next_index,
            next_before,
            "same-dir rename must not allocate new directory index"
        );
        clean(&mut v);
    }
}

#[test]
fn readdir_same_dir_overwrite_and_exchange_preserve_cookies() {
    // Overwriting rename inside the same directory: the target name keeps its index, the source's
    // is retired. The listing has seen "n0" before the call and must still meet "n5".
    for batch_size in [1usize, 3, 16] {
        let mut v = vol(4096, 1024);
        v.set_hash_mask_for_tests(0);
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"ow", 0o755).unwrap();
        let mut files = Vec::new();
        for i in 0..6u8 {
            let name = format!("n{i}").into_bytes();
            files.push((name.clone(), v.create(d, &name, 0o644).unwrap()));
        }
        let ents0 = v.readdir(d, 0, batch_size).unwrap();
        assert!(!ents0.is_empty());
        let first = &ents0[0];
        let first_idx = first.next - 1;
        // Overwrite an unvisited tail entry n5 with first entry's inode while iterating.
        let victim_name = b"n5";
        let victim_idx = v
            .readdir(d, 0, 16)
            .unwrap()
            .into_iter()
            .find(|e| e.name == victim_name)
            .unwrap()
            .next
            - 1;
        v.rename(d, &first.name, d, victim_name, 0).unwrap();
        let mut cookie = first.next;
        let mut rest = Vec::new();
        loop {
            let chunk = v.readdir(d, cookie, batch_size).unwrap();
            if chunk.is_empty() {
                break;
            }
            for e in &chunk {
                rest.push((e.name.clone(), e.ino, e.next - 1));
                cookie = e.next;
            }
        }
        let names: Vec<_> = rest.iter().map(|(n, ..)| n.as_slice()).collect();
        assert_eq!(names, [b"n1", b"n2", b"n3", b"n4", b"n5"]);
        assert_eq!((rest[4].1, rest[4].2), (files[0].1.ino, victim_idx));
        // Neither index is used again by a later creation.
        let next_before = v.getattr(d).unwrap().next_index;
        let fresh = v.create(d, b"fresh", 0o644).unwrap();
        let fresh_idx = v
            .readdir(d, 0, 16)
            .unwrap()
            .into_iter()
            .find(|e| e.ino == fresh.ino)
            .unwrap()
            .next
            - 1;
        assert!(fresh_idx >= next_before && fresh_idx > victim_idx && fresh_idx > first_idx);
        clean(&mut v);
    }

    // Same-directory RENAME_EXCHANGE: each name keeps its index and gets the other inode,
    // across collision chains and long names (INODE_EXTREF paths), with zero new index allocations.
    for batch_size in [1usize, 4, 32] {
        let mut v = vol(4096, 1024);
        v.set_hash_mask_for_tests(0); // Force hash collision chains on T_DIR_HASH.
        let root = v.root().unwrap();
        let d = v.mkdir(root, b"ex", 0o755).unwrap();
        let a_name = vec![b'a'; 200];
        let b_name = vec![b'b'; 200];
        let a = v.create(d, &a_name, 0o644).unwrap();
        let b = v.create(d, &b_name, 0o644).unwrap();
        let c = v.create(d, b"c", 0o644).unwrap();
        let initial = v.readdir(d, 0, 32).unwrap();
        let a_idx = initial[0].next - 1;
        let b_idx = initial[1].next - 1;
        let next_before = v.getattr(d).unwrap().next_index;

        let page1 = v.readdir(d, 0, batch_size).unwrap();
        v.rename(d, &a_name, d, &b_name, RENAME_EXCHANGE).unwrap();
        assert_eq!(v.getattr(d).unwrap().next_index, next_before);

        let after = v.readdir(d, 0, 32).unwrap();
        assert_eq!(after.len(), 3);
        assert_eq!(
            (after[0].ino, after[0].next - 1, after[0].name.as_slice()),
            (b.ino, a_idx, a_name.as_slice())
        );
        assert_eq!(
            (after[1].ino, after[1].next - 1, after[1].name.as_slice()),
            (a.ino, b_idx, b_name.as_slice())
        );
        assert_eq!(after[2].ino, c.ino);

        let mut cookie = page1.last().unwrap().next;
        let mut names: Vec<_> = page1.iter().map(|e| e.name.clone()).collect();
        loop {
            let chunk = v.readdir(d, cookie, batch_size).unwrap();
            if chunk.is_empty() {
                break;
            }
            for e in &chunk {
                names.push(e.name.clone());
                cookie = e.next;
            }
        }
        assert_eq!(names, [a_name.clone(), b_name.clone(), b"c".to_vec()]);
        assert_eq!(v.lookup(d, &a_name).unwrap().ino, b.ino);
        assert_eq!(v.lookup(d, &b_name).unwrap().ino, a.ino);
        clean(&mut v);
    }
}

/// A file that is replaced again and again by a rename, as programs save their
/// files, keeps its place in the listing, also if it comes from another directory.
#[test]
fn a_replaced_name_keeps_its_place_in_the_listing() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let (d, other) = (
        v.mkdir(root, b"d", 0o755).unwrap(),
        v.mkdir(root, b"other", 0o755).unwrap(),
    );
    for name in [&b"first"[..], b"target", b"last"] {
        v.create(d, name, 0o644).unwrap();
    }
    let place = |v: &mut Volume<MemoryDisk>| {
        let all = v.readdir(d, 0, 16).unwrap();
        assert_eq!(all.len(), 3);
        all.into_iter().find(|e| e.name == b"target").unwrap()
    };
    let before = place(&mut v).next;
    for from in [d, other, d, other] {
        let new = v.create(from, b"new", 0o644).unwrap();
        v.rename(from, b"new", d, b"target", 0).unwrap();
        let now = place(&mut v);
        assert_eq!((now.next, now.ino), (before, new.ino));
        clean(&mut v);
    }
    // The same with an empty directory as the target.
    v.mkdir(d, b"dir", 0o755).unwrap();
    let at = |v: &mut Volume<MemoryDisk>| v.readdir(d, 0, 16).unwrap()[3].next;
    let before = at(&mut v);
    v.mkdir(other, b"new", 0o755).unwrap();
    v.rename(other, b"new", d, b"dir", 0).unwrap();
    assert_eq!(at(&mut v), before);
    clean(&mut v);
}

/// `remount` of a volume that is writable already changes nothing, also while a
/// batch is open.
#[test]
fn remount_of_a_writable_volume_keeps_the_open_batch() {
    let mut v = batched_volume();
    let root = v.root().unwrap();
    v.create(root, b"f", 0o644).unwrap();
    assert!(v.batch_pending());
    v.remount(false, (3000, 0)).unwrap();
    assert!(v.batch_pending());
    v.remount(true, (3001, 0)).unwrap();
    assert!(!v.batch_pending());
    v.remount(false, (3002, 0)).unwrap();
    v.lookup(root, b"f").unwrap();
    clean(&mut v);
}

#[test]
fn atime_policies_and_transaction_counts() {
    // 1. Relatime: first read after create/write updates atime (leaving mtime/ctime unchanged);
    //    subsequent reads within 24h incur 0 txns; already-recent atime (> mtime,ctime) incurs 0 txns
    //    even on first read; >= 86400s triggers 1 update.
    let v = vol(4096, 1024);
    let dev = v.unmount().unwrap();
    let rel_opts = MountOptions {
        atime: AtimeMode::Relatime,
        no_dir_atime: false,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (1000, 0), &rel_opts).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"rel", 0o644).unwrap();
    v.write_at(f, 0, b"hello").unwrap();
    let created = v.getattr(f).unwrap();
    assert_eq!(created.atime, (1000, 0));

    v.set_now((1010, 0)).unwrap();
    let tx0 = v.store.txn_gen();
    let mut buf = [0u8; 8];
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert_eq!(
        v.store.txn_gen(),
        tx0 + 1,
        "first relatime read commits 1 txn"
    );
    let after1 = v.getattr(f).unwrap();
    assert_eq!(after1.atime, (1010, 0));
    assert_eq!(after1.mtime, created.mtime);
    assert_eq!(after1.ctime, created.ctime);

    // Subsequent read within 24h when atime > mtime and atime > ctime: 0 txns.
    v.set_now((1020, 0)).unwrap();
    let tx1 = v.store.txn_gen();
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert_eq!(
        v.store.txn_gen(),
        tx1,
        "subsequent relatime read must commit 0 txns"
    );
    assert_eq!(v.getattr(f).unwrap().atime, (1010, 0));

    // File with pre-advanced recent atime (> mtime, ctime) incurs 0 txns even on first read.
    let recent = v.create(root, b"recent", 0o644).unwrap();
    v.write_at(recent, 0, b"abc").unwrap();
    v.set_now((1020, 0)).unwrap();
    v.setattr(recent, None, None, None, Some((1050, 0)), None)
        .unwrap();
    v.set_now((1060, 0)).unwrap();
    let tx_recent = v.store.txn_gen();
    assert_eq!(v.read_at(recent, 0, &mut buf).unwrap(), 3);
    assert_eq!(
        v.store.txn_gen(),
        tx_recent,
        "already-recent atime must commit 0 txns"
    );
    assert_eq!(v.getattr(recent).unwrap().atime, (1050, 0));

    // >= 24 hours later triggers relatime update again.
    v.set_now((1010 + 86_400, 0)).unwrap();
    let tx2 = v.store.txn_gen();
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert_eq!(v.store.txn_gen(), tx2 + 1);
    assert_eq!(v.getattr(f).unwrap().atime, (1010 + 86_400, 0));

    // 2. NoAtime: never updates atime on read_at or readdir.
    let dev = v.unmount().unwrap();
    let noatime_opts = MountOptions {
        atime: AtimeMode::NoAtime,
        no_dir_atime: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (200_000, 0), &noatime_opts).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"rel").unwrap();
    let tx_no = v.store.txn_gen();
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    let _ = v.readdir(root, 0, 64).unwrap();
    assert_eq!(
        v.store.txn_gen(),
        tx_no,
        "noatime commits 0 txns on read/readdir"
    );
    assert_eq!(v.getattr(f).unwrap().atime, (1010 + 86_400, 0));

    // 3. NoDirAtime + Relatime/StrictAtime: directory atime suppressed, file atime updated.
    let dev = v.unmount().unwrap();
    let nodir_opts = MountOptions {
        atime: AtimeMode::StrictAtime,
        no_dir_atime: true,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (300_000, 0), &nodir_opts).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"rel").unwrap();
    let root_atime_before = v.getattr(root).unwrap().atime;
    let _ = v.readdir(root, 0, 64).unwrap();
    assert_eq!(v.getattr(root).unwrap().atime, root_atime_before);
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert_eq!(v.getattr(f).unwrap().atime, (300_000, 0));
    v.set_now((300_005, 0)).unwrap();
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert_eq!(v.getattr(f).unwrap().atime, (300_005, 0));

    // 4. StrictAtime with diratime enabled + pagination: only 1 txn across paginated readdir.
    let dev = v.unmount().unwrap();
    let strict_opts = MountOptions {
        atime: AtimeMode::StrictAtime,
        no_dir_atime: false,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (400_000, 0), &strict_opts).unwrap();
    let root = v.root().unwrap();
    let tx_dir = v.store.txn_gen();
    let p1 = v.readdir(root, 0, 1).unwrap();
    let _ = v.readdir(root, p1[0].next, 10).unwrap();
    assert_eq!(
        v.store.txn_gen(),
        tx_dir + 1,
        "paginated readdir commits at most 1 dir atime txn"
    );
    assert_eq!(v.getattr(root).unwrap().atime, (400_000, 0));

    // 5. Read-only snapshot, read_in queries, read-only subvolume, and RO mount never write atime.
    let snap_ro = v.snapshot(b"snap_ro", true).unwrap();
    let snap_f = v.lookup_in(snap_ro, root, b"rel").unwrap();
    let snap_atime_before = v.getattr_in(snap_ro, snap_f).unwrap().atime;
    v.set_now((500_000, 0)).unwrap();
    let tx_ro_in = v.store.txn_gen();
    assert_eq!(v.read_at_in(snap_ro, snap_f, 0, &mut buf).unwrap(), 5);
    let _ = v.readdir_in(snap_ro, root, 0, 64).unwrap();
    assert_eq!(
        v.store.txn_gen(),
        tx_ro_in,
        "read_in snapshot must commit 0 txns"
    );
    assert_eq!(
        v.getattr_in(snap_ro, snap_f).unwrap().atime,
        snap_atime_before
    );

    // Select the read-only subvolume directly (`sv_read_only == true`).
    v.select_subvol(snap_ro).unwrap();
    v.set_now((600_000, 0)).unwrap();
    let tx_sv_ro = v.store.txn_gen();
    assert_eq!(v.read_at(snap_f, 0, &mut buf).unwrap(), 5);
    let _ = v.readdir(root, 0, 64).unwrap();
    assert_eq!(
        v.store.txn_gen(),
        tx_sv_ro,
        "read-only subvolume must commit 0 txns"
    );
    assert_eq!(v.getattr(snap_f).unwrap().atime, snap_atime_before);

    // Read-only device mount under StrictAtime must commit 0 txns.
    let dev = v.unmount().unwrap();
    let mut v_ro = Volume::mount_with(dev, true, (700_000, 0), &strict_opts).unwrap();
    let root_ro = v_ro.root().unwrap();
    let f_ro = v_ro.lookup(root_ro, b"rel").unwrap();
    let tx_dev_ro = v_ro.store.txn_gen();
    assert_eq!(v_ro.read_at(f_ro, 0, &mut buf).unwrap(), 5);
    let _ = v_ro.readdir(root_ro, 0, 64).unwrap();
    assert_eq!(
        v_ro.store.txn_gen(),
        tx_dev_ro,
        "RO mount must commit 0 txns"
    );
    clean(&mut v_ro);
}

#[test]
fn relatime_updates_negative_atime_with_signed_order() {
    let mut v = vol(4096, 1024);
    v.set_now((10, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"negative", 0o644).unwrap();
    v.write_at(f, 0, b"data").unwrap();
    v.setattr(
        f,
        None,
        None,
        None,
        Some((-1i64 as u64, 500_000_000)),
        Some((1, 0)),
    )
    .unwrap();
    let dev = v.unmount().unwrap();
    let opts = MountOptions {
        atime: AtimeMode::Relatime,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (20, 0), &opts).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"negative").unwrap();
    let mut b = [0u8; 4];
    assert_eq!(v.read_at(f, 0, &mut b).unwrap(), 4);
    assert_eq!(v.getattr(f).unwrap().atime, (20, 0));
}

#[test]
fn negative_setattr_times_survive_remount() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"1960", 0o644).unwrap();
    let atime = (-315_619_200i64 as u64, 123_456_789);
    let mtime = (-315_619_199i64 as u64, 987_654_321);
    v.setattr(f, None, None, None, Some(atime), Some(mtime))
        .unwrap();
    let dev = v.unmount().unwrap();
    let mut v = Volume::mount(dev, false, (200, 0)).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"1960").unwrap();
    let got = v.getattr(f).unwrap();
    assert_eq!(got.atime, atime);
    assert_eq!(got.mtime, mtime);
}

#[test]
fn parent_of_tracks_directory_renames_and_root() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    assert_eq!(v.parent_of(root).unwrap(), root);

    let a = v.mkdir(root, b"a", 0o755).unwrap();
    let b = v.mkdir(root, b"b", 0o755).unwrap();
    let child = v.mkdir(a, b"child", 0o755).unwrap();
    assert_eq!(v.parent_of(child).unwrap(), a);
    assert_eq!(v.parent_of(a).unwrap(), root);

    v.rename(a, b"child", b, b"moved", 0).unwrap();
    assert_eq!(v.parent_of(child).unwrap(), b);

    let stale = InodeRef {
        ino: child.ino,
        generation: child.generation.wrapping_add(1),
    };
    assert_eq!(v.parent_of(stale), Err(NxfsError::Stale));
}

#[test]
fn mknod_chr_null_chmod_persists() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let null_rdev = (1u64 << 8) | 3;
    let c = v.mknod(root, b"null", S_IFCHR | 0o600, null_rdev).unwrap();
    v.setattr(c, Some(0o666), None, None, None, None).unwrap();
    let a = v.getattr(c).unwrap();
    assert_eq!(a.mode & S_IFMT, S_IFCHR);
    assert_eq!(a.mode & 0o7777, 0o666);
    assert_eq!(a.rdev, null_rdev);

    clean(&mut v);
    let mut v = remount(v);
    let a2 = v.getattr(c).unwrap();
    assert_eq!(a2.mode & S_IFMT, S_IFCHR);
    assert_eq!(a2.mode & 0o7777, 0o666);
    assert_eq!(a2.rdev, null_rdev);
    clean(&mut v);
}

#[test]
fn small_append_flush_count_reflects_per_call_durability() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"append.bin", 0o644).unwrap();
    let mut dev = v.unmount().unwrap();
    let flushes_before = dev.flush_count;
    let mut v = Volume::mount(dev, false, (1000, 0)).unwrap();
    let tx_before = v.store.txn_gen();

    let payload = [0x41u8; 4];
    for step in 0..500u64 {
        assert_eq!(v.write_at(f, step * 4, &payload).unwrap(), 4);
    }
    let tx_delta = v.store.txn_gen() - tx_before;
    assert_eq!(v.getattr(f).unwrap().size, 2000);
    clean(&mut v);
    dev = v.unmount().unwrap();
    let flush_delta = dev.flush_count - flushes_before;
    // PerCall commits once per write_at (500 txns) and issues 2 flushes per transaction
    // in Store::commit_taken + write_slot (1000 flushes during the 500 writes + any mount txn).
    assert_eq!(tx_delta, 500);
    assert!(
        flush_delta >= 1000,
        "expected >=1000 flushes, got {flush_delta}"
    );
}

// Under NoAtime (the library default,
// used by nex-os) read_at and readdir make no atime lookup and commit no
// transaction; Relatime still looks the inode up, so the counter is live.
#[test]
fn noatime_read_and_readdir_do_no_atime_lookup_or_txn() {
    let mut v = vol(4096, 1024);
    assert_eq!(v.atime_mode(), AtimeMode::NoAtime);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.write_at(f, 0, b"hello").unwrap();
    v.set_now((5_000_000, 0)).unwrap();
    let tx = v.store.txn_gen();
    let mut buf = [0u8; 8];
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert!(!v.readdir(root, 0, 100).unwrap().is_empty());
    assert_eq!(v.atime_lookups, 0, "NoAtime must not look the inode up");
    assert_eq!(v.store.txn_gen(), tx, "NoAtime must not commit");

    let dev = v.unmount().unwrap();
    let rel = MountOptions {
        atime: AtimeMode::Relatime,
        ..MountOptions::default()
    };
    let mut v = Volume::mount_with(dev, false, (5_000_000, 0), &rel).unwrap();
    let root = v.root().unwrap();
    let f = v.lookup(root, b"f").unwrap();
    assert_eq!(v.read_at(f, 0, &mut buf).unwrap(), 5);
    assert!(v.atime_lookups > 0, "Relatime looks the inode up");
}

#[test]
fn damaged_node_paths_resolve_in_their_own_tree() {
    // A leaf shared by a snapshot and the live subvolume: each tree's
    // report must name the path as that tree sees it.
    let mut v = vol(65_536, 256);
    let root = v.root().unwrap();
    let a = v.mkdir(root, b"a", 0o755).unwrap();
    let mut files = Vec::new();
    for i in 0..600usize {
        files.push(
            v.create(a, format!("f{i:04}").as_bytes(), 0o644)
                .unwrap()
                .ino,
        );
    }
    v.sync().unwrap();
    let snap = v.snapshot(b"snap", true).unwrap();
    v.rename(root, b"a", root, b"b", 0).unwrap();
    v.sync().unwrap();
    // The last leaf holding file inodes but not the directory's.
    let mut target = None;
    v.store
        .walk(snap, &mut |block, node| {
            if let super::node::Body::Leaf(items) = &node.body {
                let inos: Vec<u64> = items
                    .iter()
                    .filter(|(k, _)| k.ty == T_INODE)
                    .map(|(k, _)| k.objectid)
                    .collect();
                if !inos.is_empty() && !inos.contains(&a.ino) {
                    target = Some((block, inos));
                }
            }
            Ok(())
        })
        .unwrap();
    let (block, inos) = target.unwrap();
    let ino = *inos.iter().find(|i| files.contains(i)).unwrap();
    let name = format!("f{:04}", files.iter().position(|f| *f == ino).unwrap());
    let mut dev = v.unmount().unwrap();
    let mut b = [0u8; BLOCK];
    dev.read_block(block, &mut b).unwrap();
    b[100] ^= 0x5a;
    dev.write_block(block, &b).unwrap();
    let mut v = Volume::mount(dev, true, (9000, 0)).unwrap();
    let r = v.check();
    let line = |tree: u64| {
        r.problems
            .iter()
            .find(|p| {
                p.starts_with(&format!(
                    "tree {tree}: damaged node {block} affects inode {ino} "
                ))
            })
            .cloned()
    };
    let snap_line = line(snap).unwrap_or_else(|| panic!("{:#?}", r.problems));
    assert!(snap_line.contains(&format!("(/a/{name})")), "{snap_line}");
    if let Some(live) = line(FIRST_SUBVOL) {
        assert!(live.contains(&format!("(/b/{name})")), "{live}");
    }
}

#[test]
fn same_dir_rename_of_hard_links_in_inode_ref_and_extref() {
    // Same-directory rename takes a one-read path for names in the
    // parent's INODE_REF item and falls back for INODE_EXTREF names or an
    // item that would overflow; every case must leave a consistent volume.
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"links", 0o755).unwrap();
    let f = v.create(d, b"f", 0o644).unwrap();
    let names: Vec<Vec<u8>> = (0..24u8)
        .map(|i| {
            let mut n = vec![b'a' + (i % 26); 180];
            n.push(b'0' + i / 10);
            n.push(b'0' + i % 10);
            n
        })
        .collect();
    for n in &names {
        v.link(f, d, n).unwrap();
    }
    use super::format::{FIRST_SUBVOL, Key, T_INODE_EXTREF};
    let ext = v
        .store
        .range(
            FIRST_SUBVOL,
            Key::new(f.ino, T_INODE_EXTREF, 0),
            Key::new(f.ino, T_INODE_EXTREF + 1, 0),
            usize::MAX,
        )
        .unwrap();
    assert!(!ext.is_empty(), "test needs names stored in INODE_EXTREF");
    // Rename every link (both storage kinds), one to a much longer name.
    for (i, n) in names.iter().enumerate() {
        let mut new = n.clone();
        new[0] = b'z';
        if i == 0 {
            new.extend_from_slice(&[b'L'; 60]);
        }
        v.rename(d, n, d, &new, 0).unwrap();
        assert_eq!(v.lookup(d, &new).unwrap().ino, f.ino);
        assert!(v.lookup(d, n).is_err());
    }
    v.rename(d, b"f", d, b"g", 0).unwrap();
    assert_eq!(v.lookup(d, b"g").unwrap().ino, f.ino);
    assert_eq!(v.getattr(f).unwrap().nlink, names.len() as u32 + 1);
    clean(&mut v);
}

/// `SetAttr::ctime` (a frontend whose kernel keeps the change time) is
/// stored as given; without it ctime is the volume's clock. Invalid times
/// are refused before anything changes.
#[test]
fn setattr_with_stores_a_given_ctime() {
    let mut v = vol(2048, 1024);
    let root = v.root().unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_now((5000, 7)).unwrap();
    let given = SetAttr {
        mtime: Some((4000, 1)),
        ctime: Some((4001, 2)),
        ..SetAttr::default()
    };
    let i = v.setattr_with(f, &given).unwrap();
    assert_eq!((i.mtime, i.ctime), ((4000, 1), (4001, 2)));
    let i = v.truncate_setattr(f, 10, &given).unwrap();
    assert_eq!((i.size, i.ctime), (10, (4001, 2)));
    let i = v.setattr(f, Some(0o600), None, None, None, None).unwrap();
    assert_eq!((i.ctime, i.mtime), ((5000, 7), (4000, 1)));
    let bad = SetAttr {
        ctime: Some((1, 1_000_000_000)),
        ..SetAttr::default()
    };
    assert_eq!(v.setattr_with(f, &bad), Err(NxfsError::Invalid));
    assert_eq!(v.getattr(f).unwrap().ctime, (5000, 7));
    clean(&mut v);
}

/// A client that keeps file times itself: the times of a new file stay
/// until it sends others; every other write still sets them.
#[test]
fn cached_writes_leave_the_times_of_a_new_file() {
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    v.set_now((5000, 1)).unwrap();
    let f = v.create(root, b"f", 0o644).unwrap();
    v.set_now((5000, 9)).unwrap();
    v.set_client_keeps_times(true);
    v.write_at(f, 0, &[1; 10]).unwrap();
    v.write_at(f, 0, &[1; 3 * BLOCK]).unwrap();
    let i = v.getattr(f).unwrap();
    assert_eq!((i.mtime, i.ctime), ((5000, 1), (5000, 1)));
    // Times the client sent: from here on a write sets them again.
    v.setattr(f, None, None, None, None, Some((5000, 5)))
        .unwrap();
    v.set_now((5001, 0)).unwrap();
    v.write_at(f, 0, &[2; 10]).unwrap();
    assert_eq!(v.getattr(f).unwrap().mtime, (5001, 0));
    v.set_client_keeps_times(false);
    let g = v.create(root, b"g", 0o644).unwrap();
    v.set_now((5002, 0)).unwrap();
    v.write_at(g, 0, &[1; 10]).unwrap();
    assert_eq!(v.getattr(g).unwrap().mtime, (5002, 0));
}

/// The same in an encrypted subvolume, which has a write path of its own.
#[test]
fn cached_writes_leave_the_times_of_a_new_encrypted_file() {
    let mut f = super::crypt_repair_tests::fixture(4);
    f.v.select_subvol(f.enc).unwrap();
    let v = &mut f.v;
    let root = v.root().unwrap();
    for (n, len) in [100usize, 5000, 36_864, 100_001].into_iter().enumerate() {
        v.set_now((9000, 1)).unwrap();
        let f = v
            .create(root, alloc::format!("t{n}").as_bytes(), 0o644)
            .unwrap();
        v.set_now((9100, 0)).unwrap();
        v.set_client_keeps_times(true);
        v.write_at(f, 0, &vec![1; len]).unwrap();
        let i = v.getattr(f).unwrap();
        assert_eq!((i.mtime, i.ctime), ((9000, 1), (9000, 1)), "{len}");
        v.set_client_keeps_times(false);
        v.write_at(f, 0, &vec![2; len]).unwrap();
        assert_eq!(v.getattr(f).unwrap().mtime, (9100, 0), "{len}");
    }
}

/// A damaged data block is reported with every file that has it, in the
/// snapshots too, by path.
#[test]
fn fsck_names_the_files_of_a_damaged_block() {
    use super::format::*;
    let mut v = vol(4096, 1024);
    let root = v.root().unwrap();
    let d = v.mkdir(root, b"dir", 0o755).unwrap();
    let e = v.mkdir(d, b"inner", 0o755).unwrap();
    let f = v.create(e, b"photo.jpg", 0o644).unwrap();
    v.write_at(f, 0, &[1u8; 40_000]).unwrap();
    let g = v.create(root, b"fine", 0o644).unwrap();
    v.write_at(g, 0, &[2u8; 40_000]).unwrap();
    let snap = v.snapshot(b"before", true).unwrap();
    let from = Key::new(f.ino, T_EXTENT_DATA, 0);
    let (_, val) = v.store.seek_ge(SV, &from).unwrap().unwrap();
    let at = FileExtent::decode(&val).unwrap().disk_start;
    clean(&mut v);
    for b in [at + 1, at + 3] {
        let mut blk = [0u8; BLOCK];
        crate::storage::BlockDevice::read_block(&v.store.dev, b, &mut blk).unwrap();
        blk[100] ^= 1;
        crate::storage::BlockDevice::write_block(&mut v.store.dev, b, &blk).unwrap();
    }
    let r = v.check();
    assert_eq!(r.problems.len(), 2, "{:#?}", r.problems);
    let want = [FIRST_SUBVOL, snap]
        .map(|s| alloc::format!("damaged file: /dir/inner/photo.jpg (subvolume {s}, 2 blocks)"));
    assert_eq!(r.notes, want);
}
