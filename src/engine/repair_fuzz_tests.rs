// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Seeded mutation and repair coverage for filesystem metadata.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::format::{RING_SLOTS, label_blocks, slot_blocks};
use super::fs::{Durability, RepairOptions, Volume};
use super::model_ops::{Op, apply, execute, generate, matches_model, setup_model};
use super::tests::Rng;
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk, crc32c};

const UUID: [u8; 16] = [0x71; 16];
const HKEY: [u8; 16] = [0x72; 16];
/// Places in the header of a node (FORMAT 5).
const NODE_VERSION_AT: usize = 50;
const NODE_FLAGS_AT: usize = 49;
const DEFAULT_SEEDS: [u64; 3] = [0xA11C_E551, 0xC0FF_EE17, 0x5EED_1234];

fn populate(seed: u64, steps: usize) -> (MemoryDisk, Vec<u64>, Vec<u64>, Vec<u64>) {
    let mut v = Volume::format_with(MemoryDisk::new(16_384), UUID, HKEY, (1000, 0), 256).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    let mut model = setup_model(&mut v);
    let mut rng = Rng(seed | 1);
    for step in 0..steps {
        let op = generate(&model, &mut rng, step);
        if matches!(op, Op::Invalid(_)) {
            assert!(execute(&mut v, &op).is_err());
        } else {
            let effect = execute(&mut v, &op).unwrap();
            apply(&mut model, &op, effect);
        }
    }
    v.sync().unwrap();
    assert!(matches_model(&mut v, &model));
    let _ = v.snapshot(b"repair-fuzz", true).unwrap();
    v.sync().unwrap();
    let nodes = {
        let mut out = Vec::new();
        for tree in super::fsck::tree_ids(&mut v.store).unwrap() {
            if tree < super::format::FIRST_SUBVOL {
                continue;
            }
            let root = v.store.root_of(tree).unwrap().block;
            v.store
                .walk(tree, &mut |block, _| {
                    if block != root && !out.contains(&block) {
                        out.push(block);
                    }
                    Ok(())
                })
                .unwrap();
        }
        out
    };
    let mut data = Vec::new();
    for (key, value) in v
        .store
        .range(
            super::format::EXTENT_TREE,
            super::format::Key::MIN,
            super::format::Key::MAX,
            usize::MAX,
        )
        .unwrap()
    {
        if key.ty != super::format::T_EXTENT {
            continue;
        }
        let Ok(item) = super::store::ExtentItem::decode(&key, &value) else {
            continue;
        };
        if item.flags & super::store::EXT_DATA == 0 {
            continue;
        }
        for block in key.objectid..key.objectid.saturating_add(key.offset) {
            data.push(block);
        }
    }
    let total = v.store.committed.total_blocks;
    let mut ring = Vec::new();
    for slot in 0..RING_SLOTS {
        ring.extend(slot_blocks(total, slot));
    }
    ring.extend(label_blocks(total));
    (v.unmount().unwrap(), nodes, ring, data)
}

fn block_mutation(disk: &mut MemoryDisk, block: u64, kind: u8, value: u8, reseal: bool) {
    let mut buf = [0u8; BLOCK_SIZE];
    disk.read_block(block, &mut buf).unwrap();
    match kind % 3 {
        0 => buf[(value as usize) % BLOCK_SIZE] ^= 0x5a,
        1 => buf[..BLOCK_SIZE / 2].fill(0),
        _ => {
            let at = (value as usize) % (BLOCK_SIZE - 8);
            buf[at..at + 8].fill(value);
        }
    }
    if reseal {
        let crc = crc32c(&buf[8..]);
        buf[4..8].copy_from_slice(&crc.to_le_bytes());
    }
    disk.write_block(block, &buf).unwrap();
}

