// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Typed nxfs errors.
//!
//! The engine API uses [`NxfsError`] everywhere instead of raw `i32` errnos.
//! The raw-errno boundary remains only at the [`crate::storage::BlockDevice`]
//! trait (device I/O) and at the FUSE reply layer in the binary, where
//! [`NxfsError::errno`] converts back to the `i32` the kernel expects.
//!
//! This module is `no_std`-compatible: it only uses `core`.

use core::fmt;

/// Typed filesystem error returned by the engine ([`crate::engine::fs::Volume`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NxfsError {
    /// Path component or entry does not exist (ENOENT).
    NotFound,
    /// Name already exists (EEXIST).
    Exist,
    /// A path component that must be a directory is not one (ENOTDIR).
    NotDir,
    /// The operation requires a non-directory but got a directory (EISDIR).
    IsDir,
    /// Directory is not empty (ENOTEMPTY).
    NotEmp,
    /// No space left on the device, or no free inodes (ENOSPC).
    NoSpace,
    /// Invalid argument (EINVAL).
    Invalid,
    /// Operation is unsupported on this volume or by this implementation (ENOTSUP).
    NotSupported,
    /// Low-level I/O error (EIO).
    Io,
    /// On-disk data failed a checksum / structural check (EILSEQ).
    Corrupted,
    /// Too many hard links (EMLINK).
    TooManyLinks,
    /// Operation not permitted (EPERM).
    PermissionDenied,
    /// File too large (EFBIG).
    FileTooLarge,
    /// A handle's inode generation no longer matches (ESTALE).
    Stale,
    /// Write attempted on a read-only mount (EROFS).
    ReadOnly,
    /// The named extended attribute does not exist (ENODATA).
    NoData,
    /// An argument (e.g. an xattr value or name) exceeds its limit (E2BIG).
    ArgTooBig,
    /// Offset past the end of data for seek_data / seek_hole (ENXIO).
    NoSuchOffset,
    /// A name component longer than the limit (ENAMETOOLONG).
    NameTooLong,
    /// Encryption key rejected or authentication failed (EKEYREJECTED; E1).
    BadKey,
    /// Encrypted subvolume is locked; unlock it with a valid key first (ENOKEY; E2).
    Locked,
    /// Volume generation reached the 2^48 limit (EOVERFLOW).
    GenerationLimit,
    /// The call needs random numbers, and the caller has none now (EAGAIN).
    NoRandom,
    /// A basic subvolume, which every small reader must be able to read, and a feature
    /// that would keep it out, such as a pool, exclude each other (EINVAL).
    BasicSubvolume,
    /// The default subvolume cannot be opened, and no other one was named (EUCLEAN).
    NoDefaultSubvolume,
    /// Cannot allocate memory (ENOMEM): a fallible allocation failed.
    NoMem,
}

impl NxfsError {
    /// Map the error to the raw `i32` errno used at the FUSE / device boundary.
    pub const fn errno(self) -> i32 {
        match self {
            NxfsError::NotFound => 2,             // ENOENT
            NxfsError::Exist => 17,               // EEXIST
            NxfsError::NotDir => 20,              // ENOTDIR
            NxfsError::IsDir => 21,               // EISDIR
            NxfsError::NotEmp => 39,              // ENOTEMPTY
            NxfsError::NoSpace => 28,             // ENOSPC
            NxfsError::Invalid => 22,             // EINVAL
            NxfsError::NotSupported => 95,        // ENOTSUP
            NxfsError::Io => 5,                   // EIO
            NxfsError::Corrupted => 84,           // EILSEQ
            NxfsError::TooManyLinks => 31,        // EMLINK
            NxfsError::PermissionDenied => 1,     // EPERM
            NxfsError::FileTooLarge => 27,        // EFBIG
            NxfsError::Stale => 116,              // ESTALE
            NxfsError::ReadOnly => 30,            // EROFS
            NxfsError::NoData => 61,              // ENODATA
            NxfsError::ArgTooBig => 7,            // E2BIG
            NxfsError::NoSuchOffset => 6,         // ENXIO
            NxfsError::NameTooLong => 36,         // ENAMETOOLONG
            NxfsError::BadKey => 129,             // EKEYREJECTED
            NxfsError::Locked => 126,             // ENOKEY
            NxfsError::GenerationLimit => 75,     // EOVERFLOW
            NxfsError::NoRandom => 11,            // EAGAIN
            NxfsError::BasicSubvolume => 22,      // EINVAL
            NxfsError::NoDefaultSubvolume => 117, // EUCLEAN
            NxfsError::NoMem => 12,               // ENOMEM
        }
    }
}

impl From<NxfsError> for i32 {
    fn from(e: NxfsError) -> i32 {
        e.errno()
    }
}

