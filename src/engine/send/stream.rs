// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Writer and reader of a send stream (docs/v1/STREAM.md 2 to 5): records with their
//! CRC, the chained CRC in `END`, and LZ4 frames. The places of all fields stand in
//! [`crate::format::stream`].

use alloc::string::String;
use alloc::vec::Vec;

use crate::engine::fallible::try_vec_from_slice;
use crate::engine::format::{FIRST_FREE_INO, MAX_NAME, ROOT_INO, Result, field, get_u32};
use crate::engine::fs::{MAX_SYMLINK, XATTR_VALUE_MAX, valid_name, valid_time};
use crate::error::NxfsError;
use crate::format::fields::Time;
use crate::format::items::inode::FileType;
use crate::format::items::names::is_name;
use crate::format::stream::{
    DeleteMut, DeleteRef, EndMut, EndRef, HeadMut, HeadRef, HeaderMut, HeaderRef, HoleMut, HoleRef,
    InodeMut, InodeRef, LinkMut, LinkRef, MAX_PAYLOAD, NamedMut, NamedRef, SubvolMut, SubvolRef,
    TruncateMut, TruncateRef, WriteMut, WriteRef, XattrMut, XattrRef,
};
use crate::format::{END_INODE, MAX_FILE, MAX_GENERATION};
use crate::lz4;
use crate::storage::crc32c_update;

pub use crate::format::stream::{
    FLAG_FINAL, FLAG_LZ4, FLAG_OPTIONAL, REC_DELETE, REC_END, REC_HEADER, REC_HOLE, REC_INODE,
    REC_LINK, REC_SUBVOL, REC_SYMLINK, REC_TRUNCATE, REC_UNLINK, REC_WRITE, REC_XATTR_DEL,
    REC_XATTR_SET, STREAM_MAGIC, STREAM_VERSION,
};

/// Bytes before each payload.
pub const RECORD_HEADER_LEN: usize = HeadRef::LEN;
/// The CRC32C behind it.
pub const RECORD_CRC_LEN: usize = 4;
/// Most data in one `WRITE` (1 MiB).
pub const MAX_DATA_LEN: usize = 1 << 20;
/// Largest record, with all around it.
pub const MAX_RECORD_LEN: usize = RECORD_HEADER_LEN + MAX_PAYLOAD + RECORD_CRC_LEN;
/// Largest piece of an LZ4 frame (64 KiB).
const LZ4_CHUNK_MAX: usize = 65_536;
/// So many names of unknown features are kept for a message.
const MAX_UNKNOWN_NAMES: usize = 16;

/// Output byte sink for a send stream (`no_std`-compatible; hosted callers can
/// wrap `std::io::Write`).
pub trait StreamSink {
    /// Write every byte of `buf` to the underlying destination.
    fn write_all(&mut self, buf: &[u8]) -> Result<()>;
}

impl StreamSink for Vec<u8> {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.try_reserve(buf.len()).map_err(|_| NxfsError::NoMem)?;
        self.extend_from_slice(buf);
        Ok(())
    }
}

impl<W: StreamSink + ?Sized> StreamSink for &mut W {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        (**self).write_all(buf)
    }
}

/// Input byte source for a send stream (`no_std`-compatible; hosted callers can
/// wrap `std::io::Read`).
pub trait StreamSource {
    /// Read up to `buf.len()` bytes into `buf`, returning `Ok(0)` at EOF.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
}

impl StreamSource for &[u8] {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = buf.len().min(self.len());
        buf[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
}

impl<R: StreamSource + ?Sized> StreamSource for &mut R {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        (**self).read(buf)
    }
}

/// Decoded `HEADER` record payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderRecord {
    pub volume_uuid: [u8; 16],
    pub snapshot_uuid: [u8; 16],
    /// Number of birth of the snapshot.
    pub snapshot_generation: u64,
    pub parent_uuid: [u8; 16],
    /// Number of birth of the parent; 0 in a complete stream.
    pub parent_generation: u64,
    /// For information; what is longer than its field is cut off.
    pub engine_version: String,
}