fn damage_kind(
    disk: &mut MemoryDisk,
    nodes: &[u64],
    ring: &[u64],
    data: &[u64],
    rng: &mut Rng,
    kind: u8,
) -> Option<u64> {
    match kind {
        0 if !nodes.is_empty() => {
            let block = nodes[rng.below(nodes.len() as u64) as usize];
            block_mutation(disk, block, (rng.next() & 3) as u8, rng.next() as u8, true);
            let total = disk.total_blocks();
            super::relink::relink_disk(disk, total);
            Some(block)
        }
        1 if nodes.len() > 1 => {
            let src = nodes[rng.below(nodes.len() as u64) as usize];
            let dst = nodes[rng.below(nodes.len() as u64) as usize];
            if src == dst {
                return None;
            }
            let mut buf = [0u8; BLOCK_SIZE];
            disk.read_block(src, &mut buf).unwrap();
            disk.write_block(dst, &buf).unwrap();
            if rng.below(2) == 0 {
                let total = disk.total_blocks();
                super::relink::relink_disk(disk, total);
            }
            Some(dst)
        }
        2 if !nodes.is_empty() => {
            let block = nodes[rng.below(nodes.len() as u64) as usize];
            disk.write_block(block, &[0; BLOCK_SIZE]).unwrap();
            Some(block)
        }
        3 if !ring.is_empty() => {
            let block = ring[rng.below(ring.len() as u64) as usize];
            block_mutation(disk, block, 2, rng.next() as u8, false);
            Some(block)
        }
        4 if !data.is_empty() => {
            let block = data[rng.below(data.len() as u64) as usize];
            block_mutation(disk, block, 0, rng.next() as u8, false);
            Some(block)
        }
        5 if !nodes.is_empty() => {
            let block = nodes[rng.below(nodes.len() as u64) as usize];
            block_mutation(disk, block, 1, rng.next() as u8, false);
            Some(block)
        }
        _ => None,
    }
}

fn verified_files(v: &mut Volume<MemoryDisk>) -> BTreeMap<u64, Vec<u8>> {
    let Ok(root) = v.root() else {
        return BTreeMap::new();
    };
    let mut dirs = alloc::vec![root];
    let mut seen_dirs = alloc::collections::BTreeSet::new();
    let mut out = BTreeMap::new();
    while let Some(dir) = dirs.pop() {
        if !seen_dirs.insert(dir.ino) {
            continue;
        }
        let mut cookie = 0;
        while let Ok(entries) = v.readdir(dir, cookie, 32) {
            let Some(last) = entries.last() else { break };
            cookie = last.next;
            for entry in entries {
                let Ok(r) = v.inode_ref(entry.ino) else {
                    continue;
                };
                let Ok(item) = v.getattr(r) else { continue };
                if item.is_dir() {
                    dirs.push(r);
                    continue;
                }
                if item.mode & super::fs::S_IFMT != super::fs::S_IFREG {
                    continue;
                }
                let mut bytes = alloc::vec![0; item.size as usize];
                if v.read_at(r, 0, &mut bytes).is_ok_and(|n| n == bytes.len()) {
                    out.insert(r.ino, bytes);
                }
            }
        }
    }
    out
}

fn assert_verified_files_survive(v: &mut Volume<MemoryDisk>, before: &BTreeMap<u64, Vec<u8>>) {
    let after = verified_files(v);
    for (ino, expected) in before {
        assert_eq!(
            after.get(ino),
            Some(expected),
            "healthy inode {ino} changed"
        );
    }
}

fn image_diff(a: &MemoryDisk, b: &MemoryDisk) -> Option<u64> {
    let mut aa = [0u8; BLOCK_SIZE];
    let mut bb = [0u8; BLOCK_SIZE];
    if a.total_blocks() != b.total_blocks() {
        return Some(u64::MAX);
    }
    (0..a.total_blocks()).find(|&block| {
        a.read_block(block, &mut aa).unwrap();
        b.read_block(block, &mut bb).unwrap();
        aa != bb
    })
}

#[derive(Default)]
struct Coverage {
    structural_error: usize,
    repairable_clean: usize,
}

