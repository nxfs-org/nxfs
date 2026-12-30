// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A new pool.

use super::*;
use crate::format::items::device::ChunkRef;
use crate::format::records_pool::{MIN_SYSTEM_CHUNK, add_member, new_members, set_system_chunk};
use crate::format::slot::subvol_uuid;

/// What a new pool is like.
#[derive(Clone, Copy, Debug)]
pub struct PoolShape {
    /// Profiles (`PROFILE_*`). RAID-Z is for data only.
    pub data: u8,
    pub metadata: u8,
    pub group_blocks: u32,
}

impl PoolShape {
    /// The usual one for a data profile: metadata of RAID-Z is mirrored, and can lose
    /// as many members.
    pub fn of(data: u8, group_blocks: u32) -> Option<Self> {
        let metadata = match metadata_copies(data)? {
            1 => PROFILE_SINGLE,
            2 => PROFILE_MIRROR2,
            _ => PROFILE_MIRROR3,
        };
        Some(PoolShape {
            data,
            metadata,
            group_blocks,
        })
    }

    /// Whether devices of `sizes` blocks can be formatted as such a pool.
    pub fn fits(&self, sizes: &[u64]) -> bool {
        let devs = sizes.iter().map(|&s| OnlySize(s)).collect();
        self.group_blocks.is_power_of_two() && Pool::new(devs, self, [1; 16], [1; 16], 0).is_ok()
    }
}

/// A device to plan with.
struct OnlySize(u64);

impl BlockDevice for OnlySize {
    fn read_block(&self, _: u64, _: &mut [u8; BLOCK_SIZE]) -> DevResult<()> {
        Err(-5)
    }
    fn write_block(&mut self, _: u64, _: &[u8; BLOCK_SIZE]) -> DevResult<()> {
        Err(-5)
    }
    fn total_blocks(&self) -> u64 {
        self.0
    }
    fn flush(&mut self) -> DevResult<()> {
        Err(-5)
    }
}

impl<D: BlockDevice> Pool<D> {
    /// The members of a new pool, with its first chunks: one for metadata and one for
    /// the device tree. Nothing is written yet. `numbers`: random ones, for the
    /// uuids of the devices.
    pub(crate) fn new(
        devs: Vec<D>,
        shape: &PoolShape,
        volume_uuid: [u8; 16],
        numbers: [u8; 16],
        time: u64,
    ) -> Result<Self> {
        if devs.is_empty() || devs.len() > MAX_MEMBERS {
            return Err(NxfsError::Invalid);
        }
        let half = |b: &[u8]| get_u64(b, 0);
        let mut record = new_members(shape.data, shape.metadata);
        let mut members = Vec::new();
        for (i, dev) in (0u16..).zip(devs) {
            let size = dev.total_blocks();
            if !(MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&size) {
                return Err(NxfsError::Invalid);
            }
            let uuid = subvol_uuid(
                half(&volume_uuid),
                half(&volume_uuid[8..]),
                half(&numbers),
                half(&numbers[8..]).wrapping_add(i.into()),
            );
            record = add_member(&record, uuid, size)?.ok_or(NxfsError::Invalid)?;
            let mut m = Member::new(Some(dev), i, uuid, size);
            m.state = MemberState::Online;
            m.current = true;
            members.push(m);
        }
        let label = Label {
            volume_uuid,
            device_uuid: members[0].uuid,
            device_id: 0,
            format_blocks: members[0].size,
            format_time: time as i64,
            block_group_blocks: shape.group_blocks,
        };
        let mut pool = Pool {
            members,
            spare: Vec::new(),
            strangers: Vec::new(),
            notes: Vec::new(),
            chunks: BTreeMap::new(),
            moves: Vec::new(),
            group: shape.group_blocks.into(),
            label,
            record,
            system: Vec::new(),
            opened: open::Opened {
                slot: try_boxed_zero_block()?,
                damaged: None,
            },
            history: None,
            pending: BTreeMap::new(),
            pending_seq: 0,
            write_degraded: false,
            device_tree_only: false,
            use_leaving: false,
            unblocked: false,
            replaced: Vec::new(),
            given_back: Vec::new(),
            lost: Default::default(),
            leaves: 0,
            fence: false,
            avoid: None,
            slots_tried: 0,
            on_member_failed: None,
        };
        // The place for the device tree first: a small device must not be full of
        // the other one.
        let least = pool.members.iter().map(|m| m.size).min().unwrap_or(0);
        let two = 1 + u64::from(least >= 16 * MIN_SYSTEM_CHUNK);
        let system = pool.plan_system(two * MIN_SYSTEM_CHUNK);
        pool.map_system(system.ok_or(NxfsError::Invalid)?)?;
        let first = pool.plan_chunk(0).ok_or(NxfsError::Invalid)?;
        pool.chunks.insert(first.logical, first);
        // RAID-Z needs room for data, too.
        if pool.plan_chunk(1).is_none() && shape.data != shape.metadata {
            return Err(NxfsError::Invalid);
        }
        Ok(pool)
    }

    /// Map a system chunk, new or changed, and put it into record 17.
    pub(crate) fn map_system(&mut self, c: ChunkItem) -> Result<()> {
        let v = c.encode();
        let system =
            set_system_chunk(&self.system, c.logical, Some((c.len, &ChunkRef::over(&v)?)))?;
        self.system = system.ok_or(NxfsError::NoSpace)?;
        self.chunks.insert(c.logical, c);
        Ok(())
    }

    /// Destroy what is on member `m`.
    pub(crate) fn clear_member(&mut self, m: usize) -> Result<()> {
        let mem = &mut self.members[m];
        clear_device(mem.dev.as_mut().ok_or(NxfsError::Io)?, mem.size)
    }

    /// Write the labels of member `m`.
    pub(crate) fn label_member(&mut self, m: usize, time: u64) -> Result<()> {
        let mem = &mut self.members[m];
        let label = Label {
            device_uuid: mem.uuid,
            device_id: mem.seat,
            format_blocks: mem.size,
            format_time: time as i64,
            ..self.label
        };
        label_device(mem.dev.as_mut().ok_or(NxfsError::Io)?, &label)
    }
}

/// Destroy what is on a device of `size` blocks, so that it never can be mounted with
/// some of it gone (POOLS 9, "Add"): first the labels, then the rings.
pub(super) fn clear_device<D: BlockDevice>(dev: &mut D, size: u64) -> Result<()> {
    let mut labels = label_blocks(size).to_vec();
    labels.extend(crate::format::label::last_label_block(dev.total_blocks()));
    // An older label can say where another one is.
    let mut buf = try_boxed_zero_block()?;
    for b in labels.clone() {
        if but_no_mem_dev(dev.read_block(b, &mut buf))?.is_some()
            && let Some(l) = but_no_mem(Label::decode(&buf, b))?
            && l.format_blocks <= dev.total_blocks()
        {
            labels.extend(crate::format::label::last_label_block(l.format_blocks));
        }
    }
    let zero = try_boxed_zero_block()?;
    let rings = (label_blocks(size)[0]..FIRST_DATA_BLOCK).chain(size - TAIL_BLOCKS..size);
    for blocks in [labels, rings.collect()] {
        for b in blocks {
            dev.write_block(b, &zero).map_err(device_error)?;
        }
        dev.flush().map_err(device_error)?;
    }
    Ok(())
}

pub(super) fn label_device<D: BlockDevice>(dev: &mut D, label: &Label) -> Result<()> {
    for b in label_blocks(label.format_blocks) {
        dev.write_block(b, &label.encode(b)).map_err(device_error)?;
    }
    dev.flush().map_err(device_error)
}
