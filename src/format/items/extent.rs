// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Items of the extent and the group tree (FORMAT 7.2 and 7.3).

use super::{Volume, is_inode, is_subvol};
use crate::format::fields::layout;
use crate::format::registry::*;
use crate::format::{BLOCK, FIRST_SUBVOL, FormatError, Key, MAX_FILE, MAX_LEVEL, Result, must};

pub const EXTENT_OF_DATA: u32 = 1;
pub const EXTENT_IS_NODE: u32 = 1 << 1;
pub const EXTENT_OF_LZ4: u32 = 1 << 2;

/// The longest extent, 16 MiB.
pub const MAX_EXTENT: u64 = 4096;
/// "The field `crc` is a CRC32C."
pub const CRC_KIND_CRC32C: u8 = 1;
/// `file_offset` of the value of an attribute.
pub const OFFSET_OF_ATTRIBUTE: u64 = 1 << 63;

/// Can data belong to this place in a file, or to an attribute of it?
pub fn check_creator(subvol: u64, inode: u64, offset: u64) -> Result<()> {
    must(is_subvol(subvol) && is_inode(inode), "extent: owner")?;
    must(
        offset <= OFFSET_OF_ATTRIBUTE && offset.is_multiple_of(BLOCK as u64),
        "extent: offset in the file",
    )
}

layout! {
    /// `(start, EXTENT, length)`. This item never gets longer.
    ExtentRef, ExtentMut, EXTENT_FIELDS, len 56;
    0 references set_references: u64;
    8 generation set_generation: u64;
    16 flags set_flags: u32;
    20 crc set_crc: u32;
    24 owner_kind set_owner_kind: u8;
    25 level set_level: u8;
    26 crc_kind set_crc_kind: u8;
    32 owner set_owner: u64;
    40 inode set_inode: u64;
    48 file_offset set_file_offset: u64;
}

impl<'a> ExtentRef<'a> {
    pub fn parse(vol: &Volume, key: Key, b: &'a [u8]) -> Result<Self> {
        let e = Self::parse_alone(key, b)?;
        vol.check_blocks(key.objectid, key.offset)?;
        vol.check_generation(e.generation())?;
        // A later tree has extent items too.
        let owner = e.owner();
        let later_tree = (FIRST_LATER_TREE..FIRST_SUBVOL).contains(&owner);
        match e.owner_kind() {
            OWNER_NODE => must(is_subvol(owner) || later_tree, "extent: owner")?,
            OWNER_DATA if later_tree => {}
            OWNER_DATA => check_creator(owner, e.inode(), e.file_offset())?,
            _ => must(is_subvol(owner), "extent: owner")?,
        }
        Ok(e)
    }

    /// As `parse`, but only what needs neither the volume nor the meaning of
    /// the owner's number.
    pub fn parse_alone(key: Key, b: &'a [u8]) -> Result<Self> {
        let e = Self::over(b)?;
        must(b.len() == Self::LEN, "extent: length of the item")?;
        must(
            (1..=MAX_EXTENT).contains(&key.offset),
            "extent: number of blocks",
        )?;
        must(e.references() > 0, "extent: no reference")?;
        let known = e.flags() & (EXTENT_OF_DATA | EXTENT_IS_NODE | EXTENT_OF_LZ4);
        match e.owner_kind() {
            OWNER_NODE => {
                must(key.offset == 1, "extent: a node of several blocks")?;
                must(known == EXTENT_IS_NODE, "extent: flags of a node")?;
                must(e.level() <= MAX_LEVEL, "extent: level")?;
                match e.crc_kind() {
                    CRC_KIND_CRC32C => {}
                    0 => return Err(FormatError::Damaged("extent: node without CRC")),
                    k => {
                        return Err(FormatError::Unsupported {
                            what: "kind of a checksum",
                            number: k.into(),
                        });
                    }
                }
                must(e.inode() == 0 && e.file_offset() == 0, "extent: of a node")?;
            }
            kind @ (OWNER_DATA | OWNER_ENCRYPTED_DATA) => {
                must(
                    known & !EXTENT_OF_LZ4 == EXTENT_OF_DATA,
                    "extent: flags of data",
                )?;
                must(
                    e.crc() == 0 && e.level() == 0 && e.crc_kind() == 0,
                    "extent: data with fields of a node",
                )?;
                if kind == OWNER_ENCRYPTED_DATA {
                    must(
                        e.inode() == 0 && e.file_offset() == 0,
                        "extent: encrypted data that shows its file",
                    )?;
                }
            }
            0 => return Err(FormatError::Damaged("extent: kind of an owner")),
            k => {
                return Err(FormatError::Unsupported {
                    what: "kind of an owner",
                    number: k.into(),
                });
            }
        }
        Ok(e)
    }

    pub fn is_node(&self) -> bool {
        self.owner_kind() == OWNER_NODE
    }
}

// The offset of an attribute lies behind every offset of a file.
const _: () = assert!(OFFSET_OF_ATTRIBUTE == MAX_FILE + 1);

layout! {
    /// `(start, GROUP, length)`.
    GroupRef, GroupMut, GROUP_FIELDS, len 64;
    0 used set_used: u64;
    8 bitmap_start set_bitmap_start: u64;
    16 kind set_kind: u8;
    17 valid set_valid: u8;
    18 written set_written: u8;
    24 crcs set_crcs: [u32; 8];
}

impl<'a> GroupRef<'a> {
    pub fn parse(vol: &Volume, key: Key, b: &'a [u8]) -> Result<Self> {
        Self::parse_in(vol.group_size(), vol.end_block, key, b)
    }

    /// `parse` for whole groups of `size` blocks in a volume that ends at
    /// `end_block`.
    /// (How long the group must be, and that `used` fits its part of the data
    /// region, needs more than this item.)
    pub(crate) fn parse_in(size: u64, end_block: u64, key: Key, b: &'a [u8]) -> Result<Self> {
        let g = Self::over(b)?;
        must(
            key.objectid.is_multiple_of(size) && (1..=size).contains(&key.offset),
            "group: place",
        )?;
        let end = key.objectid.checked_add(key.offset);
        must(end.is_some_and(|e| e <= end_block), "group: place")?;
        // (`used` can be any number: one that does not fit closes the group.)
        match g.kind() {
            GROUP_MIXED | GROUP_METADATA | GROUP_DATA | GROUP_SYSTEM => {}
            0 => return Err(FormatError::Damaged("group: kind")),
            k => {
                return Err(FormatError::Unsupported {
                    what: "kind of a group",
                    number: k.into(),
                });
            }
        }
        // One bit for each block. (Tests have smaller groups, with one bitmap too.)
        let bitmaps = (size / (8 * BLOCK as u64)).max(1);
        super::check_run(g.bitmap_start(), 2 * bitmaps, size, end_block)?;
        let beyond = |bits: u8| u64::from(bits) >> bitmaps != 0;
        must(
            !beyond(g.valid()) && !beyond(g.written()),
            "group: bits of bitmap blocks that do not exist",
        )?;
        Ok(g)
    }
}