fn run_structural(seed: u64, operations: usize, kind: u8, coverage: &mut Coverage) {
    let (disk, nodes, ring, data) = populate(seed, operations);
    let Some((_block, damaged)) = ({
        let mut damaged = disk.clone();
        let mut rng = Rng(seed ^ kind as u64 ^ 0xA5A5_5A5A);
        damage_kind(&mut damaged, &nodes, &ring, &data, &mut rng, kind)
            .map(|block| (block, damaged))
    }) else {
        return;
    };
    let before_mount = Volume::mount(damaged.clone(), true, (9000, 0));
    let pre = match before_mount {
        Ok(mut v) => verified_files(&mut v),
        Err(_) => BTreeMap::new(),
    };
    let was_ro = Volume::mount(damaged.clone(), true, (9000, 0))
        .map(|v| v.store.is_read_only())
        .unwrap_or(false);
    let Ok(mut v) = Volume::mount(damaged, false, (9000, 0)) else {
        return;
    };
    let image_before = v.store.dev.clone();
    let pre_report = v.check();
    let writable_before = v.store.is_read_only();
    if let Err(error) = v.repair(RepairOptions::default()) {
        coverage.structural_error += 1;
        assert_eq!(v.store.is_read_only(), writable_before);
        assert_verified_files_survive(&mut v, &pre);
        let after = v.into_dev();
        assert_eq!(
            image_diff(&image_before, &after),
            None,
            "failed repair wrote blocks seed={seed:#x} kind={kind} error={error:?} report={:?}",
            pre_report.problems
        );
        let remount_ro = Volume::mount(after.clone(), true, (9001, 0))
            .map(|v| v.store.is_read_only())
            .unwrap_or(false);
        assert_eq!(remount_ro, was_ro);
    }
}

fn run_repairable(seed: u64, operations: usize, kind: u8, coverage: &mut Coverage) {
    let (disk, nodes, ring, data) = populate(seed, operations);
    let mut damaged = disk.clone();
    let block = damage_kind(
        &mut damaged,
        &nodes,
        &ring,
        &data,
        &mut Rng(seed ^ 0xD1B5_4A32_D192_ED03),
        kind,
    )
    .unwrap();

    let pre = if let Ok(mut ro) = Volume::mount(damaged.clone(), true, (9000, 0)) {
        verified_files(&mut ro)
    } else {
        BTreeMap::new()
    };
    let mut v = Volume::mount(damaged, false, (9000, 0)).unwrap();
    let log = v.repair(RepairOptions::default()).unwrap();
    coverage.repairable_clean += usize::from(log.after.ok());
    assert_verified_files_survive(&mut v, &pre);
    if !log.after.ok() {
        assert!(matches!(kind, 4));
        assert!(
            log.after
                .problems
                .iter()
                .all(|p| p.contains("checksum") && p.contains(&block.to_string()))
        );
        return;
    }

    let after = verified_files(&mut v);
    let used = v.statfs().1;
    let disk = v.unmount().unwrap();
    let mut remounted = Volume::mount(disk, false, (9001, 0)).unwrap();
    assert!(remounted.check().ok());
    let second = remounted.repair(RepairOptions::default()).unwrap();
    assert!(second.after.ok());
    // A repair always rebuilds free space; on a repaired volume that
    // rebuild must change nothing, and nothing else may act.
    assert!(
        second.actions.iter().all(|a| {
            a.strip_prefix("bitmaps and numbers of used blocks worked out again")
                .and_then(|r| r.split_once('('))
                .and_then(|(_, r)| r.split_once(')'))
                .and_then(|(runs, _)| runs.split_once(" free runs -> "))
                .is_some_and(|(before, after)| before == after)
        }),
        "second repair acted: {:?}",
        second.actions
    );
    assert_eq!(remounted.statfs().1, used);
    assert_eq!(verified_files(&mut remounted), after);
}

/// In order, apart from the blocks that stand for what a salvage lost.
fn whole_or_marked(r: &super::fsck::Report) -> bool {
    r.problems.iter().all(|p| p.contains(": lost data, bytes "))
}

/// Each file that can be read has the content that it had, unless the repair
/// says that it could not mark all that was lost.
fn assert_nothing_made_up(
    v: &mut Volume<MemoryDisk>,
    truth: &BTreeMap<u64, Vec<u8>>,
    log: &super::fs::RepairLog,
) {
    for (ino, bytes) in verified_files(v) {
        let told = |l: &alloc::string::String| {
            l.contains(&alloc::format!("inode {ino}")) && l.contains("AS ZEROS")
        };
        assert!(
            truth.get(&ino) == Some(&bytes) || log.lost.iter().any(told),
            "inode {ino} reads other data without a word: {log:#?}"
        );
    }
}

