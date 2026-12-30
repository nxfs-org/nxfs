// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// What stands in front of the LZ4 block of a compressed extent (NAMESPACE 2).
// The LZ4 block itself is not looked at here.

use super::fields::layout;
use super::items::file_extent::{FileExtentRef, MAX_LZ4_BLOCKS};
use super::{BLOCK, Result, must};

layout! {
    /// The first bytes of a compressed extent. The LZ4 block follows, then
    /// zeros up to a full block.
    Lz4HeadRef, Lz4HeadMut, LZ4_HEAD_FIELDS, len 8;
    0 length set_length: u32;
    4 compressed_len set_compressed_len: u32;
}

/// Blocks of an extent whose LZ4 block has so many bytes.
pub const fn lz4_extent_blocks(compressed_len: u32) -> u64 {
    (Lz4HeadRef::LEN as u64 + compressed_len as u64).div_ceil(BLOCK as u64)
}

impl<'a> Lz4HeadRef<'a> {
    /// `b` begins with the extent, `blocks` is its size in the file extent
    /// item. (The item in the extent tree can be longer, in RAID-Z.)
    pub fn parse(b: &'a [u8], blocks: u64) -> Result<Self> {
        let h = Self::over(b)?;
        let length = u64::from(h.length());
        must(
            length.is_multiple_of(BLOCK as u64)
                && (2..=MAX_LZ4_BLOCKS).contains(&(length / BLOCK as u64)),
            "compressed extent: length of the content",
        )?;
        must(h.compressed_len() > 0, "compressed extent: empty")?;
        must(
            lz4_extent_blocks(h.compressed_len()) == blocks,
            "compressed extent: number of blocks",
        )?;
        must(
            blocks < length / BLOCK as u64,
            "compressed extent: saves nothing",
        )?;
        Ok(h)
    }

    /// Does the content have what this item maps of it?
    pub fn check_mapping(&self, e: &FileExtentRef<'_>) -> Result<()> {
        let end = e.offset().checked_add(e.length());
        must(
            end.is_some_and(|end| end <= self.length().into()),
            "compressed extent: shorter than what the file maps",
        )
    }

    /// The LZ4 block. `None`: `b` was not all of the extent.
    pub fn lz4_block(&self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.compressed_len()).ok()?;
        self.0[Self::LEN..].get(..n)
    }
}

/// The header for a content of `length` bytes whose LZ4 block has
/// `compressed_len`. `None`: it must not be stored in this way, because it
/// saves no block, or because no compressed extent has such a length.
pub fn new_lz4_head(length: u32, compressed_len: u32) -> Option<[u8; Lz4HeadRef::LEN]> {
    let mut b = [0; Lz4HeadRef::LEN];
    Lz4HeadMut(&mut b)
        .set_length(length)
        .set_compressed_len(compressed_len);
    Lz4HeadRef::parse(&b, lz4_extent_blocks(compressed_len)).ok()?;
    Some(b)
}
