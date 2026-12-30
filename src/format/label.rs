// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The label (FORMAT 2): what never changes. Only formatting a device, or
// adding it to a pool, writes one.

use super::fields::layout;
use super::{
    BLOCK, END_DEVICE, FormatError, MAX_GROUP_BLOCKS, MAX_TOTAL_BLOCKS, MIN_GROUP_BLOCKS,
    MIN_TOTAL_BLOCKS, RING_SLOTS, Result, TAIL_BLOCKS, get_u32, must, put_u32,
};
use crate::storage::crc32c;

pub const LABEL_MAGIC: [u8; 8] = *b"NXFSLBL\0";
/// Places of the first two copies.
pub const LABEL_BLOCKS: [u64; 2] = [16, 48];
/// Where the CRC of a label and of a slot stands.
pub(super) const CRC_AT: usize = BLOCK - 4;

/// `total` − 17: the third copy.
pub fn last_label_block(total: u64) -> Option<u64> {
    total.checked_sub(TAIL_BLOCKS)
}

layout! {
    /// A label whose CRC is right and whose numbers are known.
    LabelRef, LabelMut, LABEL_FIELDS, len 128;
    0 magic set_magic: [u8; 8];
    8 format_epoch set_format_epoch: u16;
    10 label_version set_label_version: u16;
    12 fixed_len set_fixed_len: u16;
    14 checksum_kind set_checksum_kind: u8;
    16 volume_uuid set_volume_uuid: [u8; 16];
    32 device_uuid set_device_uuid: [u8; 16];
    48 device_id set_device_id: u16;
    50 block_log2 set_block_log2: u8;
    51 node_log2 set_node_log2: u8;
    52 ring_slots set_ring_slots: u8;
    56 self_block set_self_block: u64;
    64 format_blocks set_format_blocks: u64;
    72 format_time set_format_time: i64;
    96 group_blocks set_group_blocks: u32;
}

/// What stands in a new label.
#[derive(Clone, Copy, Debug)]
pub struct NewLabel {
    pub volume_uuid: [u8; 16],
    pub device_uuid: [u8; 16],
    pub device_id: u16,
    pub format_blocks: u64,
    pub format_time: i64,
    pub group_blocks: u32,
}

impl<'a> LabelRef<'a> {
    /// Reads the copy that was found in block `place`.
    ///
    /// `Damaged`: this copy is bad, try the next one. `Unsupported`: stop. The
    /// label is right and the volume too new, and no other copy says anything
    /// else (FORMAT 2, "Checking a copy, in this order").
    pub fn parse(b: &'a [u8; BLOCK], place: u64) -> Result<Self> {
        let l = LabelRef::over(b)?;
        must(l.magic() == LABEL_MAGIC, "label: magic")?;
        must(get_u32(b, CRC_AT) == crc32c(&b[..CRC_AT]), "label: CRC")?;
        for (what, number, known) in [
            ("format epoch", u64::from(l.format_epoch()), 1),
            ("kind of checksum", l.checksum_kind().into(), 1),
            ("block size, log2", l.block_log2().into(), 12),
            ("node size, log2", l.node_log2().into(), 12),
            ("slots in a ring", l.ring_slots().into(), RING_SLOTS),
        ] {
            if number != known {
                return Err(FormatError::Unsupported { what, number });
            }
        }
        must(l.self_block() == place, "label: not its own place")?;
        must(usize::from(l.fixed_len()) >= Self::LEN, "label: length")?;
        must(l.volume_uuid() != [0; 16], "label: volume uuid")?;
        must(l.device_uuid() != [0; 16], "label: device uuid")?;
        must(
            (MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&l.format_blocks()),
            "label: size",
        )?;
        must(l.device_id() != END_DEVICE, "label: number of the device")?;
        let g = l.group_blocks();
        must(
            g.is_power_of_two() && (MIN_GROUP_BLOCKS..=MAX_GROUP_BLOCKS).contains(&g),
            "label: group size",
        )?;
        Ok(l)
    }

    /// Do two good copies say the same? Only their own places may differ.
    pub fn same_as(&self, other: &LabelRef<'_>) -> bool {
        let (a, b) = (self.bytes(), other.bytes());
        a[..56] == b[..56] && a[64..CRC_AT] == b[64..CRC_AT]
    }
}

/// A new label for block `place`.
pub fn new_label(n: &NewLabel, place: u64) -> [u8; BLOCK] {
    let mut b = [0; BLOCK];
    LabelMut(&mut b)
        .set_magic(LABEL_MAGIC)
        .set_format_epoch(1)
        .set_label_version(1)
        .set_fixed_len(LabelRef::LEN as u16)
        .set_checksum_kind(1)
        .set_volume_uuid(n.volume_uuid)
        .set_device_uuid(n.device_uuid)
        .set_device_id(n.device_id)
        .set_block_log2(12)
        .set_node_log2(12)
        .set_ring_slots(RING_SLOTS as u8)
        .set_self_block(place)
        .set_format_blocks(n.format_blocks)
        .set_format_time(n.format_time)
        .set_group_blocks(n.group_blocks);
    seal(&mut b);
    b
}

/// A bad copy is made again from a good one: the same bytes, another place.
pub fn copy_label(good: &LabelRef<'_>, place: u64) -> [u8; BLOCK] {
    let mut b = [0; BLOCK];
    b.copy_from_slice(good.bytes());
    move_label(&mut b, place);
    b
}

/// The same in the buffer of the good one, which `LabelRef::parse` has accepted: for
/// callers with little stack.
pub fn move_label(b: &mut [u8; BLOCK], place: u64) {
    LabelMut(b).set_self_block(place);
    seal(b);
}

/// Writes the CRC of a label or a slot.
pub(super) fn seal(b: &mut [u8; BLOCK]) {
    let crc = crc32c(&b[..CRC_AT]);
    put_u32(b, CRC_AT, crc);
}