impl HeaderRecord {
    /// True when the stream is incremental (names a parent snapshot).
    pub fn is_incremental(&self) -> bool {
        self.parent_generation != 0
    }
}

/// Decoded `SUBVOL` record payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubvolRecord {
    pub name: Vec<u8>,
    pub next_ino: u64,
    pub created: (u64, u32),
}

/// Decoded `INODE` record payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodeRecord {
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub rdev: u64,
    pub flags: u64,
    pub size: u64,
    pub atime: (u64, u32),
    pub mtime: (u64, u32),
    pub ctime: (u64, u32),
    pub crtime: (u64, u32),
    pub project: u32,
}

/// Decoded `END` record payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndRecord {
    pub record_count: u64,
    pub total_payload_bytes: u64,
    pub chained_crc: u32,
}

/// A decoded send-stream record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    Header(HeaderRecord),
    Subvol(SubvolRecord),
    Inode(InodeRecord),
    Link {
        dir_ino: u64,
        target_ino: u64,
        name: Vec<u8>,
    },
    Unlink {
        dir_ino: u64,
        name: Vec<u8>,
    },
    Symlink {
        ino: u64,
        target: Vec<u8>,
    },
    Write {
        ino: u64,
        offset: u64,
        data: Vec<u8>,
    },
    Hole {
        ino: u64,
        offset: u64,
        length: u64,
    },
    Truncate {
        ino: u64,
        size: u64,
    },
    XattrSet {
        ino: u64,
        name: Vec<u8>,
        value: Vec<u8>,
    },
    XattrDel {
        ino: u64,
        name: Vec<u8>,
    },
    Delete {
        ino: u64,
    },
    End(EndRecord),
}