fn run_salvage(seed: u64, operations: usize, kind: u8) {
    let (disk, nodes, ring, data) = populate(seed, operations);
    let truth = verified_files(&mut Volume::mount(disk.clone(), true, (9100, 0)).unwrap());
    let mut damaged = disk.clone();
    let mut rng = Rng(seed ^ kind as u64 ^ 0x51_A1A1);
    loop {
        if damage_kind(&mut damaged, &nodes, &ring, &data, &mut rng, kind).is_some() {
            break;
        }
        damaged = disk.clone();
    }
    let mut pre = Volume::mount(damaged.clone(), true, (9100, 0))
        .map(|mut v| verified_files(&mut v))
        .unwrap_or_default();
    // (One whose mapping cannot be read reads as zeros until a check says so.)
    pre.retain(|ino, bytes| truth.get(ino) == Some(bytes));
    let mut v = Volume::mount(damaged, false, (9100, 0)).unwrap();
    let used_before = v.statfs().1;
    let node_lost = v
        .check()
        .problems
        .iter()
        .any(|p| p.contains("damaged node"));
    let log = v
        .repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap_or_else(|e| panic!("salvage seed {seed:#x} kind {kind}: {e:?}"));
    if !node_lost {
        // The change left a node that decodes, with another item in it or
        // none: not always something that a repair may settle.
        assert_verified_files_survive(&mut v, &pre);
        return;
    }
    assert!(
        log.actions
            .iter()
            .any(|action| action.contains("rebuilt subvolume")),
        "salvage did not rebuild: {:?}",
        log.actions
    );
    assert!(
        whole_or_marked(&log.after),
        "after salvage, seed {seed:#x} kind {kind}: {:#?}",
        log.after.problems
    );
    assert_verified_files_survive(&mut v, &pre);
    assert_nothing_made_up(&mut v, &truth, &log);
    let mut rebuilt_nodes = alloc::collections::BTreeSet::new();
    let mut roots = alloc::collections::BTreeSet::new();
    for (tree, deleting) in v.subvol_ids().unwrap() {
        if deleting {
            continue;
        }
        assert!(roots.insert(v.store.root_of(tree).unwrap().block));
        v.store
            .walk(tree, &mut |block, _| {
                rebuilt_nodes.insert(block);
                Ok(())
            })
            .unwrap();
    }
    assert!(
        v.statfs().1 <= used_before + rebuilt_nodes.len() as u64,
        "salvage space grew beyond rebuilt nodes"
    );
    let disk = v.unmount().unwrap();
    let mut v = Volume::mount(disk, false, (9101, 0)).unwrap();
    assert!(whole_or_marked(&v.check()));
    let second = v.repair(RepairOptions::default()).unwrap();
    assert!(whole_or_marked(&second.after));
    assert_nothing_made_up(&mut v, &truth, &log);
    assert!(
        second
            .actions
            .iter()
            .all(|a| a.starts_with("bitmaps and numbers of used blocks")),
        "second repair acted: {:?}",
        second.actions
    );
}

#[test]
fn salvage_rebuilds_damaged_subvolume_trees() {
    for kind in [0, 1, 2, 5] {
        run_salvage(0xA11C_E551 ^ kind as u64, 140, kind);
    }
}

#[test]
fn salvage_resumes_after_first_batch_commit() {
    let (disk, nodes, ring, data) = populate(0xC0FF_EE17, 180);
    let mut damaged = disk.clone();
    damage_kind(
        &mut damaged,
        &nodes,
        &ring,
        &data,
        &mut Rng(0xCA_FE_BA_BE),
        2,
    )
    .unwrap();
    let mut v = Volume::mount(damaged, false, (9200, 0)).unwrap();
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(true);
    assert_eq!(
        v.repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap_err(),
        crate::error::NxfsError::Io
    );
    Volume::<MemoryDisk>::test_stop_salvage_after_batch(false);
    let disk = v.unmount().unwrap();
    let mut ro = Volume::mount(disk.clone(), true, (9201, 0)).unwrap();
    let report = ro.check();
    let told = "a salvage of subvolume 256 is not finished";
    assert!(report.pending.iter().any(|line| line.contains(told)));
    let new = ro
        .store
        .new_tree(super::format::FIRST_SUBVOL)
        .unwrap()
        .unwrap();
    assert!(!new.old.is_none() && new.copied > 0);
    let mut plain = Volume::mount(disk.clone(), false, (9202, 0)).unwrap();
    let before_plain = plain.store.dev.clone();
    // (As for every damaged subvolume.)
    let r = plain.repair(RepairOptions::default());
    assert_eq!(r.unwrap_err(), crate::error::NxfsError::Corrupted);
    assert!(image_diff(&before_plain, &plain.into_dev()).is_none());
    let mut v = Volume::mount(disk, false, (9201, 0)).unwrap();
    let log = v
        .repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap();
    assert!(whole_or_marked(&log.after), "{:#?}", log.after.problems);
}

