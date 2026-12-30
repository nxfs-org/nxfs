// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The range check of a commit slot of a pool (FORMAT 3.3, POOLS 2 and 3). It
// has two steps, because the chunks stand in the device tree, and the way to
// the device tree stands in the slot.

use super::feature::FeatureSet;
use super::items::Volume;
use super::items::device::CHUNK_METADATA;
use super::records::Records;
use super::records_pool::{Members, SystemChunk, system_chunks};
use super::registry::*;
use super::slot::SlotRef;
use super::{FIRST_DATA_BLOCK, FormatError, POOL_TOTAL_BLOCKS, Result, TAIL_BLOCKS, must};
use alloc::vec::Vec;

/// What a slot says about its pool.
#[derive(Clone, Debug)]
pub struct PoolSlot<'a> {
    pub members: Members<'a>,
    pub system: Vec<SystemChunk<'a>>,
}

/// The first step, after the features were asked: records 16 and 17, and the
/// pointer to the device tree. If this is right, the device tree can be read.
/// `records` are those of the slot, `group_blocks` is from the label.
pub fn check_pool_slot<'a>(
    slot: &SlotRef<'_>,
    records: &'a Records,
    group_blocks: u32,
) -> Result<PoolSlot<'a>> {
    must(
        FeatureSet(slot.incompat()).has(POOL_FEATURE.bit),
        "pool: without its feature",
    )?;
    must(
        slot.total_blocks() == POOL_TOTAL_BLOCKS,
        "pool: size of the volume",
    )?;
    must(
        records.get(RECORD_GROWN).is_none(),
        "pool: only a single device grows",
    )?;
    let data = |tag, what| match records.get(tag) {
        Some(r) => Ok(&r.data[..]),
        None => Err(FormatError::Damaged(what)),
    };
    let generation = slot.generation();
    let members = Members::parse(
        data(RECORD_MEMBERS, "pool: no record of the members")?,
        generation,
    )?;
    let vol = Volume {
        generation,
        end_block: POOL_TOTAL_BLOCKS,
        group_blocks,
        later: false,
    };
    let system = system_chunks(
        &vol,
        data(RECORD_SYSTEM_CHUNKS, "pool: no record of the system chunks")?,
    )?;
    check_stripes(&members, &system)?;

    let tree = slot.device_tree().0;
    tree.check(generation)?;
    must(tree.kind == NODE_PLAIN, "pool: kind of the device tree")?;
    must(
        system.iter().any(|c| c.contains(tree.block)),
        "pool: device tree outside the system chunks",
    )?;
    let [.., nodes] = slot.nodes();
    must(
        (1..=slot.used_blocks()).contains(&nodes),
        "pool: number of nodes of the device tree",
    )?;
    Ok(PoolSlot { members, system })
}

/// Stripes of system chunks lie in the data region of a member and do not
/// overlap. (These chunks have no RAID-Z: a stripe is as long as its chunk.)
fn check_stripes(members: &Members<'_>, system: &[SystemChunk<'_>]) -> Result<()> {
    // Member, first block, end.
    let mut seen: Vec<(u16, u64, u64)> = Vec::new();
    for c in system {
        for s in c.chunk.stripes() {
            let m = members
                .seat(s.device)
                .ok_or(FormatError::Damaged("system chunk: on no member"))?;
            // `ChunkRef::parse` has asked whether the sum has a value.
            let (first, end) = (s.first_block, s.first_block + c.length);
            must(
                first >= FIRST_DATA_BLOCK && end <= m.device_blocks() - TAIL_BLOCKS,
                "system chunk: outside the member",
            )?;
            must(
                seen.iter()
                    .all(|&(d, from, to)| d != s.device || end <= from || to <= first),
                "system chunk: two stripes in one place",
            )?;
            seen.push((s.device, first, end));
        }
    }
    Ok(())
}

/// A chunk of the device tree: `ChunkRef` has checked it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkRange {
    pub start: u64,
    pub length: u64,
    /// `ChunkRef::holds`.
    pub holds: u8,
}

/// The second step, as soon as the device tree was read: everything else.
/// `chunks` are all of the pool, also the system chunks; they are gone through
/// a few times.
pub fn check_ranges_pool(
    slot: &SlotRef<'_>,
    chunks: impl Iterator<Item = ChunkRange> + Clone,
) -> Result<()> {
    let space = chunks
        .clone()
        .fold(0u64, |sum, c| sum.saturating_add(c.length));
    slot.check_ranges(space, |block| {
        chunks.clone().any(|c| {
            c.holds & CHUNK_METADATA != 0 && block >= c.start && block - c.start < c.length
        })
    })
}