/// Compress `data` into our bounded 64 KiB-chunked LZ4 frame format:
/// `uncompressed_len: u32`, followed by chunks of
/// `raw_len: u32 | comp_len: u32 | bytes` (where `comp_len == 0` stores `raw_len`
/// uncompressed bytes). Returns `None` if the framed output is not strictly
/// smaller than `data`.
fn compress_lz4_frame(data: &[u8]) -> Result<Option<Vec<u8>>> {
    if data.len() < 32 || data.len() > MAX_DATA_LEN {
        return Ok(None);
    }
    let mut out = Vec::new();
    out.try_reserve(data.len()).map_err(|_| NxfsError::NoMem)?;
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    let mut tmp = Vec::new();
    let chunk_cap = data.len().min(LZ4_CHUNK_MAX);
    tmp.try_reserve_exact(chunk_cap)
        .map_err(|_| NxfsError::NoMem)?;
    tmp.resize(chunk_cap, 0);
    for chunk in data.chunks(LZ4_CHUNK_MAX) {
        let raw_len = chunk.len() as u32;
        if let Some(clen) = lz4::compress_block(chunk, &mut tmp[..chunk.len()])
            && clen < chunk.len()
        {
            out.extend_from_slice(&raw_len.to_le_bytes());
            out.extend_from_slice(&(clen as u32).to_le_bytes());
            out.extend_from_slice(&tmp[..clen]);
        } else {
            out.extend_from_slice(&raw_len.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(chunk);
        }
        if out.len() >= data.len() {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

/// Decompress a frame written by [`compress_lz4_frame`], strictly validating
/// all bounds and lengths.
fn decompress_lz4_frame(src: &[u8]) -> Result<Vec<u8>> {
    let hdr = field(src, 0, 4)?;
    let uncompressed_len = get_u32(hdr, 0) as usize;
    if uncompressed_len == 0 || uncompressed_len > MAX_DATA_LEN {
        return Err(NxfsError::Corrupted);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(uncompressed_len)
        .map_err(|_| NxfsError::NoMem)?;
    let mut pos = 4usize;
    while out.len() < uncompressed_len {
        let ch = field(src, pos, 8)?;
        let raw_len = get_u32(ch, 0) as usize;
        let comp_len = get_u32(ch, 4) as usize;
        pos += 8;
        if raw_len == 0
            || raw_len > LZ4_CHUNK_MAX
            || out
                .len()
                .checked_add(raw_len)
                .is_none_or(|e| e > uncompressed_len)
        {
            return Err(NxfsError::Corrupted);
        }
        if comp_len == 0 {
            let raw = field(src, pos, raw_len)?;
            out.extend_from_slice(raw);
            pos += raw_len;
        } else {
            let comp = field(src, pos, comp_len)?;
            let prev = out.len();
            out.resize(prev + raw_len, 0);
            let produced =
                lz4::decompress_block(comp, &mut out[prev..]).map_err(|_| NxfsError::Corrupted)?;
            if produced != raw_len {
                return Err(NxfsError::Corrupted);
            }
            pos += comp_len;
        }
    }
    if pos != src.len() {
        return Err(NxfsError::Corrupted);
    }
    Ok(out)
}

/// Serializable writer counters carried across resumable
/// [`crate::engine::send::SendCursor`] steps without holding a sink reference.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamWriterState {
    pub(crate) lz4: bool,
    pub(crate) record_count: u64,
    pub(crate) total_payload_bytes: u64,
    pub(crate) chain: u32,
    pub(crate) ended: bool,
}

impl StreamWriterState {
    pub(crate) const fn new(lz4: bool) -> Self {
        Self {
            lz4,
            record_count: 0,
            total_payload_bytes: 0,
            chain: !0u32,
            ended: false,
        }
    }
}

/// Streaming writer for NXFS send records.
pub struct StreamWriter<'a, W: StreamSink> {
    sink: &'a mut W,
    lz4: bool,
    record_count: u64,
    total_payload_bytes: u64,
    chain: u32,
    ended: bool,
}

impl<'a, W: StreamSink> StreamWriter<'a, W> {
    /// Create a writer over `sink`. When `lz4` is true, `WRITE` payloads that
    /// compress smaller than their raw bytes are sent with [`FLAG_LZ4`].
    pub fn new(sink: &'a mut W, lz4: bool) -> Self {
        Self::from_state(sink, StreamWriterState::new(lz4))
    }

    pub(crate) fn from_state(sink: &'a mut W, state: StreamWriterState) -> Self {
        Self {
            sink,
            lz4: state.lz4,
            record_count: state.record_count,
            total_payload_bytes: state.total_payload_bytes,
            chain: state.chain,
            ended: state.ended,
        }
    }

    pub(crate) fn into_state(self) -> StreamWriterState {
        StreamWriterState {
            lz4: self.lz4,
            record_count: self.record_count,
            total_payload_bytes: self.total_payload_bytes,
            chain: self.chain,
            ended: self.ended,
        }
    }

    pub(crate) fn sink(&self) -> &W {
        self.sink
    }

    /// Write a record as it is: its fixed part, and what follows it. Every record but
    /// `END` counts for the chained CRC.
    pub fn write_raw(&mut self, ty: u16, flags: u16, fixed: &[u8], rest: &[&[u8]]) -> Result<()> {
        if self.ended {
            return Err(NxfsError::Invalid);
        }
        let len = rest
            .iter()
            .fold(fixed.len(), |n, r| n.saturating_add(r.len()));
        if len > MAX_PAYLOAD || fixed.len() > usize::from(u16::MAX) {
            return Err(NxfsError::ArgTooBig);
        }
        let mut head = [0u8; RECORD_HEADER_LEN];
        HeadMut::over(&mut head)?
            .set_record_type(ty)
            .set_flags(flags)
            .set_payload_len(len as u32)
            .set_fixed_len(fixed.len() as u16);
        let mut crc = !0u32;
        for part in [&head[..], fixed].iter().chain(rest) {
            crc = crc32c_update(crc, part);
            self.sink.write_all(part)?;
        }
        let crc = (!crc).to_le_bytes();
        self.sink.write_all(&crc)?;
        if ty == REC_END {
            self.ended = true;
        } else {
            self.chain = crc32c_update(self.chain, &crc);
            self.record_count = self.record_count.checked_add(1).ok_or(NxfsError::Invalid)?;
            self.total_payload_bytes = self
                .total_payload_bytes
                .checked_add(len as u64)
                .ok_or(NxfsError::Invalid)?;
        }
        Ok(())
    }

    /// Encode and write one typed stream record (use [`Self::finish`] to emit
    /// `END`).
    pub fn write_record(&mut self, rec: &Record) -> Result<()> {
        match rec {
            Record::Header(h) => self.write_header(h),
            Record::Subvol(s) => {
                if !is_name(&s.name) || !valid_time(s.created) {
                    return Err(NxfsError::Invalid);
                }
                let mut p = [0u8; SubvolRef::LEN];
                SubvolMut::over(&mut p)?
                    .set_next_ino(s.next_ino)
                    .set_created_seconds(s.created.0 as i64)
                    .set_created_nanos(s.created.1)
                    .set_name_len(s.name.len() as u16);
                self.write_raw(REC_SUBVOL, 0, &p, &[&s.name])
            }
            Record::Inode(i) => self.write_inode_with_flags(i, 0),
            Record::Link {
                dir_ino,
                target_ino,
                name,
            } => {
                valid_name(name)?;
                let mut p = [0u8; LinkRef::LEN];
                LinkMut::over(&mut p)?
                    .set_folder(*dir_ino)
                    .set_inode(*target_ino)
                    .set_name_len(name.len() as u16);
                self.write_raw(REC_LINK, 0, &p, &[name])
            }
            Record::Unlink { dir_ino, name } => {
                valid_name(name)?;
                self.write_named(REC_UNLINK, *dir_ino, name)
            }
            Record::Symlink { ino, target } => {
                if target.is_empty() || target.len() > MAX_SYMLINK || target.contains(&0) {
                    return Err(NxfsError::Invalid);
                }
                self.write_named(REC_SYMLINK, *ino, target)
            }
            Record::Write { ino, offset, data } => {
                if data.len() > MAX_DATA_LEN {
                    return Err(NxfsError::ArgTooBig);
                }
                if data.is_empty() {
                    return Err(NxfsError::Invalid);
                }
                let compressed = if self.lz4 {
                    compress_lz4_frame(data)?
                } else {
                    None
                };
                let (flags, body) = match &compressed {
                    Some(c) => (FLAG_LZ4, c),
                    None => (0, data),
                };
                let mut p = [0u8; WriteRef::LEN];
                WriteMut::over(&mut p)?.set_inode(*ino).set_offset(*offset);
                self.write_raw(REC_WRITE, flags, &p, &[body])
            }
            Record::Hole {
                ino,
                offset,
                length,
            } => {
                let mut p = [0u8; HoleRef::LEN];
                HoleMut::over(&mut p)?
                    .set_inode(*ino)
                    .set_offset(*offset)
                    .set_length(*length);
                self.write_raw(REC_HOLE, 0, &p, &[])
            }
            Record::Truncate { ino, size } => {
                let mut p = [0u8; TruncateRef::LEN];
                TruncateMut::over(&mut p)?.set_inode(*ino).set_size(*size);
                self.write_raw(REC_TRUNCATE, 0, &p, &[])
            }
            Record::XattrSet { ino, name, value } => {
                if !is_xattr_name(name) || value.len() > XATTR_VALUE_MAX {
                    return Err(NxfsError::Invalid);
                }
                let mut p = [0u8; XattrRef::LEN];
                XattrMut::over(&mut p)?
                    .set_inode(*ino)
                    .set_name_len(name.len() as u16)
                    .set_value_len(value.len() as u32);
                self.write_raw(REC_XATTR_SET, 0, &p, &[name, value])
            }
            Record::XattrDel { ino, name } => {
                if !is_xattr_name(name) {
                    return Err(NxfsError::Invalid);
                }
                self.write_named(REC_XATTR_DEL, *ino, name)
            }
            Record::Delete { ino } => {
                let mut p = [0u8; DeleteRef::LEN];
                DeleteMut::over(&mut p)?.set_inode(*ino);
                self.write_raw(REC_DELETE, 0, &p, &[])
            }
            Record::End(_) => Err(NxfsError::Invalid),
        }
    }

    fn write_header(&mut self, h: &HeaderRecord) -> Result<()> {
        let mut program = [0u8; 24];
        let mut n = h.engine_version.len().min(program.len());
        while !h.engine_version.is_char_boundary(n) {
            n -= 1;
        }
        program[..n].copy_from_slice(&h.engine_version.as_bytes()[..n]);
        let mut p = [0u8; HeaderRef::LEN];
        // (No feature: the first version has none.)
        HeaderMut::over(&mut p)?
            .set_magic(STREAM_MAGIC)
            .set_version(STREAM_VERSION)
            .set_public_uuid(h.volume_uuid)
            .set_subvol_uuid(h.snapshot_uuid)
            .set_birth(h.snapshot_generation)
            .set_parent_uuid(h.parent_uuid)
            .set_parent_birth(h.parent_generation)
            .set_program(program);
        self.write_raw(REC_HEADER, 0, &p, &[])
    }

    /// A record with an inode and one text behind it.
    fn write_named(&mut self, ty: u16, ino: u64, text: &[u8]) -> Result<()> {
        let mut p = [0u8; NamedRef::LEN];
        NamedMut::over(&mut p)?
            .set_inode(ino)
            .set_name_len(text.len() as u16);
        self.write_raw(ty, 0, &p, &[text])
    }

    pub(crate) fn write_inode_with_flags(&mut self, i: &InodeRecord, flags: u16) -> Result<()> {
        let time = |t: (u64, u32)| Time {
            seconds: t.0 as i64,
            nanos: t.1,
        };
        let mut p = [0u8; InodeRef::LEN];
        InodeMut::over(&mut p)?
            .set_inode(i.ino)
            .set_mode(i.mode)
            .set_uid(i.uid)
            .set_gid(i.gid)
            .set_links(i.nlink)
            .set_device(i.rdev)
            .set_flags(i.flags)
            .set_size(i.size)
            .set_times([i.atime, i.mtime, i.ctime, i.crtime].map(time))
            .set_project(i.project);
        self.write_raw(REC_INODE, flags, &p, &[])
    }

    /// Encode and write a final-phase `INODE` record carrying [`FLAG_FINAL`].
    pub fn write_inode_final(&mut self, i: &InodeRecord) -> Result<()> {
        self.write_inode_with_flags(i, FLAG_FINAL)
    }

    /// Emit the terminating `END` record in place, leaving the writer in the
    /// ended state so callers can extract [`StreamWriterState`].
    pub(crate) fn finish_in_place(&mut self) -> Result<EndRecord> {
        let end = EndRecord {
            record_count: self.record_count,
            total_payload_bytes: self.total_payload_bytes,
            chained_crc: !self.chain,
        };
        let mut p = [0u8; EndRef::LEN];
        EndMut::over(&mut p)?
            .set_records(end.record_count)
            .set_payload_bytes(end.total_payload_bytes)
            .set_crc_of_crcs(end.chained_crc);
        self.write_raw(REC_END, 0, &p, &[])?;
        Ok(end)
    }

    /// Emit the terminating `END` record containing the record count, total
    /// payload bytes, and chained CRC32C over all preceding record CRCs.
    pub fn finish(mut self) -> Result<EndRecord> {
        self.finish_in_place()
    }
}

fn is_xattr_name(name: &[u8]) -> bool {
    (1..=MAX_NAME).contains(&name.len()) && !name.contains(&0)
}

fn read_exact<R: StreamSource>(src: &mut R, buf: &mut [u8]) -> Result<()> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let n = src.read(&mut buf[pos..])?;
        if n == 0 {
            return Err(NxfsError::Corrupted);
        }
        pos += n;
    }
    Ok(())
}

/// Streaming reader and validator for NXFS send records.
pub struct StreamReader<'a, R: StreamSource> {
    source: &'a mut R,
    record_count: u64,
    total_payload_bytes: u64,
    chain: u32,
    ended: bool,
    skipped_optional: u64,
    unknown_features: Vec<String>,
}

