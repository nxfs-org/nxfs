// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! All numbers of the format (FORMAT 11). A number is never used for something
//! else, also if its feature is given up. `registry.lock` has a copy that a
//! test compares, so none of them changes unnoticed.

// Trees (FORMAT 7).
pub const TREE_ROOT: u64 = 1;
pub const TREE_EXTENT: u64 = 2;
pub const TREE_GROUP: u64 = 3;
pub const TREE_CHECKSUM: u64 = 4;
pub const TREE_DEVICE: u64 = 6;
/// Trees of later features: 16 – 255.
pub const FIRST_LATER_TREE: u64 = 16;

pub const TREES: &[(u64, &str)] = &[
    (TREE_ROOT, "root"),
    (TREE_EXTENT, "extent"),
    (TREE_GROUP, "group"),
    (TREE_CHECKSUM, "checksum"),
    (TREE_DEVICE, "device"),
];

// Item types.
pub const INODE: u8 = 1;
pub const INODE_REF: u8 = 2;
pub const DIR_HASH: u8 = 3;
pub const DIR_INDEX: u8 = 4;
pub const EXTENT_DATA: u8 = 5;
pub const XATTR: u8 = 6;
pub const INODE_EXTREF: u8 = 7;
pub const CRYPT_META: u8 = 8;
pub const PENDING: u8 = 10;
pub const ROOT: u8 = 20;
pub const SUBVOL: u8 = 21;
pub const DEFAULT_SUBVOL: u8 = 22;
pub const RECEIVED: u8 = 23;
pub const CRYPT_ROOT: u8 = 24;
pub const SALVAGE: u8 = 25;
pub const EXTENT: u8 = 30;
pub const GROUP: u8 = 31;
pub const CSUM: u8 = 50;
pub const CRYPT_TAG: u8 = 51;
pub const CHUNK: u8 = 61;
pub const GONE: u8 = 62;
pub const MIGRATE: u8 = 63;

pub const ITEM_TYPES: &[(u8, &str)] = &[
    (INODE, "INODE"),
    (INODE_REF, "INODE_REF"),
    (DIR_HASH, "DIR_HASH"),
    (DIR_INDEX, "DIR_INDEX"),
    (EXTENT_DATA, "EXTENT_DATA"),
    (XATTR, "XATTR"),
    (INODE_EXTREF, "INODE_EXTREF"),
    (CRYPT_META, "CRYPT_META"),
    (PENDING, "PENDING"),
    (ROOT, "ROOT"),
    (SUBVOL, "SUBVOL"),
    (DEFAULT_SUBVOL, "DEFAULT_SUBVOL"),
    (RECEIVED, "RECEIVED"),
    (CRYPT_ROOT, "CRYPT_ROOT"),
    (SALVAGE, "SALVAGE"),
    (EXTENT, "EXTENT"),
    (GROUP, "GROUP"),
    (CSUM, "CSUM"),
    (CRYPT_TAG, "CRYPT_TAG"),
    (CHUNK, "CHUNK"),
    (GONE, "GONE"),
    (MIGRATE, "MIGRATE"),
];

/// How a version treats something of a feature that it does not know. The
/// numbers are those in record 1 (FORMAT 3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Does not mount, but for local features.
    Incompat = 0,
    /// Mounts read-only.
    RoCompat = 1,
    /// Reads and writes.
    Compat = 2,
}

/// The class of the feature that an item type needs, by its number alone.
/// `None`: never used.
pub const fn item_class(ty: u8) -> Option<Class> {
    match ty {
        1..=127 => Some(Class::Incompat),
        128..=191 => Some(Class::RoCompat),
        192..=254 => Some(Class::Compat),
        0 | 255 => None,
    }
}

pub fn item_is_known(ty: u8) -> bool {
    ITEM_TYPES.iter().any(|&(t, _)| t == ty)
}

/// `incompat` bits from here on are local: a reader that does not know the
/// feature can read everything that does not use it (COMPATIBILITY 3).
pub const FIRST_LOCAL_BIT: u8 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feature {
    pub class: Class,
    pub bit: u8,
    pub name: &'static str,
}

pub const POOL_FEATURE: Feature = incompat(0, "pool");
pub const RAIDZ_FEATURE: Feature = incompat(1, "raidz");
pub const LZ4_FEATURE: Feature = incompat(128, "lz4");
pub const ENCRYPTION_FEATURE: Feature = incompat(129, "encryption");

pub const FEATURES: &[Feature] = &[POOL_FEATURE, RAIDZ_FEATURE, LZ4_FEATURE, ENCRYPTION_FEATURE];

const fn incompat(bit: u8, name: &'static str) -> Feature {
    Feature {
        class: Class::Incompat,
        bit,
        name,
    }
}

