// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a call can change at most (docs/v1/SPACE.md 4), and who may use the last
//! free blocks for it (5).

use super::super::format::{BLOCK, CRYPT_TAGS_PER_ITEM, MAX_EXTENT_BLOCKS};
use super::super::fs::CSUM_PER_ITEM;

/// How much of the free space a change has to leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Everything that is not below.
    Adding,
    /// Work that gives space back, but may first use more than it gives.
    Giving,
    /// Deletions of what nobody shares that insert nothing, and other work that
    /// needs no more room for good: it may use everything.
    Freeing,
}

/// The most that a call, or one step of it, changes. What follows from it in the
/// trees of the volume, `Store::has_room` adds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    /// Items of the selected subvolume that change, and those of them that are
    /// new or get longer.
    pub items: u64,
    pub new_items: u64,
    /// New blocks of data.
    pub data: u64,
    /// Changes in the extent tree because of data, and insertions there. (A cut is
    /// a removal and an insertion.)
    pub extents: u64,
    pub new_extents: u64,
    /// Items with checksums and with tags.
    pub csums: u64,
    pub new_csums: u64,
    pub tags: u64,
    pub new_tags: u64,
    /// Items of the root tree, without that of the selected subvolume.
    pub roots: u64,
    pub new_roots: u64,
    /// Tree nodes for something else.
    pub extra: u64,
    /// Whoever asks has looked: no node on the paths is shared.
    pub unshared: bool,
    /// Not the most, but what it will be if the free space is not in many small
    /// pieces. If it is more, the change is undone (`NoSpace`).
    pub guess: bool,
}

/// Windows of `size` blocks that `pieces` runs with `blocks` blocks together touch
/// at most.
fn windows(blocks: u64, pieces: u64, size: u64) -> u64 {
    let ends = pieces.saturating_mul(2);
    blocks.min((blocks.saturating_sub(ends) / size).saturating_add(ends))
}

impl Cost {
    pub const NONE: Self = Self::items(0, 0);
    pub const CREATE: Self = Self::items(6, 5);
    pub const LINK: Self = Self::items(6, 4);
    pub const UNLINK: Self = Self::items(6, 1);
    pub const RENAME: Self = Self::items(15, 5);
    pub const EXCHANGE: Self = Self::items(18, 6);
    /// Data inside the item, with the inode.
    pub const INLINE: Self = Self::items(3, 1);
    /// Mode, owner, times.
    pub const INODE: Self = Self::items(1, 0);
    /// Two items in the root tree, one of them new or longer.
    pub const ROOTS: Self = Self {
        roots: 2,
        new_roots: 1,
        ..Self::NONE
    };

    /// One extent of a subvolume that is being deleted, and its cursor.
    pub const DROP: Self = Self {
        extents: 1,
        csums: 17,
        roots: 1,
        ..Self::NONE
    };
    /// A copy of the root node: what it refers to has one more reference.
    pub const SNAPSHOT: Self = Self {
        extents: 251,
        new_extents: 1,
        extra: 1,
        ..Self::ROOTS
    };
    /// A new subvolume, with the items about its keys.
    pub const SUBVOL: Self = Self {
        extents: 6,
        new_extents: 6,
        extra: 6,
        roots: 12,
        new_roots: 12,
        ..Self::NONE
    };

    /// `items` items of the subvolume change, `new` of them are new.
    pub const fn items(items: u64, new: u64) -> Self {
        Self {
            items,
            new_items: new,
            data: 0,
            extents: 0,
            new_extents: 0,
            csums: 0,
            new_csums: 0,
            tags: 0,
            new_tags: 0,
            roots: 0,
            new_roots: 0,
            extra: 0,
            unshared: false,
            guess: false,
        }
    }

    /// New data: `blocks` blocks in at most `pieces` extents.
    pub fn written(blocks: u64, pieces: u64) -> Self {
        let pieces = pieces.min(blocks);
        let csums = windows(blocks, pieces, CSUM_PER_ITEM);
        let tags = windows(blocks, pieces, CRYPT_TAGS_PER_ITEM);
        Self {
            data: blocks,
            extents: pieces,
            new_extents: pieces,
            csums,
            new_csums: csums,
            tags,
            new_tags: tags,
            ..Self::NONE
        }
    }

    /// Data that goes: `blocks` blocks of `pieces` extents, whole.
    pub fn freed(blocks: u64, pieces: u64) -> Self {
        Self {
            extents: pieces,
            csums: windows(blocks, pieces, CSUM_PER_ITEM),
            tags: windows(blocks, pieces, CRYPT_TAGS_PER_ITEM),
            ..Self::NONE
        }
    }

    /// `n` extents are cut instead of removed: what no mapping covers on either
    /// side goes too, and up to two pieces stay.
    pub fn cut(n: u64) -> Self {
        Self {
            extents: 6 * n,
            new_extents: 4 * n,
            ..Self::NONE
        }
    }