#[test]
fn salvage_copy_loads_are_roughly_linear() {
    let mut v = Volume::format_with(MemoryDisk::new(65_536), UUID, HKEY, (1000, 0), 256).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 50_000,
    })
    .unwrap();
    let root = v.root().unwrap();
    for i in 0..1_200 {
        let name = alloc::format!("linear-{i:04}");
        v.create(root, name.as_bytes(), 0o644).unwrap();
    }
    v.sync().unwrap();
    let mut nodes = Vec::new();
    let tree_root = v.store.root_of(super::format::FIRST_SUBVOL).unwrap().block;
    v.store
        .walk(super::format::FIRST_SUBVOL, &mut |block, node| {
            if block != tree_root && matches!(node.body, super::node::Body::Leaf(_)) {
                nodes.push(block);
            }
            Ok(())
        })
        .unwrap();
    let mut node_count = 0;
    v.store
        .walk(super::format::FIRST_SUBVOL, &mut |_, _| {
            node_count += 1;
            Ok(())
        })
        .unwrap();
    assert!(nodes.len() > 1);
    let damaged = nodes[nodes.len() / 2];
    let mut disk = v.unmount().unwrap();
    disk.write_block(damaged, &[0; BLOCK_SIZE]).unwrap();
    let mut v = Volume::mount(disk, false, (9250, 0)).unwrap();
    super::store::Store::<MemoryDisk>::test_reset_salvage_walk_loads();
    Volume::<MemoryDisk>::test_set_salvage_batch_items(37);
    let log = v
        .repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap();
    Volume::<MemoryDisk>::test_set_salvage_batch_items(0);
    assert!(log.after.ok(), "{:#?}", log.after.problems);
    let loads = super::store::Store::<MemoryDisk>::test_salvage_walk_loads();
    assert!(
        loads < node_count * 5,
        "salvage loaded {loads} nodes for a {node_count}-node source tree"
    );
    let mut rebuilt = Vec::new();
    v.store
        .walk(super::format::FIRST_SUBVOL, &mut |block, node| {
            assert_eq!(
                node.owner,
                super::format::FIRST_SUBVOL,
                "rebuilt block {block} has wrong owner"
            );
            rebuilt.push(block);
            Ok(())
        })
        .unwrap();
    for block in rebuilt {
        let (key, value) = v
            .store
            .seek_le(
                super::format::EXTENT_TREE,
                &super::format::Key::new(block, super::format::T_EXTENT, u64::MAX),
            )
            .unwrap()
            .expect("metadata extent");
        assert!(key.ty == super::format::T_EXTENT && key.objectid <= block);
        assert!(block < key.objectid + key.offset);
        let extent = super::store::ExtentItem::decode(&key, &value).unwrap();
        assert!(
            matches!(
                extent.backref,
                super::store::BackRef::Meta { owner, .. }
                    if owner == super::format::FIRST_SUBVOL
            ),
            "metadata extent for block {block} has wrong owner: {:?}",
            extent.backref
        );
    }
}

#[test]
fn salvage_of_clean_volume_matches_plain_repair() {
    let (disk, _, _, _) = populate(0x51A1_A6E1, 120);
    let mut plain = Volume::mount(disk.clone(), false, (9300, 0)).unwrap();
    let mut salvage = Volume::mount(disk, false, (9300, 0)).unwrap();
    let plain_log = plain.repair(RepairOptions::default()).unwrap();
    let salvage_log = salvage
        .repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap();
    assert_eq!(salvage_log.actions, plain_log.actions);
    assert_eq!(salvage_log.refused, plain_log.refused);
    assert_eq!(salvage.statfs().1, plain.statfs().1);
    assert!(salvage_log.after.ok());
}

