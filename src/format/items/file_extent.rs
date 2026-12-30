// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The file extent item (FORMAT 7.7; the table in NAMESPACE 2).

use super::Volume;
use super::extent::MAX_EXTENT;
use crate::format::fields::layout;
use crate::format::registry::*;
use crate::format::{BLOCK, FormatError, MAX_FILE, MAX_ITEM, Result, must};
use alloc::vec::Vec;

/// The most that one compressed extent holds, 64 KiB.
pub const MAX_LZ4_BLOCKS: u64 = 16;

layout! {
    /// `(inode, EXTENT_DATA, offset in the file)`.
    FileExtentRef, FileExtentMut, FILE_EXTENT_FIELDS, len 48;
    0 kind set_kind: u8;
    1 compression set_compression: u8;
    2 fixed_len set_fixed_len: u16;
    8 first_block set_first_block: u64;
    16 blocks set_blocks: u64;
    24 offset set_offset: u64;
    32 length set_length: u64;
    40 generation set_generation: u64;
}

impl<'a> FileExtentRef<'a> {
    /// The most that a file of this version can have inline.
    pub const MAX_INLINE: usize = MAX_ITEM - Self::LEN;

    /// Everything that NAMESPACE 2 says about the fields, for the item at
    /// `at` in the file.
    pub fn parse(vol: &Volume, at: u64, b: &'a [u8]) -> Result<Self> {
        let e = Self::parse_alone(b)?;
        vol.check_generation(e.generation())?;
        must(
            at.checked_add(e.length())
                .is_some_and(|end| end <= MAX_FILE + 1),
            "file extent: behind the end of all files",
        )?;
        if e.kind() == DATA_INLINE {
            must(at == 0, "file extent: inline, but not at the beginning")?;
        } else {
            must(
                at.is_multiple_of(BLOCK as u64),
                "file extent: not in whole blocks",
            )?;
        }
        if matches!(e.kind(), DATA_WRITTEN | DATA_PREALLOCATED) {
            vol.check_blocks(e.first_block(), e.blocks())?;
        }
        Ok(e)
    }

    /// As `parse`, but only what needs neither the volume nor the key.
    pub fn parse_alone(b: &'a [u8]) -> Result<Self> {
        const B: u64 = BLOCK as u64;
        let e = Self::over(b)?;
        let fixed = usize::from(e.fixed_len());
        must(
            b.len() <= MAX_ITEM && (Self::LEN..=b.len()).contains(&fixed),
            "file extent: length of the fixed part",
        )?;
        let (kind, compression) = (e.kind(), e.compression());
        if kind > DATA_LOST {
            return Err(FormatError::Unsupported {
                what: "kind of a file extent",
                number: kind.into(),
            });
        }
        if compression > COMPRESSION_LZ4 {
            return Err(FormatError::Unsupported {
                what: "compression",
                number: compression.into(),
            });
        }
        let compressed = compression == COMPRESSION_LZ4;
        must(
            !compressed || kind == DATA_WRITTEN,
            "file extent: compressed, but not written",
        )?;

        let (first, blocks) = (e.first_block(), e.blocks());
        let (offset, length) = (e.offset(), e.length());
        must(length > 0, "file extent: length 0")?;
        must(compressed || offset == 0, "file extent: offset inside")?;
        if kind == DATA_INLINE {
            must(
                e.inline().len() as u64 == length,
                "file extent: length of inline data",
            )?;
        } else {
            must(length.is_multiple_of(B), "file extent: not in whole blocks")?;
        }
        if matches!(kind, DATA_INLINE | DATA_LOST) {
            must(
                first == 0 && blocks == 0,
                "file extent: blocks where there are none",
            )?;
        } else if compressed {
            let end = offset.checked_add(length);
            must(
                (1..MAX_LZ4_BLOCKS).contains(&blocks)
                    && offset.is_multiple_of(B)
                    && end.is_some_and(|end| end <= MAX_LZ4_BLOCKS * B),
                "file extent: size of a compressed one",
            )?;
        } else {
            must(
                blocks <= MAX_EXTENT && length == blocks * B,
                "file extent: length and blocks",
            )?;
        }
        Ok(e)
    }

    /// The content, if `kind` says that it is here.
    pub fn inline(&self) -> &'a [u8] {
        self.0.get(self.fixed_len().into()..).unwrap_or(&[])
    }
}

/// A new item without inline data; all else must be set.
pub fn new_file_extent() -> Vec<u8> {
    let mut v = FileExtentRef::blank();
    FileExtentMut(&mut v).set_fixed_len(FileExtentRef::LEN as u16);
    v
}

/// The item of a file that stands in it as a whole. `None`: it is empty, or
/// too large.
pub fn new_inline(content: &[u8], generation: u64) -> Option<Vec<u8>> {
    if !(1..=FileExtentRef::MAX_INLINE).contains(&content.len()) {
        return None;
    }
    let mut v = new_file_extent();
    FileExtentMut(&mut v)
        .set_kind(DATA_INLINE)
        .set_length(content.len() as u64)
        .set_generation(generation);
    v.extend_from_slice(content);
    Some(v)
}
