// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Names in folders, and the references back (FORMAT 7.7, NAMESPACE 1 and 3).
// These lists never get longer fields, so their length must fit exactly. They
// are changed by adding and cutting out whole entries; everything else in the
// item stays as it is.

use super::inode::FileType;
use super::{Bytes, is_inode};
use crate::format::fields::Field;
use crate::format::{END_DIR_INDEX, FIRST_DIR_INDEX, MAX_NAME, Result, must};
use alloc::vec::Vec;
use core::ops::Range;

/// Flag of an item of DIR_HASH or XATTR: a search goes on at hash + 1.
pub const CHAIN_GOES_ON: u8 = 1;

/// 1 – 255 bytes, no `/`, no NUL, not `.` or `..`.
pub fn is_name(name: &[u8]) -> bool {
    (1..=MAX_NAME).contains(&name.len())
        && !name.iter().any(|&c| c == b'/' || c == 0)
        && name != b"."
        && name != b".."
}

pub fn is_index(index: u64) -> bool {
    (FIRST_DIR_INDEX..END_DIR_INDEX).contains(&index)
}

/// An entry of a list, and how it is written.
pub trait Entry<'a>: Copy {
    /// `None`: it does not end inside the item. An error: it is no such entry.
    #[doc(hidden)]
    fn cut(b: &mut Bytes<'a>) -> Option<Result<Self>>;
    fn append_to(&self, v: &mut Vec<u8>);
}

/// Entries that follow each other to the end of the item.
#[derive(Clone, Copy, Debug)]
pub struct List<'a, E> {
    b: &'a [u8],
    /// Where the first one begins.
    from: usize,
    entry: core::marker::PhantomData<E>,
}

impl<'a, E: Entry<'a>> List<'a, E> {
    pub(crate) fn read(b: &'a [u8], from: usize) -> Result<Self> {
        must(b.len() >= from, "list: too short")?;
        let list = List {
            b,
            from,
            entry: core::marker::PhantomData,
        };
        let mut rest = Bytes(&b[from..]);
        while !rest.0.is_empty() {
            match E::cut(&mut rest) {
                Some(entry) => entry.map(|_| ())?,
                None => must(false, "list: an entry goes over the end")?,
            }
        }
        Ok(list)
    }

    pub fn iter(&self) -> impl Iterator<Item = E> + use<'a, E> {
        self.with_places().map(|(_, e)| e)
    }

    /// Each entry with its place in the item. Who removes it cuts out these
    /// bytes.
    pub fn with_places(&self) -> impl Iterator<Item = (Range<usize>, E)> + use<'a, E> {
        let len = self.b.len();
        let mut rest = Bytes(self.b.get(self.from..).unwrap_or(&[]));
        core::iter::from_fn(move || {
            let begin = len - rest.0.len();
            if rest.0.is_empty() {
                return None;
            }
            // (`read` has seen that all of them are right.)
            let e = E::cut(&mut rest)?.ok()?;
            Some((begin..len - rest.0.len(), e))
        })
    }

    pub fn is_empty(&self) -> bool {
        self.b.len() <= self.from
    }
}

/// `INODE_REF`: a name in the folder of the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ref<'a> {
    pub index: u64,
    pub name: &'a [u8],
}

impl<'a> Entry<'a> for Ref<'a> {
    fn cut(b: &mut Bytes<'a>) -> Option<Result<Self>> {
        let r = Ref {
            index: b.field()?,
            name: b.short()?,
        };
        Some(
            must(is_index(r.index), "reference: index")
                .and_then(|()| must(is_name(r.name), "reference: name"))
                .map(|()| r),
        )
    }
    fn append_to(&self, v: &mut Vec<u8>) {
        v.extend_from_slice(&self.index.to_le_bytes());
        append_name(self.name, v);
    }
}

/// `INODE_EXTREF`: the same for any folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtRef<'a> {
    pub parent: u64,
    pub index: u64,
    pub name: &'a [u8],
}

impl<'a> Entry<'a> for ExtRef<'a> {
    fn cut(b: &mut Bytes<'a>) -> Option<Result<Self>> {
        let parent = b.field()?;
        let r = Ref::cut(b)?;
        Some(r.and_then(|Ref { index, name }| {
            must(is_inode(parent), "reference: number of the folder")?;
            Ok(ExtRef {
                parent,
                index,
                name,
            })
        }))
    }
    fn append_to(&self, v: &mut Vec<u8>) {
        v.extend_from_slice(&self.parent.to_le_bytes());
        let ExtRef { index, name, .. } = *self;
        Ref { index, name }.append_to(v);
    }
}

fn append_name(name: &[u8], v: &mut Vec<u8>) {
    debug_assert!(name.len() <= MAX_NAME);
    v.push(name.len() as u8);
    v.extend_from_slice(name);
}

pub struct Refs;
pub struct ExtRefs;

impl Refs {
    pub fn parse(b: &[u8]) -> Result<List<'_, Ref<'_>>> {
        must(!b.is_empty(), "reference: an empty item")?;
        List::read(b, 0)
    }
}

impl ExtRefs {
    pub fn parse(b: &[u8]) -> Result<List<'_, ExtRef<'_>>> {
        must(!b.is_empty(), "reference: an empty item")?;
        List::read(b, 0)
    }
}

/// A name in `DIR_HASH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Named<'a> {
    pub inode: u64,
    pub kind: FileType,
    pub index: u64,
    pub name: &'a [u8],
}

impl<'a> Entry<'a> for Named<'a> {
    fn cut(b: &mut Bytes<'a>) -> Option<Result<Self>> {
        let (inode, kind) = (b.field()?, b.field()?);
        let r = Ref::cut(b)?;
        Some(r.and_then(|Ref { index, name }| {
            must(is_inode(inode), "folder: number of an inode")?;
            Ok(Named {
                inode,
                kind: FileType::read(kind)?,
                index,
                name,
            })
        }))
    }
    fn append_to(&self, v: &mut Vec<u8>) {
        v.extend_from_slice(&self.inode.to_le_bytes());
        v.push(self.kind as u8);
        let Named { index, name, .. } = *self;
        Ref { index, name }.append_to(v);
    }
}

/// `(folder, DIR_HASH, hash)`. It can be empty; without the flag it is then
/// superfluous, not damaged.
#[derive(Clone, Copy, Debug)]
pub struct DirHash<'a> {
    pub flags: u8,
    pub names: List<'a, Named<'a>>,
}

impl<'a> DirHash<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let names = List::read(b, 1)?;
        Ok(DirHash { flags: b[0], names })
    }
    pub fn goes_on(&self) -> bool {
        self.flags & CHAIN_GOES_ON != 0
    }
}

/// `(folder, DIR_INDEX, index)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirIndex<'a> {
    pub inode: u64,
    pub kind: FileType,
    pub name: &'a [u8],
}

impl<'a> DirIndex<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let mut rest = Bytes(b);
        let mut parts = || Some((rest.field()?, rest.field()?, rest.short()?));
        let Some((inode, kind, name)) = parts() else {
            return Err(crate::format::FormatError::Damaged("folder: too short"));
        };
        must(rest.0.is_empty(), "folder: too long")?;
        must(is_inode(inode), "folder: number of an inode")?;
        must(is_name(name), "folder: name")?;
        Ok(DirIndex {
            inode,
            kind: FileType::read(kind)?,
            name,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(u64::SIZE + 2 + self.name.len());
        v.extend_from_slice(&self.inode.to_le_bytes());
        v.push(self.kind as u8);
        append_name(self.name, &mut v);
        v
    }
}