/// No feature of the volume explains a node of a later version, or with a flag that is
/// not known: it is damaged (COMPATIBILITY 5).
#[test]
fn salvage_takes_a_node_that_cannot_be_later_for_a_damaged_one() {
    let (disk, nodes, ..) = populate(0x51A1_A6E3, 140);
    let truth = verified_files(&mut Volume::mount(disk.clone(), true, (9100, 0)).unwrap());
    for at in [NODE_VERSION_AT, NODE_FLAGS_AT] {
        let mut damaged = disk.clone();
        let mut b = [0u8; BLOCK_SIZE];
        damaged.read_block(nodes[0], &mut b).unwrap();
        b[at] ^= 0x40;
        let crc = crc32c(&b[8..]);
        b[4..8].copy_from_slice(&crc.to_le_bytes());
        damaged.write_block(nodes[0], &b).unwrap();
        let total = damaged.total_blocks();
        super::relink::relink_disk(&mut damaged, total);
        let mut v = Volume::mount(damaged, false, (9100, 0)).unwrap();
        // (A reader says what it met.)
        let r = v.check();
        assert!(
            r.problems.iter().any(|p| p.contains("NotSupported")),
            "{:#?}",
            r.problems
        );
        let log = v
            .repair(RepairOptions {
                salvage: true,
                ..RepairOptions::default()
            })
            .unwrap();
        assert!(
            log.stopped.is_none() && whole_or_marked(&log.after),
            "{log:#?}"
        );
        assert!(log.actions.iter().any(|a| a.contains("rebuilt subvolume")));
        assert_nothing_made_up(&mut v, &truth, &log);
    }
}

#[test]
fn salvage_refuses_damaged_core_tree_without_writing() {
    let (disk, _, _, _) = populate(0x51A1_A6E2, 120);
    let mut source = Volume::mount(disk, false, (9400, 0)).unwrap();
    // So many extents that the extent tree has more than one node.
    super::repair_lost_tests::scattered(&mut source, "many", 300);
    source.sync().unwrap();
    let root = source
        .store
        .root_of(super::format::EXTENT_TREE)
        .unwrap()
        .block;
    let mut leaf = None;
    source
        .store
        .walk(super::format::EXTENT_TREE, &mut |block, node| {
            if block != root && matches!(node.body, super::node::Body::Leaf(_)) {
                leaf = Some(block);
            }
            Ok(())
        })
        .unwrap();
    let damaged = source.unmount().unwrap();
    let mut damaged = damaged;
    let block = leaf.expect("extent tree leaf");
    damaged.write_block(block, &[0; BLOCK_SIZE]).unwrap();
    let before = damaged.clone();
    let mut v = Volume::mount(damaged, false, (9401, 0)).unwrap();
    let log = v
        .repair(RepairOptions {
            salvage: true,
            ..RepairOptions::default()
        })
        .unwrap();
    assert!(
        log.refused
            .iter()
            .any(|line| line.contains("refused: damaged non-subvolume tree")
                && line.contains("no change"))
    );
    assert!(log.actions.is_empty());
    assert!(image_diff(&before, &v.into_dev()).is_none());
}

#[test]
fn seeded_repair_fuzz_preserves_verified_files() {
    let mut coverage = Coverage::default();
    for seed in DEFAULT_SEEDS {
        for kind in [0, 1, 2, 5] {
            run_structural(seed, 120, kind, &mut coverage);
        }
        run_repairable(seed, 120, 3, &mut coverage);
        run_repairable(seed, 120, 4, &mut coverage);
    }
    assert!(
        coverage.structural_error > 0,
        "no structural repair errors covered"
    );
    assert!(coverage.repairable_clean > 0, "no full repair path covered");
}

