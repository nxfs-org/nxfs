// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Pointers to nodes (FORMAT 4).

use super::fields::Field;
use super::registry::{NODE_ENCRYPTED, NODE_PLAIN};
use super::{FormatError, MAX_GENERATION, MAX_LEVEL, Result, must};
use crate::error::NxfsError;

/// Bytes of a pointer to a plain node.
pub const PTR_LEN: usize = 24;
/// Bytes of a pointer with the tag of an encrypted node.
pub const TAGGED_PTR_LEN: usize = 40;

/// What a pointer says. The CRC proves the node: a copy with another one is a
/// wrong copy, although it may be a perfect older node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TreePtr {
    pub block: u64,
    pub generation: u64,
    pub crc: u32,
    pub level: u8,
    pub kind: u8,
    pub fill: u16,
    /// Kind 2 only.
    pub tag: [u8; 16],
}

impl TreePtr {
    pub const NONE: Self = TreePtr {
        block: 0,
        generation: 0,
        crc: 0,
        level: 0,
        kind: 0,
        fill: 0,
        tag: [0; 16],
    };

    /// "None": block 0, whatever the other fields say.
    pub fn is_none(&self) -> bool {
        self.block == 0
    }

    /// Does it lead to the same node? The CRC and `fill` of a pointer that was
    /// read in the running transaction are not known yet.
    pub fn same_node(&self, other: &Self) -> bool {
        (self.block, self.generation, self.level, self.kind)
            == (other.block, other.generation, other.level, other.kind)
    }

    /// To a node of the running transaction. CRC, `fill` and tag are 0 until
    /// the commit closes the node.
    pub fn open(block: u64, generation: u64, level: u8, kind: u8) -> Self {
        TreePtr {
            block,
            generation,
            level,
            kind,
            ..Self::default()
        }
    }

    /// The form of 24 bytes.
    pub fn encode(&self, b: &mut [u8]) {
        self.put_plain(b, 0);
    }

    /// Reads the form of 24 bytes. What a pointer must be to be followed, the
    /// caller asks (`check`); a pointer to nothing is right.
    pub fn decode(b: &[u8]) -> core::result::Result<Self, NxfsError> {
        if b.len() < PTR_LEN {
            return Err(NxfsError::Corrupted);
        }
        let p = Self::get_plain(b, 0);
        if p.is_none() {
            return Ok(Self::default());
        }
        p.check(MAX_GENERATION)?;
        Ok(p)
    }

    /// The form of 40 bytes, with a place for the tag. That of a pointer to a
    /// plain node is reserved and stays as it is.
    pub fn encode_tagged(&self, b: &mut [u8]) {
        Ptr40(*self).put(b, 0);
    }

    /// Reads the form of 40 bytes, as `decode` does.
    pub fn decode_tagged(b: &[u8]) -> core::result::Result<Self, NxfsError> {
        let b = b.get(..TAGGED_PTR_LEN).ok_or(NxfsError::Corrupted)?;
        let p = Ptr40::get(b, 0).0;
        if p.is_none() {
            return Ok(Self::default());
        }
        p.check(MAX_GENERATION)?;
        Ok(p)
    }

    /// Is this a pointer that can be followed? `newest` is the generation of
    /// the slot. (Whether the block lies in the data region, the caller asks.)
    pub fn check(&self, newest: u64) -> Result<()> {
        must(!self.is_none(), "pointer: none")?;
        match self.kind {
            NODE_PLAIN | NODE_ENCRYPTED => {}
            0 => return Err(FormatError::Damaged("pointer: kind")),
            k => {
                return Err(FormatError::Unsupported {
                    what: "kind of a tree pointer",
                    number: k.into(),
                });
            }
        }
        must(self.level <= MAX_LEVEL, "pointer: level")?;
        must(
            (1..=newest.min(MAX_GENERATION)).contains(&self.generation),
            "pointer: generation",
        )
    }

    fn get_plain(b: &[u8], off: usize) -> Self {
        TreePtr {
            block: u64::get(b, off),
            generation: u64::get(b, off + 8),
            crc: u32::get(b, off + 16),
            level: b[off + 20],
            kind: b[off + 21],
            fill: u16::get(b, off + 22),
            tag: [0; 16],
        }
    }

    fn put_plain(&self, b: &mut [u8], off: usize) {
        self.block.put(b, off);
        self.generation.put(b, off + 8);
        self.crc.put(b, off + 16);
        b[off + 20] = self.level;
        b[off + 21] = self.kind;
        self.fill.put(b, off + 22);
    }
}

/// A place of 24 bytes: only plain nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Ptr24(pub TreePtr);

impl Field for Ptr24 {
    const SIZE: usize = PTR_LEN;
    fn get(b: &[u8], off: usize) -> Self {
        Ptr24(TreePtr::get_plain(b, off))
    }
    fn put(self, b: &mut [u8], off: usize) {
        self.0.put_plain(b, off);
    }
}

/// A place of 40 bytes for a pointer of either kind. For kind 1 the last 16
/// bytes are reserved: not looked at, and left as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Ptr40(pub TreePtr);

impl Field for Ptr40 {
    const SIZE: usize = TAGGED_PTR_LEN;
    fn get(b: &[u8], off: usize) -> Self {
        let mut p = TreePtr::get_plain(b, off);
        if p.kind == NODE_ENCRYPTED {
            p.tag = Field::get(b, off + PTR_LEN);
        }
        Ptr40(p)
    }
    fn put(self, b: &mut [u8], off: usize) {
        if self.0.is_none() {
            b[off..off + TAGGED_PTR_LEN].fill(0);
            return;
        }
        self.0.put_plain(b, off);
        if self.0.kind == NODE_ENCRYPTED {
            self.0.tag.put(b, off + PTR_LEN);
        }
    }
}