impl<'a, R: StreamSource> StreamReader<'a, R> {
    /// Create a reader over `source`.
    pub fn new(source: &'a mut R) -> Self {
        Self {
            source,
            record_count: 0,
            total_payload_bytes: 0,
            chain: !0u32,
            ended: false,
            skipped_optional: 0,
            unknown_features: Vec::new(),
        }
    }

    /// Number of unknown records with [`FLAG_OPTIONAL`] skipped so far.
    pub fn skipped_optional(&self) -> u64 {
        self.skipped_optional
    }

    /// If `HEADER` was refused with `NotSupported`: the features this version lacks.
    /// None there: the stream has a later version.
    pub fn unknown_features(&self) -> &[String] {
        &self.unknown_features
    }

    /// Read and validate the next record. Unknown records with
    /// [`FLAG_OPTIONAL`] are verified, folded into the chained CRC, and
    /// skipped transparently. Returns `Ok(None)` after `END` has been read.
    pub fn next_record(&mut self) -> Result<Option<Record>> {
        Ok(self.next_record_with_flags()?.map(|(r, _)| r))
    }

    /// Like [`Self::next_record`], also returning the wire record flags.
    pub fn next_record_with_flags(&mut self) -> Result<Option<(Record, u16)>> {
        if self.ended {
            return Ok(None);
        }
        loop {
            let mut raw = [0u8; RECORD_HEADER_LEN];
            read_exact(self.source, &mut raw)?;
            let head = HeadRef::over(&raw)?;
            let (ty, flags) = (head.record_type(), head.flags());
            let len = head.payload_len() as usize;
            let fixed_len = usize::from(head.fixed_len());
            if len > MAX_PAYLOAD || fixed_len > len {
                return Err(NxfsError::Corrupted);
            }
            let mut payload = Vec::new();
            payload
                .try_reserve_exact(len)
                .map_err(|_| NxfsError::NoMem)?;
            payload.resize(len, 0);
            read_exact(self.source, &mut payload)?;
            let mut crc_bytes = [0u8; RECORD_CRC_LEN];
            read_exact(self.source, &mut crc_bytes)?;
            let crc = crc32c_update(crc32c_update(!0, &raw), &payload);
            if get_u32(&crc_bytes, 0) != !crc {
                return Err(NxfsError::Corrupted);
            }
            let (fixed, rest) = payload.split_at(fixed_len);
            let known = (REC_HEADER..=REC_END).contains(&ty);
            if known {
                check_flags(ty, flags)?;
            }
            if ty == REC_END {
                let end = self.read_end(fixed, rest)?;
                return Ok(Some((Record::End(end), flags)));
            }
            self.chain = crc32c_update(self.chain, &crc_bytes);
            self.record_count = self
                .record_count
                .checked_add(1)
                .ok_or(NxfsError::Corrupted)?;
            self.total_payload_bytes = self
                .total_payload_bytes
                .checked_add(len as u64)
                .ok_or(NxfsError::Corrupted)?;
            if !known {
                if flags & FLAG_OPTIONAL != 0 {
                    // HEADER and SUBVOL come first.
                    if self.record_count <= 2 {
                        return Err(NxfsError::Corrupted);
                    }
                    self.skipped_optional = self.skipped_optional.saturating_add(1);
                    continue;
                }
                return Err(NxfsError::NotSupported);
            }
            let rec = match ty {
                REC_HEADER => {
                    decode_header(fixed, rest, &mut self.unknown_features).map(Record::Header)
                }
                _ => decode_payload(ty, flags, fixed, rest),
            };
            return rec.map(|r| Some((r, flags)));
        }
    }

