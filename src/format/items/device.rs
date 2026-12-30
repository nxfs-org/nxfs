// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Items of the device tree (POOLS 3).

use super::Volume;
use crate::engine::format::siphash24;
use crate::format::fields::layout;
use crate::format::registry::*;
use crate::format::{
    END_DEVICE, FIRST_DATA_BLOCK, FormatError, Key, MAX_MEMBERS, MAX_TOTAL_BLOCKS, Result,
    TAIL_BLOCKS, get_u16, get_u64, must,
};

pub const CHUNK_SYSTEM: u8 = 1;
pub const CHUNK_METADATA: u8 = 1 << 1;
pub const CHUNK_DATA: u8 = 1 << 2;

layout! {
    /// `(logical start, CHUNK, length)`: this head, then a stripe for each
    /// member. This item never gets longer.
    ChunkRef, ChunkMut, CHUNK_FIELDS, len 8;
    0 profile set_profile: u8;
    1 width set_width: u8;
    2 parity set_parity: u8;
    3 flags set_flags: u8;
}

/// Where a stripe is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stripe {
    pub device: u16,
    pub first_block: u64,
}

pub const STRIPE_LEN: usize = 10;

impl<'a> ChunkRef<'a> {
    /// (Whether stripes lie in the data region of their device, and overlap
    /// nothing, needs the members.)
    pub fn parse(vol: &Volume, key: Key, b: &'a [u8]) -> Result<Self> {
        let c = Self::over(b)?;
        let (width, parity) = (usize::from(c.width()), c.parity());
        let raidz = |p: u8| (p, usize::from(p) + 2..=MAX_MEMBERS);
        let (want_parity, widths) = match c.profile() {
            PROFILE_SINGLE => (0, 1..=1),
            PROFILE_MIRROR2 => (0, 2..=2),
            PROFILE_MIRROR3 => (0, 3..=3),
            PROFILE_RAIDZ1 => raidz(1),
            PROFILE_RAIDZ2 => raidz(2),
            0 => return Err(FormatError::Damaged("chunk: profile")),
            p => {
                return Err(FormatError::Unsupported {
                    what: "profile of a chunk",
                    number: p.into(),
                });
            }
        };
        must(
            parity == want_parity && widths.contains(&width),
            "chunk: number of stripes",
        )?;
        must(
            b.len() == Self::LEN + width * STRIPE_LEN,
            "chunk: length of the item",
        )?;
        let holds = c.holds();
        must(
            matches!(
                holds,
                CHUNK_SYSTEM | CHUNK_METADATA | CHUNK_DATA | CHUNK_MIXED
            ),
            "chunk: what it may hold",
        )?;
        must(
            parity == 0 || holds == CHUNK_DATA,
            "chunk: RAID-Z is for data",
        )?;

        let size = vol.group_size();
        let end = key.objectid.checked_add(key.offset);
        must(
            key.objectid >= size
                && key.objectid.is_multiple_of(size)
                && (1..=size).contains(&key.offset)
                && end.is_some_and(|e| e <= vol.end_block),
            "chunk: place",
        )?;
        let columns = width as u64 - u64::from(parity);
        must(
            parity == 0 || key.offset.is_multiple_of(columns),
            "chunk: not in whole rows",
        )?;
        let rows = if parity == 0 {
            key.offset
        } else {
            key.offset / columns
        };
        for (i, s) in c.stripes().enumerate() {
            must(
                s.first_block >= FIRST_DATA_BLOCK
                    && s.first_block
                        .checked_add(rows)
                        .is_some_and(|e| e <= MAX_TOTAL_BLOCKS - TAIL_BLOCKS),
                "chunk: place of a stripe",
            )?;
            must(s.device != END_DEVICE, "chunk: number of a member")?;
            must(
                c.stripes().take(i).all(|t| t.device != s.device),
                "chunk: two stripes on one member",
            )?;
        }
        Ok(c)
    }

    /// The three flags that say what may be in it.
    pub fn holds(&self) -> u8 {
        self.flags() & (CHUNK_SYSTEM | CHUNK_METADATA | CHUNK_DATA)
    }

    /// The kind that its group must have.
    pub fn group_kind(&self) -> Option<u8> {
        match self.holds() {
            CHUNK_SYSTEM => Some(GROUP_SYSTEM),
            CHUNK_METADATA => Some(GROUP_METADATA),
            CHUNK_DATA => Some(GROUP_DATA),
            CHUNK_MIXED => Some(GROUP_MIXED),
            _ => None,
        }
    }

    pub fn stripes(&self) -> impl Iterator<Item = Stripe> + use<'a> {
        self.0[Self::LEN..]
            .as_chunks::<STRIPE_LEN>()
            .0
            .iter()
            .map(|s| Stripe {
                device: get_u16(s, 0),
                first_block: get_u64(s, 2),
            })
    }
}

const CHUNK_MIXED: u8 = CHUNK_METADATA | CHUNK_DATA;

layout! {
    /// `(logical start, MIGRATE, 0)`. This item never gets longer.
    MigrateRef, MigrateMut, MIGRATE_FIELDS, len 20;
    0 from set_from: u16;
    2 to set_to: u16;
    4 to_block set_to_block: u64;
    12 cursor set_cursor: u64;
}

impl<'a> MigrateRef<'a> {
    pub fn parse(vol: &Volume, key: Key, b: &'a [u8]) -> Result<Self> {
        let m = Self::over(b)?;
        must(
            b.len() == Self::LEN && key.offset == 0,
            "move: length or key",
        )?;
        must(
            m.from() != END_DEVICE && m.to() != END_DEVICE,
            "move: number of a member",
        )?;
        // (No stripe is longer than its chunk; the exact end is asked with the chunk.)
        must(
            (FIRST_DATA_BLOCK..MAX_TOTAL_BLOCKS).contains(&m.to_block()),
            "move: target",
        )?;
        // Logical addresses, from the start of the chunk to its end.
        let size = vol.group_size();
        must(
            key.objectid >= size
                && key.objectid.is_multiple_of(size)
                && key.objectid < vol.end_block,
            "move: chunk",
        )?;
        must(
            m.cursor()
                .checked_sub(key.objectid)
                .is_some_and(|done| done <= size),
            "move: cursor",
        )?;
        Ok(m)
    }
}

layout! {
    /// `(hash of device_uuid, GONE, device_id)`. This item never gets longer.
    GoneRef, GoneMut, GONE_FIELDS, len 72;
    0 device_uuid set_device_uuid: [u8; 16];
    16 time set_time: i64;
    24 base_id set_base_id: u64;
    32 base_parent set_base_parent: u64;
    40 base_trees set_base_trees: u64;
    48 base_parent_trees set_base_parent_trees: u64;
    56 cursor_slot set_cursor_slot: u64;
    64 given_up set_given_up: u64;
}

impl<'a> GoneRef<'a> {
    pub fn parse(key: Key, b: &'a [u8]) -> Result<Self> {
        let g = Self::over(b)?;
        must(b.len() == Self::LEN, "gone: length of the item")?;
        must(key == Self::key(&g.device_uuid(), key.offset), "gone: key")?;
        must(key.offset < END_DEVICE.into(), "gone: number of the member")?;
        Ok(g)
    }

    pub fn key(device_uuid: &[u8; 16], device_id: u64) -> Key {
        Key::new(siphash24(b"nxfs-device-gone", device_uuid), GONE, device_id)
    }
}