/// Garble 1 to 4 items of a clean volume so that they do not decode. Without
/// `--salvage` a repair changes no item of any subvolume and frees nothing, so
/// with the items put back the volume is as it was. With it, every other file keeps
/// its data, and the volume is in order.
fn run_unreadable_items(seed: u64, operations: usize) {
    use super::format::*;
    let (disk, ..) = populate(seed, operations);
    let mut v = Volume::mount(disk, false, (9500, 0)).unwrap();
    let files = verified_files(&mut v);
    let mut rng = Rng(seed ^ 0x9E37_79B9_7F4A_7C15);
    let trees: Vec<u64> = v.subvol_ids().unwrap().iter().map(|t| t.0).collect();
    let all = |v: &mut Volume<MemoryDisk>, t: u64| {
        v.store.range(t, Key::MIN, Key::MAX, usize::MAX).unwrap()
    };
    let salvage = rng.below(2) == 0;
    let mut hurt = Vec::new();
    v.store.begin().unwrap();
    for _ in 0..1 + rng.below(4) {
        let t = trees[rng.below(trees.len() as u64) as usize];
        let list = all(&mut v, t);
        let (k, good) = list[rng.below(list.len() as u64) as usize].clone();
        v.store.insert(t, k, &[0xff; 3]).unwrap();
        hurt.push((t, k, good));
    }
    v.store.commit((9501, 0)).unwrap();
    let before: Vec<_> = trees.iter().map(|&t| all(&mut v, t)).collect();
    let used = v.statfs().1;
    let ctx = alloc::format!("seed {seed:#x} salvage {salvage} {hurt:?}");
    let opts = RepairOptions {
        salvage,
        ..RepairOptions::default()
    };
    let log = v.repair(opts).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
    if salvage {
        assert!(whole_or_marked(&log.after), "{ctx}: {log:#?}");
        assert!(
            log.refused.is_empty() && !log.lost.is_empty(),
            "{ctx}: {log:#?}"
        );
    } else {
        let after: Vec<_> = trees.iter().map(|&t| all(&mut v, t)).collect();
        assert!(before == after, "{ctx}: {log:#?}");
        assert_eq!(v.statfs().1, used, "{ctx}: {log:#?}");
        v.store.begin().unwrap();
        for (t, k, good) in hurt.iter().rev() {
            v.store.insert(*t, *k, good).unwrap();
        }
        v.store.commit((9502, 0)).unwrap();
        let r = v.check();
        assert!(r.ok(), "{ctx}: {:#?}\n{log:#?}", r.problems);
    }
    let left = verified_files(&mut v);
    for ino in files.keys() {
        // (A salvage gives up the item, and what only it said.)
        let of_it = |h: &&(u64, Key, Vec<u8>)| h.0 == trees[0] && h.1.objectid == *ino;
        let mut own = hurt.iter().filter(of_it).map(|h| h.1.ty);
        if salvage && own.any(|ty| matches!(ty, T_INODE | T_EXTENT_DATA)) {
            continue;
        }
        assert!(
            left.get(ino) == files.get(ino),
            "inode {ino} changed, {ctx}: {log:#?}"
        );
    }
}

#[test]
fn repair_leaves_unreadable_items_and_their_data_alone() {
    for seed in 0..40 {
        run_unreadable_items(0x1F83_D9AB + seed * 7919, 100);
    }
}

/// `NXFS_REPAIR_SEED` is the first seed and `NXFS_REPAIR_SEEDS` how many.
#[test]
#[ignore = "long seeded repair fuzz"]
fn seeded_repair_fuzz_long() {
    let env = |name: &str| std::env::var(name).ok().and_then(|x| x.parse::<u64>().ok());
    let first = env("NXFS_REPAIR_SEED").unwrap_or(0);
    let mut coverage = Coverage::default();
    for seed in first..first + env("NXFS_REPAIR_SEEDS").unwrap_or(20) {
        std::println!("seed {seed}");
        let seed = 0x6A09_E667_F3BC_C909 ^ seed;
        for kind in [0, 1, 2, 5] {
            run_salvage(seed ^ kind, 140, kind as u8);
        }
        run_unreadable_items(seed, 160);
        for kind in [0, 1, 2, 5] {
            run_structural(seed, 240, kind, &mut coverage);
        }
        run_repairable(seed, 240, 3, &mut coverage);
        run_repairable(seed, 240, 4, &mut coverage);
    }
    assert!(coverage.structural_error > 0 && coverage.repairable_clean > 0);
}