    fn read_end(&mut self, fixed: &[u8], rest: &[u8]) -> Result<EndRecord> {
        let e = EndRef::over(fixed)?;
        let end = EndRecord {
            record_count: e.records(),
            total_payload_bytes: e.payload_bytes(),
            chained_crc: e.crc_of_crcs(),
        };
        let mut trailing = [0u8; 1];
        if !rest.is_empty()
            || end.record_count != self.record_count
            || end.total_payload_bytes != self.total_payload_bytes
            || end.chained_crc != !self.chain
            || self.source.read(&mut trailing)? != 0
        {
            return Err(NxfsError::Corrupted);
        }
        self.ended = true;
        Ok(end)
    }
}

/// A flag that no version 1 reader knows is one of a later version. One that is known,
/// at a record where it has no meaning, is damage.
fn check_flags(ty: u16, flags: u16) -> Result<()> {
    if flags & !(FLAG_OPTIONAL | FLAG_LZ4 | FLAG_FINAL) != 0 {
        return Err(NxfsError::NotSupported);
    }
    let allowed = match ty {
        REC_WRITE => FLAG_OPTIONAL | FLAG_LZ4,
        REC_INODE => FLAG_OPTIONAL | FLAG_FINAL,
        _ => FLAG_OPTIONAL,
    };
    sound(flags & !allowed == 0)
}

