// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The structures of the disk format, version 1 (docs/v1/FORMAT.md): numbers,
//! places, and how to read and change them. Nothing here reads or writes a
//! device, and nothing here can panic on what a disk holds.
//!
//! Three rules (docs/v1/COMPATIBILITY.md 4 and 5):
//! - A structure is read through a `…Ref` over its bytes and changed through a
//!   `…Mut` over the same bytes, one field at a time. There is no function that
//!   writes a structure again from what was understood of it. So bytes of a
//!   later version always stay.
//! - A value outside its range is `Damaged`. A number that this version does
//!   not know is `Unsupported`. One never becomes the other.
//! - Every number and every offset stands in one place only.

pub mod feature;
pub mod fields;
pub mod items;
pub mod key;
pub mod label;
pub mod lz4_head;
pub mod node;
pub mod pool_choice;
pub mod ptr;
pub mod records;
pub mod records_pool;
pub mod records_volume;
pub mod registry;
pub mod sealed;
pub mod slot;
pub mod slot_pool;
pub mod stream;
pub mod unlock;

#[cfg(test)]
mod choice_tests;
#[cfg(test)]
mod item_tests;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod lz4_head_tests;
#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod record_tests;
#[cfg(test)]
mod rule_tests;
#[cfg(test)]
mod slot_tests;
#[cfg(test)]
mod unlock_tests;
#[cfg(test)]
mod vector_tests;

use crate::error::NxfsError;

pub use key::{KEY_LEN, Key};
pub use ptr::TreePtr;

/// Bytes of a block.
pub const BLOCK: usize = 4096;
/// Commit slots in a ring.
pub const RING_SLOTS: u64 = 16;
/// First block of commit ring A.
pub const RING_A: u64 = 17;
/// First block of the data region.
pub const FIRST_DATA_BLOCK: u64 = 64;
/// Blocks behind the data region: the last label and ring B.
pub const TAIL_BLOCKS: u64 = 1 + RING_SLOTS;
/// Smallest volume. (Test builds also make smaller ones.)
#[cfg(not(any(test, feature = "test-internals")))]
pub const MIN_TOTAL_BLOCKS: u64 = 4096;
#[cfg(any(test, feature = "test-internals"))]
pub const MIN_TOTAL_BLOCKS: u64 = 1024;
pub const MAX_TOTAL_BLOCKS: u64 = 1 << 48;
/// `total_blocks` of a pool: the space of logical addresses.
pub const POOL_TOTAL_BLOCKS: u64 = 1 << 47;
/// Smallest group. (Test builds have smaller ones, to have many of them.)
#[cfg(not(any(test, feature = "test-internals")))]
pub const MIN_GROUP_BLOCKS: u32 = 1 << 15;
#[cfg(any(test, feature = "test-internals"))]
pub const MIN_GROUP_BLOCKS: u32 = 1 << 8;
pub const MAX_GROUP_BLOCKS: u32 = 1 << 18;
/// The largest number of a commit.
pub const MAX_GENERATION: u64 = (1 << 48) - 1;
/// The highest level of a node; a tree has at most one more.
pub const MAX_LEVEL: u8 = 15;
/// The largest item, so that two always fit into a node.
pub const MAX_ITEM: usize = 1967;

pub const FIRST_SUBVOL: u64 = 256;
/// `next_subvol_id` at its end: no more subvolumes can be made.
pub const END_SUBVOL: u64 = 1 << 47;
pub const ROOT_INODE: u64 = 256;
/// `next_ino` at its end.
pub const END_INODE: u64 = u64::MAX - 1;
pub const FIRST_DIR_INDEX: u64 = 2;
/// The largest file, and the largest offset behind the end of one.
pub const MAX_FILE: u64 = (1 << 63) - 1;
/// `next index` of a folder at its end.
pub const END_DIR_INDEX: u64 = u64::MAX;
/// `next_device_id` of a pool at its end.
pub const END_DEVICE: u16 = u16::MAX;
/// Members of a pool.
pub const MAX_MEMBERS: usize = 16;
/// The longest name of a file, an attribute or a subvolume.
pub const MAX_NAME: usize = 255;

/// What is wrong with some bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatError {
    /// A value that no version writes.
    Damaged(&'static str),
    /// A number that this version does not know. Which feature explains it, if
    /// any, is not known here (COMPATIBILITY 5).
    Unsupported { what: &'static str, number: u64 },
}

pub type Result<T> = core::result::Result<T, FormatError>;

impl From<FormatError> for NxfsError {
    fn from(e: FormatError) -> Self {
        match e {
            FormatError::Damaged(_) => NxfsError::Corrupted,
            FormatError::Unsupported { .. } => NxfsError::NotSupported,
        }
    }
}

impl core::fmt::Display for FormatError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FormatError::Damaged(what) => write!(f, "damaged: {what}"),
            FormatError::Unsupported { what, number } => {
                write!(f, "not known to this version: {what} {number}")
            }
        }
    }
}

/// `Damaged(what)`, unless `right`.
pub(crate) fn must(right: bool, what: &'static str) -> Result<()> {
    if right {
        Ok(())
    } else {
        Err(FormatError::Damaged(what))
    }
}

pub fn get_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub fn get_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
pub fn get_u64(b: &[u8], o: usize) -> u64 {
    let mut a = [0; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}
pub fn put_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