// Records of the commit slot (FORMAT 3.2).
pub const RECORD_FEATURES: u16 = 1;
pub const RECORD_NAME: u16 = 2;
pub const RECORD_GROWN: u16 = 3;
pub const RECORD_MEMBERS: u16 = 16;
pub const RECORD_SYSTEM_CHUNKS: u16 = 17;

/// Tag, class, newest version that is known, name.
pub const RECORDS: &[(u16, u8, u8, &str)] = &[
    (RECORD_FEATURES, 0, 1, "features"),
    (RECORD_NAME, 0, 1, "name"),
    (RECORD_GROWN, 1, 1, "grown"),
    (RECORD_MEMBERS, 2, 1, "members"),
    (RECORD_SYSTEM_CHUNKS, 2, 1, "system-chunks"),
];

// Kinds of nodes, in a pointer (FORMAT 4).
pub const NODE_PLAIN: u8 = 1;
pub const NODE_ENCRYPTED: u8 = 2;

// `state` of a subvolume (FORMAT 7.1).
pub const STATE_LIVING: u32 = 0;
pub const STATE_DELETED: u32 = u32::from_le_bytes(*b"DELE");
pub const STATE_RECEIVING: u32 = u32::from_le_bytes(*b"RECV");

// Owner of an extent item (FORMAT 7.2).
pub const OWNER_NODE: u8 = 1;
pub const OWNER_DATA: u8 = 2;
pub const OWNER_ENCRYPTED_DATA: u8 = 3;

// Kind of a group (FORMAT 7.3).
pub const GROUP_MIXED: u8 = 1;
pub const GROUP_METADATA: u8 = 2;
pub const GROUP_DATA: u8 = 3;
pub const GROUP_SYSTEM: u8 = 4;

// Kind and compression of a file extent (FORMAT 7.7).
pub const DATA_WRITTEN: u8 = 0;
pub const DATA_INLINE: u8 = 1;
pub const DATA_PREALLOCATED: u8 = 2;
pub const DATA_LOST: u8 = 3;
pub const COMPRESSION_NONE: u8 = 0;
pub const COMPRESSION_LZ4: u8 = 1;

// Where the value of an attribute is (FORMAT 7.7).
pub const VALUE_INLINE: u8 = 0;
pub const VALUE_IN_EXTENTS: u8 = 1;

// Profiles of a chunk (POOLS 3).
pub const PROFILE_SINGLE: u8 = 1;
pub const PROFILE_MIRROR2: u8 = 2;
pub const PROFILE_MIRROR3: u8 = 3;
pub const PROFILE_RAIDZ1: u8 = 4;
pub const PROFILE_RAIDZ2: u8 = 5;

// State of a member of a pool (POOLS 2).
pub const MEMBER_CURRENT: u8 = 1;
pub const MEMBER_BEHIND: u8 = 2;

/// The other numbers, for the locked copy.
pub const KINDS: &[(&str, u64, &str)] = &[
    ("node", NODE_PLAIN as u64, "plain"),
    ("node", NODE_ENCRYPTED as u64, "encrypted"),
    ("state", STATE_LIVING as u64, "living"),
    ("state", STATE_DELETED as u64, "deleted"),
    ("state", STATE_RECEIVING as u64, "receiving"),
    ("owner", OWNER_NODE as u64, "node"),
    ("owner", OWNER_DATA as u64, "data"),
    ("owner", OWNER_ENCRYPTED_DATA as u64, "encrypted-data"),
    ("group", GROUP_MIXED as u64, "mixed"),
    ("group", GROUP_METADATA as u64, "metadata"),
    ("group", GROUP_DATA as u64, "data"),
    ("group", GROUP_SYSTEM as u64, "system"),
    ("data", DATA_WRITTEN as u64, "written"),
    ("data", DATA_INLINE as u64, "inline"),
    ("data", DATA_PREALLOCATED as u64, "preallocated"),
    ("data", DATA_LOST as u64, "lost"),
    ("compression", COMPRESSION_NONE as u64, "none"),
    ("compression", COMPRESSION_LZ4 as u64, "lz4"),
    ("value", VALUE_INLINE as u64, "inline"),
    ("value", VALUE_IN_EXTENTS as u64, "in-extents"),
    ("profile", PROFILE_SINGLE as u64, "single"),
    ("profile", PROFILE_MIRROR2 as u64, "mirror2"),
    ("profile", PROFILE_MIRROR3 as u64, "mirror3"),
    ("profile", PROFILE_RAIDZ1 as u64, "raidz1"),
    ("profile", PROFILE_RAIDZ2 as u64, "raidz2"),
    ("member", MEMBER_CURRENT as u64, "current"),
    ("member", MEMBER_BEHIND as u64, "behind"),
];