fn sound(right: bool) -> Result<()> {
    match right {
        true => Ok(()),
        false => Err(NxfsError::Corrupted),
    }
}

/// `unknown` gets the names of the features that this version lacks.
fn decode_header(fixed: &[u8], rest: &[u8], unknown: &mut Vec<String>) -> Result<HeaderRecord> {
    // Magic and version stand there in every version; only then the rest is known.
    sound(field(fixed, 0, 8)? == STREAM_MAGIC)?;
    let version = field(fixed, 8, 2)?;
    if version != STREAM_VERSION.to_le_bytes() {
        return Err(match version {
            [0, 0] => NxfsError::Corrupted,
            _ => NxfsError::NotSupported,
        });
    }
    let h = HeaderRef::over(fixed)?;
    let mut names = rest;
    for _ in 0..h.features() {
        let (&len, tail) = names.split_first().ok_or(NxfsError::Corrupted)?;
        let name = field(tail, 0, len.into())?;
        sound(len != 0)?;
        if unknown.len() < MAX_UNKNOWN_NAMES {
            unknown.push(String::from_utf8_lossy(name).into_owned());
        }
        names = &tail[name.len()..];
    }
    sound(names.is_empty())?;
    if !unknown.is_empty() {
        return Err(NxfsError::NotSupported);
    }
    let born = |g: u64| (1..=MAX_GENERATION).contains(&g);
    let complete = h.parent_uuid() == [0; 16] && h.parent_birth() == 0;
    sound(h.subvol_uuid() != [0; 16] && born(h.birth()))?;
    sound(complete || h.parent_uuid() != [0; 16] && born(h.parent_birth()))?;
    let program = h.program();
    let program = program.split(|&c| c == 0).next().unwrap_or_default();
    Ok(HeaderRecord {
        volume_uuid: h.public_uuid(),
        snapshot_uuid: h.subvol_uuid(),
        snapshot_generation: h.birth(),
        parent_uuid: h.parent_uuid(),
        parent_generation: h.parent_birth(),
        engine_version: String::from_utf8_lossy(program).into_owned(),
    })
}

