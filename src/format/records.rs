// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Records of the commit slot (FORMAT 3.2).

use super::fields::layout;
use super::registry::{FEATURES, RECORD_FEATURES, RECORDS};
use super::slot::{RECORDS_END, SlotRef};
use super::{BLOCK, FormatError, Result, get_u16, get_u32, must, put_u16, put_u32};
use crate::engine::{try_push, try_vec_from_slice};
use alloc::vec::Vec;

/// `tag u16 | class u8 | version u8 | len u32` in front of each record.
const HEADER: usize = 8;

/// One record. Its bytes stay as they are, also if nobody here knows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub tag: u16,
    pub class: u8,
    pub version: u8,
    pub data: Vec<u8>,
}

impl Record {
    fn room(&self) -> usize {
        HEADER + self.data.len().next_multiple_of(8)
    }
}

/// A record as it stands in the slot.
#[derive(Clone, Copy)]
pub struct RecordRef<'a> {
    pub tag: u16,
    pub class: u8,
    pub version: u8,
    pub data: &'a [u8],
    /// Where `data` begins in the slot.
    at: usize,
}

/// Goes through the records of a slot. (Without memory: a mount and a commit must
/// not depend on it here.)
#[derive(Clone, Copy)]
pub struct Walk<'a> {
    slot: &'a [u8],
    first: usize,
    at: usize,
}

impl<'a> Walk<'a> {
    pub fn new(slot: &SlotRef<'a>) -> Result<Self> {
        let first = slot.records_at()?;
        Ok(Walk {
            slot: slot.bytes(),
            first,
            at: first,
        })
    }

    pub fn next_record(&mut self) -> Result<Option<RecordRef<'a>>> {
        let (b, at) = (self.slot, self.at);
        if at + HEADER > RECORDS_END || get_u16(b, at) == 0 {
            return Ok(None);
        }
        let len = get_u32(b, at + 4) as usize;
        let data = at + HEADER;
        // `len` < 2^32, so this cannot overflow where usize has 64 bits;
        // where it has 32, the first test stops it.
        must(len <= RECORDS_END, "record: too long")?;
        let end = data + len.next_multiple_of(8);
        must(end <= RECORDS_END, "record: goes over the end")?;
        let tag = get_u16(b, at);
        let mut before = self.first;
        while before < at {
            must(get_u16(b, before) != tag, "record: tag occurs twice")?;
            let len = get_u32(b, before + 4) as usize;
            before += HEADER + len.next_multiple_of(8);
        }
        self.at = end;
        Ok(Some(RecordRef {
            tag,
            class: b[at + 2],
            version: b[at + 3],
            data: &b[data..data + len],
            at: data,
        }))
    }

    /// Record `tag`, if all records are right in themselves.
    pub fn find(slot: &SlotRef<'a>, tag: u16) -> Result<Option<RecordRef<'a>>> {
        let mut walk = Walk::new(slot)?;
        let mut found = None;
        while let Some(r) = walk.next_record()? {
            if r.tag == tag {
                found = Some(r);
            }
        }
        Ok(found)
    }
}

/// The records of a slot, in their order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Records(Vec<Record>);

/// The records of a commit do not fit into its slot. The call that caused it
/// changes nothing and fails with `Invalid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoRoom;

impl Records {
    /// `NoMem` says nothing about the slot.
    pub fn read(slot: &SlotRef<'_>) -> crate::error::Result<Self> {
        let mut walk = Walk::new(slot)?;
        let mut list: Vec<Record> = Vec::new();
        while let Some(r) = walk.next_record()? {
            let r = Record {
                tag: r.tag,
                class: r.class,
                version: r.version,
                data: try_vec_from_slice(r.data)?,
            };
            try_push(&mut list, r)?;
        }
        Ok(Records(list))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Record> {
        self.0.iter()
    }

    pub fn get(&self, tag: u16) -> Option<&Record> {
        self.0.iter().find(|r| r.tag == tag)
    }

    #[cfg(test)]
    pub(super) fn push(&mut self, r: Record) {
        self.0.push(r);
    }

    /// Gives a record that this version knows new contents. No data: the
    /// record goes.
    pub fn set(&mut self, tag: u16, data: Vec<u8>) {
        if data.is_empty() {
            self.0.retain(|r| r.tag != tag);
            return;
        }
        let Some(&(_, class, version, _)) = RECORDS.iter().find(|r| r.0 == tag) else {
            return;
        };
        if let Some(r) = self.0.iter_mut().find(|r| r.tag == tag) {
            r.version = version;
            r.data = data;
        } else {
            self.0.push(Record {
                tag,
                class,
                version,
                data,
            });
        }
    }

    /// Writes all records into a slot, behind its fixed part, and zeros up to
    /// its CRC. If they do not fit, names of features are left out, from the
    /// highest bit down; the bits are what counts.
    pub fn write(&self, slot: &mut [u8; BLOCK]) -> core::result::Result<(), NoRoom> {
        let from = SlotRef::over(slot)
            .and_then(|s| s.records_at())
            .map_err(|_| NoRoom)?;
        let room = RECORDS_END - from;
        let size = |list: &[Record]| list.iter().map(Record::room).sum::<usize>();
        let mut list = alloc::borrow::Cow::Borrowed(&self.0[..]);
        while size(&list) > room {
            let uses = list
                .to_mut()
                .iter_mut()
                .find(|r| r.tag == RECORD_FEATURES)
                .ok_or(NoRoom)?;
            uses.data = without_last_name(&uses.data).ok_or(NoRoom)?;
        }
        slot[from..super::label::CRC_AT].fill(0);
        let mut at = from;
        for r in list.iter() {
            put_u16(slot, at, r.tag);
            slot[at + 2] = r.class;
            slot[at + 3] = r.version;
            put_u32(slot, at + 4, r.data.len() as u32);
            slot[at + HEADER..at + HEADER + r.data.len()].copy_from_slice(&r.data);
            at += r.room();
        }
        Ok(())
    }
}

layout! {
    /// One feature in record 1. Its name follows.
    UseRef, UseMut, USE_FIELDS, len 16;
    0 class set_class: u8;
    1 bit set_bit: u8;
    3 name_len set_name_len: u8;
    8 count set_count: u64;
}

/// Longest name of a feature.
pub const MAX_FEATURE_NAME: usize = 24;
/// `count` of a feature that is not counted.
pub const NOT_COUNTED: u64 = u64::MAX;

impl<'a> UseRef<'a> {
    /// `None` if the slot had no room for it, or if it is no text.
    pub fn name(&self) -> Option<&'a str> {
        let n = usize::from(self.name_len());
        let name = self.bytes().get(Self::LEN..Self::LEN + n)?;
        core::str::from_utf8(name).ok().filter(|s| !s.is_empty())
    }
}

