// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The items of all trees (FORMAT 7, POOLS 3, ENCRYPTION 3 and 8).
//!
//! `check_item` says whether an item is right in itself (REPAIR 3): it can be
//! understood, its key fits its type, and its type belongs into the tree. What
//! needs a second item to be judged is not asked here.
//!
//! **Where the line is.** `Damaged` is what cannot be understood, or would
//! lead to wrong blocks. A field that is outside its range, but hides nothing
//! (nanoseconds, a counter, `next index`), does not make an item damaged:
//! otherwise a salvage would throw a file away for it. Such a field is what
//! the functions `odd_field` report.

pub mod crypt;
pub mod device;
pub mod extent;
pub mod file_extent;
pub mod inode;
pub mod names;
pub mod root;
pub mod subvol;
pub mod window;
pub mod xattr;

use super::node::Tree;
use super::ptr::TreePtr;
use super::registry::*;
use super::{
    END_INODE, END_SUBVOL, FIRST_DATA_BLOCK, FIRST_SUBVOL, FormatError, Key, MAX_GROUP_BLOCKS,
    MIN_GROUP_BLOCKS, ROOT_INODE, Result, get_u64, must,
};

/// What an item is compared with, besides itself.
#[derive(Clone, Copy, Debug)]
pub struct Volume {
    /// Generation of the commit that is read.
    pub generation: u64,
    /// No block has this number or a higher one.
    pub end_block: u64,
    pub group_blocks: u32,
    /// There is an `incompat` feature that this version does not know.
    pub later: bool,
}

/// `count` blocks from `first` on, all in one group of `size` blocks and before
/// `end_block`.
fn check_run(first: u64, count: u64, size: u64, end_block: u64) -> Result<()> {
    must(
        first >= FIRST_DATA_BLOCK
            && count != 0
            && first
                .checked_add(count)
                .is_some_and(|e| e <= end_block && first / size == (e - 1) / size),
        "blocks outside the volume, or of two groups",
    )
}

impl Volume {
    /// A pointer that is followed from an item.
    pub(crate) fn check_ptr(&self, ptr: &TreePtr) -> Result<()> {
        ptr.check(self.generation)?;
        must(
            (FIRST_DATA_BLOCK..self.end_block).contains(&ptr.block),
            "pointer: outside the volume",
        )
    }

    /// Blocks of a whole group.
    pub(crate) fn group_size(&self) -> u64 {
        self.group_blocks
            .clamp(MIN_GROUP_BLOCKS, MAX_GROUP_BLOCKS)
            .into()
    }

    /// `count` blocks from `first` on, all in one group.
    pub(crate) fn check_blocks(&self, first: u64, count: u64) -> Result<()> {
        check_run(first, count, self.group_size(), self.end_block)
    }

    pub(crate) fn check_generation(&self, generation: u64) -> Result<()> {
        must(
            (1..=self.generation).contains(&generation),
            "generation of an item",
        )
    }
}

pub fn is_inode(number: u64) -> bool {
    (ROOT_INODE..END_INODE).contains(&number)
}

pub fn is_subvol(number: u64) -> bool {
    (FIRST_SUBVOL..END_SUBVOL).contains(&number)
}

/// The end of a chain of items with the same hash: 2^63 − 1, and 65,535 more
/// (FORMAT 7.7).
const END_OF_CHAINS: u64 = (1 << 63) + 65_535;
const END_OF_HASHES: u64 = 1 << 63;

/// Reads a list from its beginning. `None`: there are not so many bytes.
#[doc(hidden)]
pub struct Bytes<'a>(pub(crate) &'a [u8]);

impl<'a> Bytes<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
    pub(crate) fn field<T: super::fields::Field>(&mut self) -> Option<T> {
        self.take(T::SIZE).map(|b| T::get(b, 0))
    }
    /// A length in one byte, and what it counts.
    pub(crate) fn short(&mut self) -> Option<&'a [u8]> {
        let n: u8 = self.field()?;
        self.take(n.into())
    }
}

fn unknown_type(ty: u8) -> FormatError {
    FormatError::Unsupported {
        what: "type of an item",
        number: ty.into(),
    }
}

const WRONG_TREE: FormatError = FormatError::Damaged("item: does not belong into this tree");

/// Is this item right in itself? An item of an unknown type 192 – 254 is, in
/// the trees where one may be. `tree` is one that this version knows.
pub fn check_item(vol: &Volume, tree: Tree, key: Key, value: &[u8]) -> Result<()> {
    if item_class(key.ty).is_none() {
        return Err(FormatError::Damaged("item: type 0 or 255"));
    }
    match tree {
        Tree::Plain(TREE_ROOT) => check_in_root_tree(vol, key, value),
        Tree::Plain(TREE_EXTENT) => match key.ty {
            EXTENT => extent::ExtentRef::parse(vol, key, value).map(|_| ()),
            ty => Err(not_here(ty)),
        },
        Tree::Plain(TREE_GROUP) => match key.ty {
            GROUP => extent::GroupRef::parse(vol, key, value).map(|_| ()),
            ty => Err(not_here(ty)),
        },
        Tree::Plain(TREE_CHECKSUM) => match key.ty {
            CSUM => window::Checksums::parse(key, value).map(|_| ()),
            ty => Err(not_here(ty)),
        },
        Tree::Plain(TREE_DEVICE) => match key.ty {
            CHUNK => device::ChunkRef::parse(vol, key, value).map(|_| ()),
            MIGRATE => device::MigrateRef::parse(vol, key, value).map(|_| ()),
            GONE => device::GoneRef::parse(key, value).map(|_| ()),
            ty => Err(not_here(ty)),
        },
        Tree::Tags(_) => match key.ty {
            CRYPT_TAG => window::Tags::parse(key, value).map(|_| ()),
            ty => Err(not_here(ty)),
        },
        Tree::Plain(t) if t < FIRST_SUBVOL => Err(FormatError::Unsupported {
            what: "tree",
            number: t,
        }),
        Tree::Plain(_) | Tree::Encrypted(_) => check_in_subvolume(vol, tree, key, value),
    }
}

