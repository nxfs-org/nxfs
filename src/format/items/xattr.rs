// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Extended attributes (FORMAT 7.7, NAMESPACE 4). A list like those of names.

use super::names::{CHAIN_GOES_ON, Entry, List};
use super::{Bytes, Volume};
use crate::format::registry::{VALUE_IN_EXTENTS, VALUE_INLINE};
use crate::format::{BLOCK, FormatError, Result, get_u64, must};
use alloc::vec::Vec;

/// The largest value that stands in the item.
pub const MAX_INLINE_VALUE: usize = 1024;
/// The largest value at all, 1 MiB.
pub const MAX_VALUE: u32 = 1 << 20;
pub const MAX_RUNS: usize = 32;
/// Generation and number of the runs, then so many bytes for each.
const RUNS_HEAD: usize = 9;
const RUN: usize = 16;

/// `(inode, XATTR, hash)`.
#[derive(Clone, Copy, Debug)]
pub struct Attributes<'a> {
    pub flags: u8,
    pub entries: List<'a, Attribute<'a>>,
}

/// One attribute, as it stands there: also of a kind that is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attribute<'a> {
    pub name: &'a [u8],
    pub kind: u8,
    pub value_len: u32,
    pub stored: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Inline(&'a [u8]),
    InExtents(Runs<'a>),
}

/// Where a long value is.
#[derive(Clone, Copy, Debug)]
pub struct Runs<'a> {
    pub generation: u64,
    runs: &'a [u8],
}

impl<'a> Runs<'a> {
    /// First block and number of blocks of each run.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        self.runs
            .as_chunks::<RUN>()
            .0
            .iter()
            .map(|r| (get_u64(r, 0), get_u64(r, 8)))
    }

    /// Blocks of all runs together.
    pub fn blocks(&self) -> u64 {
        self.iter().fold(0, |sum, (_, n)| sum.saturating_add(n))
    }

    pub fn append_to(generation: u64, runs: &[(u64, u64)], v: &mut Vec<u8>) {
        debug_assert!((1..=MAX_RUNS).contains(&runs.len()));
        v.extend_from_slice(&generation.to_le_bytes());
        v.push(runs.len() as u8);
        for (first, blocks) in runs {
            v.extend_from_slice(&first.to_le_bytes());
            v.extend_from_slice(&blocks.to_le_bytes());
        }
    }
}

impl<'a> Entry<'a> for Attribute<'a> {
    fn cut(b: &mut Bytes<'a>) -> Option<Result<Self>> {
        let name = b.short()?;
        let (kind, value_len) = (b.field()?, b.field()?);
        let stored_len: u16 = b.field()?;
        let a = Attribute {
            name,
            kind,
            value_len,
            stored: b.take(stored_len.into())?,
        };
        let right = !name.is_empty() && !name.contains(&0);
        Some(must(right, "attribute: name").map(|()| a))
    }
    fn append_to(&self, v: &mut Vec<u8>) {
        v.push(self.name.len() as u8);
        v.extend_from_slice(self.name);
        v.push(self.kind);
        v.extend_from_slice(&self.value_len.to_le_bytes());
        v.extend_from_slice(&(self.stored.len() as u16).to_le_bytes());
        v.extend_from_slice(self.stored);
    }
}

impl<'a> Attribute<'a> {
    /// Blocks that the whole value needs.
    pub fn blocks_needed(&self) -> u64 {
        u64::from(self.value_len).div_ceil(BLOCK as u64)
    }

    /// Where the value is. A long value may have *fewer* blocks than it needs:
    /// that is so while its file is being deleted (NAMESPACE 4). Who reads it
    /// compares `blocks` with `blocks_needed`.
    pub fn value(&self, vol: &Volume) -> Result<Value<'a>> {
        let value = self.value_alone()?;
        if let Value::InExtents(r) = &value {
            vol.check_generation(r.generation)?;
            for (first, blocks) in r.iter() {
                vol.check_blocks(first, blocks)?;
            }
        }
        Ok(value)
    }

    /// As `value`, but only what can be seen without the volume.
    pub fn value_alone(&self) -> Result<Value<'a>> {
        match self.kind {
            VALUE_INLINE => {
                must(
                    self.stored.len() <= MAX_INLINE_VALUE
                        && self.stored.len() == self.value_len as usize,
                    "attribute: length of the value",
                )?;
                Ok(Value::Inline(self.stored))
            }
            VALUE_IN_EXTENTS => {
                must(
                    (MAX_INLINE_VALUE as u32 + 1..=MAX_VALUE).contains(&self.value_len),
                    "attribute: length of the value",
                )?;
                let Some((head, runs)) = self.stored.split_at_checked(RUNS_HEAD) else {
                    return Err(FormatError::Damaged("attribute: runs"));
                };
                let n = usize::from(head[8]);
                must(
                    (1..=MAX_RUNS).contains(&n) && runs.len() == n * RUN,
                    "attribute: runs",
                )?;
                let r = Runs {
                    generation: get_u64(head, 0),
                    runs,
                };
                must(
                    r.iter().all(|(_, blocks)| blocks != 0) && r.blocks() <= self.blocks_needed(),
                    "attribute: number of blocks",
                )?;
                Ok(Value::InExtents(r))
            }
            k => Err(FormatError::Unsupported {
                what: "kind of an attribute value",
                number: k.into(),
            }),
        }
    }
}

impl<'a> Attributes<'a> {
    /// The names can be listed then, and an entry of an unknown kind can be
    /// passed over.
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let entries = List::read(b, 1)?;
        Ok(Attributes {
            flags: b[0],
            entries,
        })
    }

    pub fn goes_on(&self) -> bool {
        self.flags & CHAIN_GOES_ON != 0
    }

    pub fn check_values(&self, vol: &Volume) -> Result<()> {
        // Damage in one counts more than an unknown kind in another.
        let mut unknown = Ok(());
        for a in self.entries.iter() {
            match a.value(vol) {
                Ok(_) => {}
                Err(e @ FormatError::Damaged(_)) => return Err(e),
                Err(e) => unknown = Err(e),
            }
        }
        unknown
    }
}
