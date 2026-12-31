// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The inode item (FORMAT 7.7, NAMESPACE 1).

use super::Volume;
use crate::format::fields::{Time, layout};
use crate::format::{FIRST_DIR_INDEX, FormatError, MAX_FILE, Result, must};

/// Bits 12 – 15 of `mode`, and the byte `type` in the items of a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum FileType {
    Fifo = 1,
    CharDevice = 2,
    Folder = 4,
    BlockDevice = 6,
    Regular = 8,
    Symlink = 10,
    Socket = 12,
}

impl FileType {
    pub const ALL: [FileType; 7] = [
        FileType::Fifo,
        FileType::CharDevice,
        FileType::Folder,
        FileType::BlockDevice,
        FileType::Regular,
        FileType::Symlink,
        FileType::Socket,
    ];

    pub fn read(n: u8) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|&t| t as u8 == n)
            .ok_or(FormatError::Damaged("type of a file"))
    }

    pub fn is_device(self) -> bool {
        matches!(self, FileType::CharDevice | FileType::BlockDevice)
    }
}

/// The file or folder cannot be changed.
pub const INODE_IMMUTABLE: u64 = 1 << 0;
/// The file or folder can only grow.
pub const INODE_APPEND: u64 = 1 << 1;
/// Compress new data.
pub const INODE_LZ4: u64 = 1 << 4;
/// Whoever does not know one of these flags cannot understand what is in the inode
/// (NAMESPACE 1): `Unsupported`. There is none yet.
pub const INODE_NEEDS: u64 = !0 << 32;
/// Longest target of a symbolic link.
pub const MAX_TARGET: u64 = 4095;

layout! {
    /// `(inode, INODE, 0)`.
    InodeRef, InodeMut, INODE_FIELDS, len 160;
    0 created_generation set_created_generation: u64;
    8 change_seq set_change_seq: u64;
    16 size set_size: u64;
    24 mapped_blocks set_mapped_blocks: u64;
    32 mode set_mode: u32;
    36 uid set_uid: u32;
    40 gid set_gid: u32;
    44 links set_links: u32;
    48 device set_device: u64;
    56 flags set_flags: u64;
    64 atime set_atime: Time;
    76 mtime set_mtime: Time;
    88 ctime set_ctime: Time;
    100 created set_created: Time;
    112 changed_generation set_changed_generation: u64;
    120 attributes set_attributes: u64;
    128 next_index set_next_index: u64;
    136 project set_project: u32;
}

impl<'a> InodeRef<'a> {
    /// Its type and its size must be known; nothing in the file can be read
    /// without them.
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let i = Self::over(b)?;
        i.kind()?;
        must(i.size() <= MAX_FILE, "inode: size")?;
        Ok(i)
    }

    pub fn kind(&self) -> Result<FileType> {
        FileType::read((self.mode() >> 12 & 0xf) as u8)
    }

    /// Whether what is in it can be understood. (Its name, its attributes and its
    /// place are what they always are.)
    pub fn understood(flags: u64) -> Result<()> {
        match flags & INODE_NEEDS {
            0 => Ok(()),
            needs => Err(FormatError::Unsupported {
                what: "flag of an inode",
                number: needs.trailing_zeros().into(),
            }),
        }
    }

    /// The first field that is outside its range, or not 0 although it does
    /// not belong to the type. Nothing is hidden by it. (Numbers that depend
    /// on other items are not asked here.)
    pub fn odd_field(&self, vol: &Volume) -> Option<&'static str> {
        let Ok(kind) = self.kind() else {
            return Some("inode: type");
        };
        let generation = 1..=vol.generation;
        let must_be = [
            (self.mode() >> 16 == 0, "inode: mode"),
            (
                vol.later || Self::understood(self.flags()).is_ok(),
                "inode: flag that no feature of the volume explains",
            ),
            (
                generation.contains(&self.created_generation())
                    && generation.contains(&self.changed_generation())
                    && self.created_generation() <= self.changed_generation(),
                "inode: generation",
            ),
            (self.change_seq() != u64::MAX, "inode: change counter"),
            (
                match kind {
                    FileType::Regular => true,
                    FileType::Symlink => (1..=MAX_TARGET).contains(&self.size()),
                    _ => self.size() == 0,
                },
                "inode: size",
            ),
            (
                if kind.is_device() {
                    self.device() <= u32::MAX.into()
                } else {
                    self.device() == 0
                },
                "inode: device number",
            ),
            (
                match kind {
                    FileType::Folder => self.next_index() >= FIRST_DIR_INDEX,
                    _ => self.next_index() == 0,
                },
                "inode: next index",
            ),
            (
                [self.atime(), self.mtime(), self.ctime(), self.created()]
                    .iter()
                    .all(|t| t.nanos < 1_000_000_000),
                "inode: time",
            ),
        ];
        must_be.iter().find(|(right, _)| !right).map(|&(_, n)| n)
    }
}

/// A device number in the form of the inode. `None`: it does not fit.
pub fn device_number(major: u32, minor: u32) -> Option<u64> {
    (major < 1 << 12 && minor < 1 << 20)
        .then(|| u64::from(minor & 0xff | major << 8 | (minor & 0xf_ff00) << 12))
}

/// Major and minor of the field `device`.
pub fn major_minor(device: u64) -> (u32, u32) {
    let d = device as u32;
    (d >> 8 & 0xfff, d & 0xff | d >> 12 & 0xf_ff00)
}