/// Convert a raw `i32` errno (e.g. coming from the [`crate::storage::BlockDevice`]
/// layer, which still speaks raw errnos) into a typed error. Unknown values
/// fall back to [`NxfsError::Io`].
impl From<i32> for NxfsError {
    fn from(errno: i32) -> Self {
        match errno {
            2 => NxfsError::NotFound,
            17 => NxfsError::Exist,
            20 => NxfsError::NotDir,
            21 => NxfsError::IsDir,
            39 => NxfsError::NotEmp,
            28 => NxfsError::NoSpace,
            22 => NxfsError::Invalid,
            95 => NxfsError::NotSupported,
            5 => NxfsError::Io,
            84 => NxfsError::Corrupted,
            31 => NxfsError::TooManyLinks,
            1 => NxfsError::PermissionDenied,
            27 => NxfsError::FileTooLarge,
            116 => NxfsError::Stale,
            30 => NxfsError::ReadOnly,
            61 => NxfsError::NoData,
            7 => NxfsError::ArgTooBig,
            6 => NxfsError::NoSuchOffset,
            36 => NxfsError::NameTooLong,
            129 => NxfsError::BadKey,
            126 => NxfsError::Locked,
            75 => NxfsError::GenerationLimit,
            11 => NxfsError::NoRandom,
            12 => NxfsError::NoMem,
            117 => NxfsError::NoDefaultSubvolume,
            _ => NxfsError::Io,
        }
    }
}

impl fmt::Display for NxfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            NxfsError::NotFound => "no such file or directory",
            NxfsError::Exist => "file exists",
            NxfsError::NotDir => "not a directory",
            NxfsError::IsDir => "is a directory",
            NxfsError::NotEmp => "directory not empty",
            NxfsError::NoSpace => "no space left on device",
            NxfsError::Invalid => "invalid argument",
            NxfsError::NotSupported => "operation not supported",
            NxfsError::Io => "input/output error",
            NxfsError::Corrupted => "illegal byte sequence (on-disk corruption detected)",
            NxfsError::TooManyLinks => "too many links",
            NxfsError::PermissionDenied => "operation not permitted",
            NxfsError::FileTooLarge => "file too large",
            NxfsError::Stale => "stale file handle",
            NxfsError::ReadOnly => "read-only file system",
            NxfsError::NoData => "no data available",
            NxfsError::ArgTooBig => "argument list too long",
            NxfsError::NoSuchOffset => "no such device or address",
            NxfsError::NameTooLong => "file name too long",
            NxfsError::BadKey => "wrong key",
            NxfsError::Locked => "encryption key required (subvolume is locked)",
            NxfsError::GenerationLimit => "generation limit reached",
            NxfsError::NoRandom => "no random numbers available",
            NxfsError::BasicSubvolume => {
                "a basic subvolume excludes features that a small reader does not know"
            }
            NxfsError::NoDefaultSubvolume => {
                "the default subvolume is damaged or gone: name another one, or repair the volume"
            }
            NxfsError::NoMem => "cannot allocate memory",
        };
        f.write_str(msg)
    }
}

/// Result alias used throughout the engine API.
pub type Result<T> = core::result::Result<T, NxfsError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_mapping_matches_linux_values() {
        assert_eq!(NxfsError::NotFound.errno(), 2);
        assert_eq!(NxfsError::Exist.errno(), 17);
        assert_eq!(NxfsError::NotDir.errno(), 20);
        assert_eq!(NxfsError::IsDir.errno(), 21);
        assert_eq!(NxfsError::NotEmp.errno(), 39);
        assert_eq!(NxfsError::NoSpace.errno(), 28);
        assert_eq!(NxfsError::Invalid.errno(), 22);
        assert_eq!(NxfsError::Io.errno(), 5);
        assert_eq!(NxfsError::Corrupted.errno(), 84);
        assert_eq!(NxfsError::TooManyLinks.errno(), 31);
        assert_eq!(NxfsError::PermissionDenied.errno(), 1);
        assert_eq!(NxfsError::FileTooLarge.errno(), 27);
    }

    #[test]
    fn errno_round_trips_through_i32() {
        let all = [
            NxfsError::NotFound,
            NxfsError::Exist,
            NxfsError::NotDir,
            NxfsError::IsDir,
            NxfsError::NotEmp,
            NxfsError::NoSpace,
            NxfsError::Invalid,
            NxfsError::Io,
            NxfsError::Corrupted,
            NxfsError::TooManyLinks,
            NxfsError::PermissionDenied,
            NxfsError::FileTooLarge,
            NxfsError::Stale,
            NxfsError::ReadOnly,
            NxfsError::NoData,
            NxfsError::ArgTooBig,
            NxfsError::NoSuchOffset,
            NxfsError::NameTooLong,
            NxfsError::BadKey,
            NxfsError::Locked,
            NxfsError::GenerationLimit,
            NxfsError::NoRandom,
            NxfsError::NoDefaultSubvolume,
            NxfsError::NoMem,
        ];
        for e in all {
            let raw: i32 = e.into();
            assert_eq!(raw, e.errno());
            assert_eq!(NxfsError::from(raw), e);
        }
    }

    #[test]
    fn unknown_errno_falls_back_to_io() {
        assert_eq!(NxfsError::from(-1), NxfsError::Io);
        assert_eq!(NxfsError::from(999), NxfsError::Io);
    }

    #[test]
    fn display_is_human_readable() {
        assert_eq!(
            format!("{}", NxfsError::NotFound),
            "no such file or directory"
        );
        assert_eq!(format!("{}", NxfsError::NoSpace), "no space left on device");
    }
}
