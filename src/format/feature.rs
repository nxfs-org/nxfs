// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Features (COMPATIBILITY 3): what a version may do with a volume that was
// written by a later one.

use super::FormatError;
use super::records::{Records, Walk, feature_uses, find_use};
use super::registry::{Class, FEATURES, FIRST_LOCAL_BIT, Feature, RECORD_FEATURES, RECORDS};
use super::slot::SlotRef;
use crate::engine::{try_push, try_vec_from_slice};
use crate::error::Result;
use alloc::string::String;
use alloc::vec::Vec;

/// 256 bits of one class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FeatureSet(pub [u8; 32]);

impl FeatureSet {
    pub fn has(&self, bit: u8) -> bool {
        self.0[usize::from(bit / 8)] & (1 << (bit % 8)) != 0
    }
    pub fn insert(&mut self, bit: u8) {
        self.0[usize::from(bit / 8)] |= 1 << (bit % 8);
    }
    pub fn remove(&mut self, bit: u8) {
        self.0[usize::from(bit / 8)] &= !(1 << (bit % 8));
    }
    pub fn bits(&self) -> impl Iterator<Item = u8> + '_ {
        (0..=255).filter(|&b| self.has(b))
    }
}

/// What a version knows. A parameter, so that tests can be another version.
#[derive(Clone, Copy, Debug)]
pub struct Known<'a> {
    pub features: &'a [Feature],
    /// Tag, class, newest version, name.
    pub records: &'a [(u16, u8, u8, &'a str)],
}

/// What this version knows.
pub const KNOWN: Known<'static> = Known {
    features: FEATURES,
    records: RECORDS,
};

/// Something that a later version has put on the volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unknown {
    Feature {
        class: Class,
        bit: u8,
        /// From record 1; the slot may have had no room for it.
        name: Option<String>,
    },
    Record {
        tag: u16,
        class: u8,
        version: u8,
    },
}

/// What the caller asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wish {
    ReadWrite,
    ReadOnly,
    /// Read-only, and files that use a local feature that is not known are
    /// errors: what a boot loader always does.
    ReadOnlyLocal,
}

/// What it gets, with everything that is in the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly(Vec<Unknown>),
    Refused(Vec<Unknown>),
}

/// The first question to a good slot, before anything else in it is believed:
/// `incompat`, then `ro_compat`, then the records. It needs memory only for what it
/// does not know; `NoMem` says nothing about the slot.
pub fn access(slot: &SlotRef<'_>, known: &Known<'_>, wish: Wish) -> Result<Access> {
    // Names help, but nothing depends on them: damaged records come later.
    let names = Walk::find(slot, RECORD_FEATURES).ok().flatten();
    let names = names.map_or(&[][..], |r| r.data);
    let unknown = |found: &mut Vec<Unknown>, class: Class, set: [u8; 32]| -> Result<()> {
        let set = FeatureSet(set);
        for bit in set.bits().filter(|&bit| !is_known(known, class, bit)) {
            let name = name_of(names, class, bit)?;
            try_push(found, Unknown::Feature { class, bit, name })?;
        }
        Ok(())
    };
    let stops = |u: &Unknown| match u {
        Unknown::Feature { bit, .. } => *bit < FIRST_LOCAL_BIT || wish != Wish::ReadOnlyLocal,
        Unknown::Record { .. } => true,
    };

    let mut found = Vec::new();
    unknown(&mut found, Class::Incompat, slot.incompat())?;
    if found.iter().any(stops) {
        found.retain(stops);
        return Ok(Access::Refused(found));
    }
    unknown(&mut found, Class::RoCompat, slot.ro_compat())?;

    let mut refused = Vec::new();
    let mut walk = Walk::new(slot)?;
    while let Some(r) = walk.next_record()? {
        // (No version of anything is 0, also not of what is unknown here.)
        if r.version == 0 {
            return Err(FormatError::Damaged("record: version").into());
        }
        match known.records.iter().find(|k| k.0 == r.tag) {
            Some(k) if k.1 != r.class => {
                return Err(FormatError::Damaged("record: class").into());
            }
            Some(k) if r.version <= k.2 => continue,
            _ => {}
        }
        let u = Unknown::Record {
            tag: r.tag,
            class: r.class,
            version: r.version,
        };
        match r.class {
            0 => {}
            1 => try_push(&mut found, u)?,
            // A class that is not known either is as strict as the strictest.
            _ => try_push(&mut refused, u)?,
        }
    }
    Ok(if !refused.is_empty() {
        Access::Refused(refused)
    } else if found.is_empty() && wish == Wish::ReadWrite {
        Access::ReadWrite
    } else {
        Access::ReadOnly(found)
    })
}

fn is_known(known: &Known<'_>, class: Class, bit: u8) -> bool {
    known
        .features
        .iter()
        .any(|f| f.class == class && f.bit == bit)
}

/// The volume has a feature of this class that this version does not know.
pub fn has_unknown(slot: &SlotRef<'_>, class: Class) -> bool {
    let set = FeatureSet(match class {
        Class::Incompat => slot.incompat(),
        Class::RoCompat => slot.ro_compat(),
        // (The slot has no bits for those: they are only in the records.)
        Class::Compat => return false,
    });
    set.bits().any(|bit| !is_known(&KNOWN, class, bit))
}

/// What record 1 says; damaged, it says nothing. `Err` only without memory.
fn name_of(uses: &[u8], class: Class, bit: u8) -> Result<Option<String>> {
    let found = find_use(uses, class as u8, bit).ok().flatten();
    let Some(name) = found.and_then(|(_, u)| u.name()) else {
        return Ok(None);
    };
    Ok(String::from_utf8(try_vec_from_slice(name.as_bytes())?).ok())
}

/// One feature of a volume, for `nxfs features`: also those that this version
/// does not know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Used {
    pub class: Class,
    pub bit: u8,
    pub local: bool,
    pub name: Option<String>,
    /// `None`: the slot does not say it, or it is not counted.
    pub count: Option<u64>,
    pub known: bool,
}

pub fn used_features(slot: &SlotRef<'_>, known: &Known<'_>) -> Result<Vec<Used>> {
    let records = Records::read(slot)?;
    let uses = match records.get(RECORD_FEATURES) {
        Some(r) => feature_uses(&r.data)?,
        None => Vec::new(),
    };
    let mut list = Vec::new();
    for (class, set) in [
        (Class::Incompat, slot.incompat()),
        (Class::RoCompat, slot.ro_compat()),
        (Class::Compat, slot.compat()),
    ] {
        for bit in FeatureSet(set).bits() {
            let entry = uses
                .iter()
                .find(|u| u.class() == class as u8 && u.bit() == bit);
            let registered = known
                .features
                .iter()
                .find(|f| f.class == class && f.bit == bit);
            list.push(Used {
                class,
                bit,
                local: class == Class::Incompat && bit >= FIRST_LOCAL_BIT,
                name: entry
                    .and_then(|u| u.name())
                    .or(registered.map(|f| f.name))
                    .map(String::from),
                count: entry
                    .map(|u| u.count())
                    .filter(|&n| n != super::records::NOT_COUNTED),
                known: registered.is_some(),
            });
        }
    }
    Ok(list)
}