/// The first entry in `data`, which is not empty, and what comes after it.
fn first_use(data: &[u8]) -> Result<(UseRef<'_>, &[u8])> {
    let n = usize::from(UseRef::over(data)?.name_len());
    must(n <= MAX_FEATURE_NAME, "features: length of a name")?;
    let (one, next) = data
        .split_at_checked(UseRef::LEN + n.next_multiple_of(8))
        .ok_or(FormatError::Damaged("features: an entry is cut off"))?;
    Ok((UseRef::over(one)?, next))
}

/// The entries of record 1.
pub fn feature_uses(data: &[u8]) -> Result<Vec<UseRef<'_>>> {
    let mut list = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (one, next) = first_use(rest)?;
        list.push(one);
        rest = next;
    }
    Ok(list)
}

/// The entry of one feature, if all entries are right in themselves; and where it
/// stands in `data`. The last one counts if there are several.
pub fn find_use(data: &[u8], class: u8, bit: u8) -> Result<Option<(usize, UseRef<'_>)>> {
    let mut found = None;
    let mut rest = data;
    while !rest.is_empty() {
        let (one, next) = first_use(rest)?;
        if (one.class(), one.bit()) == (class, bit) {
            found = Some((data.len() - rest.len(), one));
        }
        rest = next;
    }
    Ok(found)
}

/// Puts the use count of a feature into the slot `b`, where it stands. `false`: it has
/// none there, or its records are damaged.
pub fn put_count(b: &mut [u8; BLOCK], class: u8, bit: u8, count: u64) -> bool {
    let place = || {
        let slot = SlotRef::over(b).ok()?;
        let r = Walk::find(&slot, RECORD_FEATURES).ok()??;
        let (at, _) = find_use(r.data, class, bit).ok()??;
        Some(r.at + at)
    };
    let Some(at) = place() else { return false };
    UseMut::over(&mut b[at..]).is_ok_and(|mut u| {
        u.set_count(count);
        true
    })
}

/// Record 1 with another count for one feature: `None` takes it out. All
/// other entries stay byte for byte.
pub fn set_feature_use(data: &[u8], class: u8, bit: u8, count: Option<u64>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut found = false;
    for u in feature_uses(data)? {
        let at = out.len();
        out.extend_from_slice(u.bytes());
        if (u.class(), u.bit()) != (class, bit) {
            continue;
        }
        found = true;
        match count {
            Some(n) => {
                UseMut::over(&mut out[at..])?.set_count(n);
            }
            None => out.truncate(at),
        }
    }
    if let (false, Some(n)) = (found, count) {
        let name = FEATURES
            .iter()
            .find(|f| (f.class as u8, f.bit) == (class, bit))
            .map_or("", |f| f.name);
        let at = out.len();
        out.resize(at + UseRef::LEN + name.len().next_multiple_of(8), 0);
        UseMut::over(&mut out[at..])?
            .set_class(class)
            .set_bit(bit)
            .set_name_len(name.len() as u8)
            .set_count(n);
        out[at + UseRef::LEN..][..name.len()].copy_from_slice(name.as_bytes());
    }
    Ok(out)
}

/// Record 1 without the name of the highest bit that still has one.
fn without_last_name(data: &[u8]) -> Option<Vec<u8>> {
    let uses = feature_uses(data).ok()?;
    let last = uses
        .iter()
        .enumerate()
        .filter(|(_, u)| u.name_len() > 0)
        .max_by_key(|(_, u)| (u.bit(), u.class()))?
        .0;
    let mut out = Vec::new();
    for (i, u) in uses.iter().enumerate() {
        let at = out.len();
        if i == last {
            out.extend_from_slice(&u.bytes()[..UseRef::LEN]);
            UseMut::over(&mut out[at..]).ok()?.set_name_len(0);
        } else {
            out.extend_from_slice(u.bytes());
        }
    }
    Some(out)
}