/// A type that is known, or one of 192 – 254, is wrong in a volume tree; any
/// other could be that of a later version.
fn not_here(ty: u8) -> FormatError {
    if item_is_known(ty) || item_class(ty) == Some(Class::Compat) {
        WRONG_TREE
    } else {
        unknown_type(ty)
    }
}

/// The same for the root tree and those of subvolumes, where 192 – 254 are
/// allowed.
fn unknown_or_wrong(ty: u8) -> Result<()> {
    match item_class(ty) {
        Some(Class::Compat) => Ok(()),
        _ => Err(not_here(ty)),
    }
}

fn check_in_root_tree(vol: &Volume, key: Key, value: &[u8]) -> Result<()> {
    let Key {
        objectid: object,
        offset,
        ..
    } = key;
    match key.ty {
        ROOT => {
            must(
                object == TREE_CHECKSUM || (FIRST_LATER_TREE..FIRST_SUBVOL).contains(&object),
                "root item: number of the tree",
            )?;
            must(offset == 0, "root item: key")?;
            let tree = root::RootItemRef::parse(vol, value)?.tree().0;
            must(
                object != TREE_CHECKSUM || tree.is_none() || tree.kind == NODE_PLAIN,
                "root item: kind of the checksum tree",
            )
        }
        SUBVOL => {
            must(is_subvol(object) && offset == 0, "subvolume: key")?;
            // Whether its fields agree is another question (`status`): if they
            // do not, the item still leads to a tree, and nobody may take it
            // away like one that leads nowhere (REPAIR 2 and 3).
            subvol::SubvolRef::parse(value).map(|_| ())
        }
        DEFAULT_SUBVOL => {
            must(object == 0 && offset == 0, "default subvolume: key")?;
            root::default_subvol(value).map(|_| ())
        }
        RECEIVED => {
            must(is_subvol(object) && offset == 0, "received: key")?;
            root::ReceivedRef::over(value).map(|_| ())
        }
        CRYPT_ROOT => {
            must(is_subvol(object), "key slot: key")?;
            crypt::check_crypt_root(offset, value)
        }
        SALVAGE => {
            must(is_subvol(object) && offset == 0, "salvage: key")?;
            root::SalvageRef::parse(vol, value).map(|_| ())
        }
        ty => unknown_or_wrong(ty),
    }
}

fn check_in_subvolume(vol: &Volume, tree: Tree, key: Key, value: &[u8]) -> Result<()> {
    let Key {
        objectid: object,
        offset,
        ..
    } = key;
    // Items that belong to no file.
    match key.ty {
        PENDING => {
            return must(object == 0 && is_inode(offset), "pending: key");
        }
        CRYPT_META if matches!(tree, Tree::Encrypted(_)) => {
            must(object == 0 && offset == 0, "CRYPT_META: key")?;
            return crypt::CryptMetaRef::parse(vol, value).map(|_| ());
        }
        _ => {}
    }
    match key.ty {
        INODE | INODE_REF | DIR_HASH | DIR_INDEX | EXTENT_DATA | XATTR | INODE_EXTREF => {
            must(is_inode(object), "item: number of the inode")?;
        }
        ty => return unknown_or_wrong(ty),
    }
    match key.ty {
        INODE => {
            must(offset == 0, "inode: key")?;
            inode::InodeRef::parse(value).map(|_| ())
        }
        INODE_REF => {
            must(object != ROOT_INODE, "reference: of the root folder")?;
            must(is_inode(offset), "reference: number of the folder")?;
            names::Refs::parse(value).map(|_| ())
        }
        INODE_EXTREF => {
            must(object != ROOT_INODE, "reference: of the root folder")?;
            must(offset < END_OF_HASHES, "reference: hash")?;
            names::ExtRefs::parse(value).map(|_| ())
        }
        DIR_HASH => {
            must(offset < END_OF_CHAINS, "folder: hash")?;
            names::DirHash::parse(value).map(|_| ())
        }
        DIR_INDEX => {
            must(names::is_index(offset), "folder: index")?;
            names::DirIndex::parse(value).map(|_| ())
        }
        XATTR => {
            must(offset < END_OF_CHAINS, "attribute: hash")?;
            xattr::Attributes::parse(value)?.check_values(vol)
        }
        // EXTENT_DATA: every other type has returned above.
        _ => file_extent::FileExtentRef::parse(vol, offset, value).map(|_| ()),
    }
}

/// A number of 8 bytes at the beginning of an item that may be longer.
pub(crate) fn number(value: &[u8]) -> Result<u64> {
    must(value.len() >= 8, "item: too short")?;
    Ok(get_u64(value, 0))
}
