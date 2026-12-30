// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The records of a send stream (docs/v1/STREAM.md 2 to 4). As on a disk, a fixed part
//! can be longer than here: what this version does not know in it is passed over.

use super::fields::{Time, layout};

pub const STREAM_MAGIC: [u8; 8] = *b"NXFSSEND";
pub const STREAM_VERSION: u16 = 1;
/// Largest payload of a record.
pub const MAX_PAYLOAD: usize = (1 << 20) + 1024;

pub const REC_HEADER: u16 = 1;
pub const REC_SUBVOL: u16 = 2;
pub const REC_INODE: u16 = 3;
pub const REC_LINK: u16 = 4;
pub const REC_UNLINK: u16 = 5;
pub const REC_SYMLINK: u16 = 6;
pub const REC_WRITE: u16 = 7;
pub const REC_HOLE: u16 = 8;
pub const REC_TRUNCATE: u16 = 9;
pub const REC_XATTR_SET: u16 = 10;
pub const REC_XATTR_DEL: u16 = 11;
pub const REC_DELETE: u16 = 12;
pub const REC_END: u16 = 13;

/// A reader that does not know the type of the record passes over it.
pub const FLAG_OPTIONAL: u16 = 1 << 0;
/// `WRITE` only: the data is an LZ4 frame (STREAM 5).
pub const FLAG_LZ4: u16 = 1 << 1;
/// `INODE` only: the attributes that the finished inode has.
pub const FLAG_FINAL: u16 = 1 << 2;

layout! {
    /// What stands before each payload. It stays as it is for ever.
    HeadRef, HeadMut, HEAD_FIELDS, len 16;
    0 record_type set_record_type: u16;
    2 flags set_flags: u16;
    4 payload_len set_payload_len: u32;
    8 fixed_len set_fixed_len: u16;
}

layout! {
    /// `HEADER`; behind it, the names of the features. The first 10 bytes stay as
    /// they are for ever.
    HeaderRef, HeaderMut, HEADER_FIELDS, len 104;
    0 magic set_magic: [u8; 8];
    8 version set_version: u16;
    10 features set_features: u16;
    16 public_uuid set_public_uuid: [u8; 16];
    32 subvol_uuid set_subvol_uuid: [u8; 16];
    48 birth set_birth: u64;
    56 parent_uuid set_parent_uuid: [u8; 16];
    72 parent_birth set_parent_birth: u64;
    80 program set_program: [u8; 24];
}

layout! {
    /// `SUBVOL`; behind it, the name.
    SubvolRef, SubvolMut, SUBVOL_FIELDS, len 24;
    0 next_ino set_next_ino: u64;
    8 created_seconds set_created_seconds: i64;
    16 created_nanos set_created_nanos: u32;
    20 name_len set_name_len: u16;
}

layout! {
    /// `INODE`.
    InodeRef, InodeMut, INODE_FIELDS, len 104;
    0 inode set_inode: u64;
    8 mode set_mode: u32;
    12 uid set_uid: u32;
    16 gid set_gid: u32;
    20 links set_links: u32;
    24 device set_device: u64;
    32 flags set_flags: u64;
    40 size set_size: u64;
    48 times set_times: [Time; 4];
    96 project set_project: u32;
}

layout! {
    /// `LINK`; behind it, the name.
    LinkRef, LinkMut, LINK_FIELDS, len 24;
    0 folder set_folder: u64;
    8 inode set_inode: u64;
    16 name_len set_name_len: u16;
}

layout! {
    /// `UNLINK`, `SYMLINK` and `XATTR_DEL`: an inode, and the length of what is behind.
    NamedRef, NamedMut, NAMED_FIELDS, len 16;
    0 inode set_inode: u64;
    8 name_len set_name_len: u16;
}

layout! {
    /// `WRITE`, with the data behind it.
    WriteRef, WriteMut, WRITE_FIELDS, len 16;
    0 inode set_inode: u64;
    8 offset set_offset: u64;
}

layout! {
    /// `HOLE`.
    HoleRef, HoleMut, HOLE_FIELDS, len 24;
    0 inode set_inode: u64;
    8 offset set_offset: u64;
    16 length set_length: u64;
}

layout! {
    /// `TRUNCATE`.
    TruncateRef, TruncateMut, TRUNCATE_FIELDS, len 16;
    0 inode set_inode: u64;
    8 size set_size: u64;
}

layout! {
    /// `XATTR_SET`; behind it, name and value.
    XattrRef, XattrMut, XATTR_FIELDS, len 16;
    0 inode set_inode: u64;
    8 name_len set_name_len: u16;
    12 value_len set_value_len: u32;
}

layout! {
    /// `DELETE`.
    DeleteRef, DeleteMut, DELETE_FIELDS, len 8;
    0 inode set_inode: u64;
}

layout! {
    /// `END`.
    EndRef, EndMut, END_FIELDS, len 24;
    0 records set_records: u64;
    8 payload_bytes set_payload_bytes: u64;
    16 crc_of_crcs set_crc_of_crcs: u32;
}
