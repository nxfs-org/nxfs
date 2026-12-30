// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Keys (FORMAT 6).

use super::fields::Field;
use super::{FormatError, Result, get_u64, put_u64};

pub const KEY_LEN: usize = 17;

/// Ordered by object, type, offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Key {
    pub objectid: u64,
    pub ty: u8,
    pub offset: u64,
}

impl Key {
    /// Low limit of a root node.
    pub const FIRST: Key = Key::new(0, 0, 0);
    /// "No limit": high limit of a root node, never the key of an item.
    pub const NO_LIMIT: Key = Key::new(u64::MAX, u8::MAX, u64::MAX);

    pub const fn new(objectid: u64, ty: u8, offset: u64) -> Self {
        Key {
            objectid,
            ty,
            offset,
        }
    }

    /// All keys of `objectid` with type `ty`: from the first one to before the second one.
    pub const fn all_of(objectid: u64, ty: u8) -> (Key, Key) {
        let end = match (ty, objectid) {
            (u8::MAX, u64::MAX) => Key::NO_LIMIT,
            (u8::MAX, _) => Key::new(objectid + 1, 0, 0),
            _ => Key::new(objectid, ty + 1, 0),
        };
        (Key::new(objectid, ty, 0), end)
    }

    pub fn read(b: &[u8]) -> Result<Self> {
        let b = b
            .get(..KEY_LEN)
            .ok_or(FormatError::Damaged("key: too short"))?;
        Ok(Field::get(b, 0))
    }

    pub fn to_bytes(self) -> [u8; KEY_LEN] {
        let mut b = [0; KEY_LEN];
        put_u64(&mut b, 0, self.objectid);
        b[8] = self.ty;
        put_u64(&mut b, 9, self.offset);
        b
    }

    /// The smallest key behind this one; `NO_LIMIT` has none.
    pub fn next(self) -> Option<Key> {
        if let Some(offset) = self.offset.checked_add(1) {
            Some(Key { offset, ..self })
        } else if let Some(ty) = self.ty.checked_add(1) {
            Some(Key::new(self.objectid, ty, 0))
        } else {
            self.objectid.checked_add(1).map(|o| Key::new(o, 0, 0))
        }
    }
}

impl Field for Key {
    const SIZE: usize = KEY_LEN;
    fn get(b: &[u8], off: usize) -> Self {
        Key::new(get_u64(b, off), b[off + 8], get_u64(b, off + 9))
    }
    fn put(self, b: &mut [u8], off: usize) {
        b[off..off + KEY_LEN].copy_from_slice(&self.to_bytes());
    }
}