fn decode_inode(fixed: &[u8], rest: &[u8], last: bool) -> Result<InodeRecord> {
    let i = InodeRef::over(fixed)?;
    let kind = FileType::read((i.mode() >> 12 & 0xf) as u8)?;
    let times = i.times().map(|t| (t.seconds as u64, t.nanos));
    let device = match kind.is_device() {
        true => u32::MAX.into(),
        false => 0,
    };
    sound(
        rest.is_empty()
            && i.inode() >= ROOT_INO
            && i.mode() >> 16 == 0
            && i.device() <= device
            && times.into_iter().all(valid_time),
    )?;
    // Without the flag, links and size are not looked at.
    let size = match kind {
        FileType::Regular => MAX_FILE,
        FileType::Symlink => MAX_SYMLINK as u64,
        _ => 0,
    };
    sound(!last || i.size() <= size)?;
    crate::format::items::inode::InodeRef::understood(i.flags())?;
    let [atime, mtime, ctime, crtime] = times;
    Ok(InodeRecord {
        ino: i.inode(),
        mode: i.mode(),
        uid: i.uid(),
        gid: i.gid(),
        nlink: if last { i.links() } else { 0 },
        rdev: i.device(),
        flags: i.flags(),
        size: if last { i.size() } else { 0 },
        atime,
        mtime,
        ctime,
        crtime,
        project: i.project(),
    })
}

/// The text behind the fixed part is exactly as long as this part says.
fn text(rest: &[u8], len: u16) -> Result<Vec<u8>> {
    sound(rest.len() == usize::from(len))?;
    try_vec_from_slice(rest)
}