    /// `n` mappings of a file with their data; the first and the last one can be
    /// cut instead.
    pub fn punched(n: u64) -> Self {
        let blocks = n.saturating_mul(MAX_EXTENT_BLOCKS);
        Self::items(n.saturating_add(1), n.min(1)) + Self::freed(blocks, n) + Self::cut(n.min(2))
    }

    /// `blocks` new blocks of a file in `runs` mappings, in the place of `old`
    /// ones, and its inode.
    pub fn write(blocks: u64, runs: u64, old: u64) -> Self {
        Self::INODE + Self::items(runs, runs) + Self::written(blocks, runs) + Self::punched(old)
    }

    /// The dearest write of one block: in the middle of a mapping, or to a file whose
    /// data was in its item.
    pub fn page() -> Self {
        Self::INLINE + Self::written(1, 1) + Self::write(1, 1, 1)
    }

    /// `blocks` new blocks that nothing is written to, in one mapping.
    pub fn preallocated(blocks: u64) -> Self {
        Self {
            data: blocks,
            extents: 1,
            new_extents: 1,
            ..Self::items(1, 1)
        }
    }

    /// A write to `blocks` blocks next to each other that are preallocated, in
    /// `mappings` mappings: the first and the last one can be divided.
    pub fn convert(blocks: u64, mappings: u64) -> Self {
        let csums = windows(blocks, mappings, CSUM_PER_ITEM);
        let tags = windows(blocks, mappings, CRYPT_TAGS_PER_ITEM);
        Self {
            extents: mappings.min(2),
            csums,
            new_csums: csums,
            tags,
            new_tags: tags,
            ..Self::items(mappings + 2, 2)
        }
    }

    /// A new value of an attribute with `len` bytes, in the place of an old one.
    pub fn attribute(len: usize) -> Self {
        const RUNS: u64 = 32;
        let new = if len > super::super::fs::XATTR_INLINE_MAX {
            Self::written(len.div_ceil(BLOCK) as u64, RUNS)
        } else {
            Self::NONE
        };
        Self::items(4, 2) + new + Self::old_attribute()
    }

    /// The value of an attribute with `len` bytes, which goes.
    pub fn attribute_freed(len: usize) -> Self {
        match len > super::super::fs::XATTR_INLINE_MAX {
            true => Self::old_attribute(),
            false => Self::NONE,
        }
    }

    /// The blocks of a long value.
    pub fn old_attribute() -> Self {
        Self::freed(256, 32)
    }

    /// The same number of items in the root tree, none of them new.
    pub const fn without_new(self) -> Self {
        Self {
            new_roots: 0,
            ..self
        }
    }

    /// The same change with a mark in the field of the subvolume, not in an item.
    pub fn without_mark(self) -> Self {
        Self {
            items: self.items.saturating_sub(1),
            new_items: self.new_items.saturating_sub(1),
            ..self
        }
    }

    /// The blocks of value `v`, which goes.
    pub(crate) fn old_value(v: &super::super::fs::XValue) -> Self {
        let blocks = v.mappings().map(|m| m.len).sum();
        Self::freed(blocks, v.mappings().count() as u64)
    }

    /// See `guess`.
    pub fn guessed(self) -> Self {
        Self {
            guess: true,
            ..self
        }
    }

    pub fn unshared(self) -> Self {
        Self {
            unshared: true,
            ..self
        }
    }

    pub fn times(self, n: u64) -> Self {
        let m = |x: u64| x.saturating_mul(n);
        Self {
            items: m(self.items),
            new_items: m(self.new_items),
            data: m(self.data),
            extents: m(self.extents),
            new_extents: m(self.new_extents),
            csums: m(self.csums),
            new_csums: m(self.new_csums),
            tags: m(self.tags),
            new_tags: m(self.new_tags),
            roots: m(self.roots),
            new_roots: m(self.new_roots),
            extra: m(self.extra),
            unshared: self.unshared,
            guess: self.guess,
        }
    }
}

impl core::ops::Add for Cost {
    type Output = Self;

    fn add(self, o: Self) -> Self {
        let a = u64::saturating_add;
        Self {
            items: a(self.items, o.items),
            new_items: a(self.new_items, o.new_items),
            data: a(self.data, o.data),
            extents: a(self.extents, o.extents),
            new_extents: a(self.new_extents, o.new_extents),
            csums: a(self.csums, o.csums),
            new_csums: a(self.new_csums, o.new_csums),
            tags: a(self.tags, o.tags),
            new_tags: a(self.new_tags, o.new_tags),
            roots: a(self.roots, o.roots),
            new_roots: a(self.new_roots, o.new_roots),
            extra: a(self.extra, o.extra),
            unshared: self.unshared || o.unshared,
            guess: self.guess || o.guess,
        }
    }
}
