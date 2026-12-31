// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Send and receive (docs/v1/STREAM.md).
//!
//! `no_std` + `alloc` implementation of:
//! - [`stream`]: the records, their CRCs, and optional LZ4 compression of `WRITE`
//!   payloads. (Their places are in [`crate::format::stream`].)
//! - `diff`: copy-on-write subtree-skipping diff walker powering
//!   [`crate::engine::fs::Volume::send`].
//! - `receive`: validating stream applier with internal create-with-ino,
//!   orphan-tree protection, incremental base snapshot lookup, and atomic
//!   finalization powering [`crate::engine::fs::Volume::receive`].

use alloc::vec::Vec;

mod diff;
mod receive;
pub mod stream;

#[cfg(test)]
pub(crate) use receive::{TEST_LOST_COMMIT, TEST_RECEIVE_STEPS};

pub use diff::SendCursor;
#[cfg(test)]
pub(crate) use diff::with_number;
pub use stream::{
    EndRecord, FLAG_FINAL, FLAG_LZ4, FLAG_OPTIONAL, HeaderRecord, InodeRecord, MAX_DATA_LEN,
    MAX_RECORD_LEN, REC_DELETE, REC_END, REC_HEADER, REC_HOLE, REC_INODE, REC_LINK, REC_SUBVOL,
    REC_SYMLINK, REC_TRUNCATE, REC_UNLINK, REC_WRITE, REC_XATTR_DEL, REC_XATTR_SET, RECORD_CRC_LEN,
    RECORD_HEADER_LEN, Record, STREAM_MAGIC, STREAM_VERSION, StreamReader, StreamSink,
    StreamSource, StreamWriter, SubvolRecord,
};

/// Options for [`crate::engine::fs::Volume::send`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SendOptions {
    /// Compress `WRITE` payloads with LZ4 when smaller than raw bytes.
    pub lz4: bool,
}

impl SendOptions {
    /// Construct default send options (uncompressed).
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable LZ4 compression of `WRITE` payloads.
    pub fn with_lz4(mut self, lz4: bool) -> Self {
        self.lz4 = lz4;
        self
    }
}

/// Options for [`crate::engine::fs::Volume::receive`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiveOptions {
    /// Override the snapshot name from the stream's `SUBVOL` record (`None`
    /// keeps the sender's name).
    pub name: Option<Vec<u8>>,
    /// The new subvolume is one that every small reader can read (FORMAT 9). Only for a
    /// complete stream: with a difference it is as its parent is.
    pub basic: bool,
}

impl ReceiveOptions {
    /// Construct default receive options (use the snapshot name from the stream).
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the destination subvolume name.
    pub fn with_name(mut self, name: Vec<u8>) -> Self {
        self.name = Some(name);
        self
    }

    /// See `basic`.
    pub fn with_basic(mut self, basic: bool) -> Self {
        self.basic = basic;
        self
    }
}