fn decode_payload(ty: u16, flags: u16, fixed: &[u8], rest: &[u8]) -> Result<Record> {
    let file = |ino: u64| ino > ROOT_INO;
    let in_file = |offset: u64, len: u64| offset.checked_add(len).is_some_and(|e| e <= MAX_FILE);
    let rec = match ty {
        REC_SUBVOL => {
            let s = SubvolRef::over(fixed)?;
            let created = (s.created_seconds() as u64, s.created_nanos());
            sound((FIRST_FREE_INO..=END_INODE).contains(&s.next_ino()) && valid_time(created))?;
            let name = text(rest, s.name_len())?;
            sound(is_name(&name))?;
            Record::Subvol(SubvolRecord {
                name,
                next_ino: s.next_ino(),
                created,
            })
        }
        REC_INODE => Record::Inode(decode_inode(fixed, rest, flags & FLAG_FINAL != 0)?),
        REC_LINK => {
            let l = LinkRef::over(fixed)?;
            let name = text(rest, l.name_len())?;
            sound(l.folder() >= ROOT_INO && file(l.inode()) && is_name(&name))?;
            Record::Link {
                dir_ino: l.folder(),
                target_ino: l.inode(),
                name,
            }
        }
        REC_UNLINK => {
            let n = NamedRef::over(fixed)?;
            let name = text(rest, n.name_len())?;
            sound(n.inode() >= ROOT_INO && is_name(&name))?;
            Record::Unlink {
                dir_ino: n.inode(),
                name,
            }
        }
        REC_SYMLINK => {
            let n = NamedRef::over(fixed)?;
            let target = text(rest, n.name_len())?;
            sound(file(n.inode()) && (1..=MAX_SYMLINK).contains(&target.len()))?;
            sound(!target.contains(&0))?;
            Record::Symlink {
                ino: n.inode(),
                target,
            }
        }
        REC_WRITE => {
            let w = WriteRef::over(fixed)?;
            let data = match flags & FLAG_LZ4 {
                0 => {
                    sound((1..=MAX_DATA_LEN).contains(&rest.len()))?;
                    try_vec_from_slice(rest)?
                }
                _ => decompress_lz4_frame(rest)?,
            };
            sound(file(w.inode()) && in_file(w.offset(), data.len() as u64))?;
            Record::Write {
                ino: w.inode(),
                offset: w.offset(),
                data,
            }
        }
        REC_HOLE => {
            let h = HoleRef::over(fixed)?;
            sound(rest.is_empty() && file(h.inode()))?;
            sound(h.length() > 0 && in_file(h.offset(), h.length()))?;
            Record::Hole {
                ino: h.inode(),
                offset: h.offset(),
                length: h.length(),
            }
        }
        REC_TRUNCATE => {
            let t = TruncateRef::over(fixed)?;
            sound(rest.is_empty() && file(t.inode()) && t.size() <= MAX_FILE)?;
            Record::Truncate {
                ino: t.inode(),
                size: t.size(),
            }
        }
        REC_XATTR_SET => {
            let x = XattrRef::over(fixed)?;
            let name = field(rest, 0, x.name_len().into())?;
            let value = &rest[name.len()..];
            sound(x.inode() >= ROOT_INO && is_xattr_name(name))?;
            sound(value.len() == x.value_len() as usize && value.len() <= XATTR_VALUE_MAX)?;
            Record::XattrSet {
                ino: x.inode(),
                name: try_vec_from_slice(name)?,
                value: try_vec_from_slice(value)?,
            }
        }
        REC_XATTR_DEL => {
            let n = NamedRef::over(fixed)?;
            let name = text(rest, n.name_len())?;
            sound(n.inode() >= ROOT_INO && is_xattr_name(&name))?;
            Record::XattrDel {
                ino: n.inode(),
                name,
            }
        }
        REC_DELETE => {
            let d = DeleteRef::over(fixed)?;
            sound(rest.is_empty() && file(d.inode()))?;
            Record::Delete { ino: d.inode() }
        }
        _ => return Err(NxfsError::NotSupported),
    };
    Ok(rec)
}
