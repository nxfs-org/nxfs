// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Extent items (FORMAT 7.2), and what a mapping needs of its item.

use super::super::format::{Key, Result};
use crate::error::NxfsError;
use crate::format::items::extent::{
    CRC_KIND_CRC32C, EXTENT_IS_NODE, EXTENT_OF_DATA, EXTENT_OF_LZ4, ExtentMut, ExtentRef,
};
use crate::format::registry::{OWNER_DATA, OWNER_ENCRYPTED_DATA, OWNER_NODE};
use alloc::vec::Vec;

/// Flags of an extent item.
pub const EXT_DATA: u32 = EXTENT_OF_DATA;
pub const EXT_META: u32 = EXTENT_IS_NODE;
pub const EXT_LZ4: u32 = EXTENT_OF_LZ4;

/// Whom an extent belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackRef {
    Meta {
        owner: u64,
        level: u8,
    },
    /// The first creator. (Snapshots and clones can have it as well.)
    Data {
        subvol: u64,
        ino: u64,
        offset: u64,
    },
    /// Data of an encrypted subvolume: neither the inode nor the offset may
    /// stand in the open.
    Encrypted {
        subvol: u64,
    },
}

impl BackRef {
    /// The tree (metadata) or subvolume (data) the extent was made for.
    pub fn owner(&self) -> u64 {
        match *self {
            BackRef::Meta { owner, .. } => owner,
            BackRef::Data { subvol, .. } | BackRef::Encrypted { subvol } => subvol,
        }
    }

    /// The subvolume of a data extent, plain or encrypted.
    pub fn data_subvol(&self) -> Option<u64> {
        match *self {
            BackRef::Data { subvol, .. } | BackRef::Encrypted { subvol } => Some(subvol),
            BackRef::Meta { .. } => None,
        }
    }

    /// Whether data of a plain subvolume (`None`), or of the encrypted one with
    /// this number, can have this owner.
    pub fn fits(&self, key_owner: Option<u64>) -> bool {
        match (*self, key_owner) {
            (BackRef::Data { .. }, None) => true,
            (BackRef::Encrypted { subvol }, Some(id)) => subvol == id,
            _ => false,
        }
    }
}

/// The fields of an extent item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtentItem {
    pub refcount: u64,
    pub flags: u32,
    pub generation: u64,
    pub backref: BackRef,
    /// CRC of the node, as in the pointers to it; 0 for data.
    pub crc: u32,
}

impl ExtentItem {
    /// For an extent that has no item yet.
    pub fn encode(&self) -> Vec<u8> {
        let mut b = ExtentRef::blank();
        // (A blank item has the right length.)
        let _ = self.put(&mut b);
        b
    }

    /// Change the stored item `b`. What this version does not know stays.
    pub fn put(&self, b: &mut [u8]) -> Result<()> {
        let mut e = ExtentMut::over(b)?;
        e.set_references(self.refcount)
            .set_generation(self.generation)
            .set_flags(self.flags);
        let (kind, crc_kind, level, owner, ino, offset) = match self.backref {
            BackRef::Meta { owner, level } => (OWNER_NODE, CRC_KIND_CRC32C, level, owner, 0, 0),
            BackRef::Data {
                subvol,
                ino,
                offset,
            } => (OWNER_DATA, 0, 0, subvol, ino, offset),
            BackRef::Encrypted { subvol } => (OWNER_ENCRYPTED_DATA, 0, 0, subvol, 0, 0),
        };
        e.set_owner_kind(kind)
            .set_crc_kind(crc_kind)
            .set_level(level)
            .set_owner(owner)
            .set_inode(ino)
            .set_file_offset(offset);
        e.set_crc(if kind == OWNER_NODE { self.crc } else { 0 });
        Ok(())
    }

    pub fn decode(k: &Key, b: &[u8]) -> Result<Self> {
        let e = ExtentRef::parse_alone(*k, b)?;
        let backref = match e.owner_kind() {
            OWNER_NODE => BackRef::Meta {
                owner: e.owner(),
                level: e.level(),
            },
            OWNER_DATA => BackRef::Data {
                subvol: e.owner(),
                ino: e.inode(),
                offset: e.file_offset(),
            },
            _ => BackRef::Encrypted { subvol: e.owner() },
        };
        Ok(Self {
            refcount: e.references(),
            flags: e.flags(),
            generation: e.generation(),
            backref,
            crc: e.crc(),
        })
    }

    pub fn is_node(&self) -> bool {
        self.flags & EXT_META != 0
    }
}

/// Set only the reference count of the stored item `b`.
pub(super) fn set_references(b: &mut [u8], n: u64) -> Result<()> {
    ExtentMut::over(b)?.set_references(n);
    Ok(())
}

/// The CRC of the node of generation `generation` in the stored item `b` of the
/// extent at `k` is `crc` now. `false`: it is not the item of such a node.
pub(super) fn set_node_crc(k: &Key, b: &mut [u8], generation: u64, crc: u32) -> Result<bool> {
    let e = ExtentRef::parse_alone(*k, b)?;
    let its = e.owner_kind() == OWNER_NODE && e.generation() == generation;
    if its {
        ExtentMut::over(b)?.set_crc(crc);
    }
    Ok(its)
}

/// Blocks that a file, or the value of an attribute, has, and since when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub start: u64,
    pub len: u64,
    pub generation: u64,
}

impl Mapping {
    pub fn end(&self) -> Result<u64> {
        self.start.checked_add(self.len).ok_or(NxfsError::Corrupted)
    }
}
