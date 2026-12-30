// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Send-side CoW-aware tree diff walker (`docs/v1/STREAM.md`).
//!
//! Compares a parent snapshot tree `P` (or an empty tree for full send) and a
//! target read-only snapshot tree `S` in key order, skipping subtrees whose
//! `(block, generation, CRC)` child pointers are equal without reading them from
//! disk. Records are streamed in the strict §6 phase order so peak memory stays
//! bounded by one inode's metadata plus one 64 KiB I/O chunk.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use super::SendOptions;
use super::stream::{
    HeaderRecord, InodeRecord, Record, StreamSink, StreamWriter, StreamWriterState, SubvolRecord,
};
use crate::engine::format::{
    BLOCK, FIRST_FREE_INO, Key, ROOT_INO, ROOT_TREE, ReceivedItem, Result, T_DIR_INDEX,
    T_EXTENT_DATA, T_INODE, T_INODE_EXTREF, T_INODE_REF, T_RECEIVED, T_XATTR, TreePtr,
};
use crate::engine::fs::{
    COMPRESS_LZ4, EXT_INLINE, EXT_LOST, EXT_REGULAR, FileExtent, InodeItem, MAX_INLINE,
    MAX_SYMLINK, S_IFLNK, S_IFMT, S_IFREG, SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SUBVOL_READ_ONLY,
    SUBVOL_RECEIVING, SubvolItem, Volume, XValue, decode_extrefs, decode_index, decode_refs,
    decode_xattrs,
};
use crate::engine::node::{Body, Expect, Node};
use crate::engine::store::{Store, next_key};
use crate::error::NxfsError;
use crate::format::feature::has_unknown;
use crate::format::items::names::is_name;
use crate::format::registry::{Class, item_class, item_is_known};
use crate::format::slot::SlotRef;
use crate::format::{END_INODE, MAX_GENERATION};
use crate::storage::BlockDevice;

/// Maximum bytes emitted in a single `WRITE` record by the sender (64 KiB,
/// matching the engine's LZ4 block window and NexOS's small-heap budget).
const SEND_WRITE_CHUNK: usize = 64 * 1024;

/// Sink wrapper that counts raw wire bytes written during one [`Volume::send_step`].
struct CountingSink<'a, W: StreamSink> {
    inner: &'a mut W,
    written: usize,
}

impl<W: StreamSink> StreamSink for CountingSink<'_, W> {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.inner.write_all(buf)?;
        self.written = self.written.saturating_add(buf.len());
        Ok(())
    }
}

/// Resumable position within the lineage-replaced directory pass (Phases 1b and 4b).
#[derive(Clone, Debug)]
enum ReplacedPos {
    Scan {
        min_key: Key,
    },
    DirIndex {
        ino: u64,
        item_key: Key,
    },
    InodeRef {
        ino: u64,
        item_key: Key,
        entry_idx: usize,
    },
    InodeExtref {
        ino: u64,
        item_key: Key,
        entry_idx: usize,
    },
}

/// Phase and key-only position of an in-progress resumable send.
#[derive(Clone, Debug)]
enum SendPhase {
    Header,
    Subvol,
    UnlinkDirIndex {
        min_key: Key,
    },
    UnlinkReplaced(ReplacedPos),
    Delete {
        min_key: Key,
    },
    CreateInodes {
        min_key: Key,
    },
    LinkDirIndex {
        min_key: Key,
    },
    LinkReplaced(ReplacedPos),
    DataScan {
        min_key: Key,
    },
    FileData {
        ino: u64,
        next_fb: u64,
        cur_size: u64,
        inline_checked: bool,
        emit_xattr: bool,
        next_scan: Option<Key>,
    },
    XattrDiff {
        ino: u64,
        set_phase: bool,
        after_name: Option<Vec<u8>>,
        next_scan: Option<Key>,
    },
    FinalInodes {
        min_key: Key,
    },
    End,
    Done,
    /// A step returned an error: the stream is truncated and cannot resume.
    Failed,
}

/// Resumable state for a step-wise send (`Volume::send_begin` /
/// `Volume::send_step` / `Volume::send_end`).
///
/// Holds only logical keys, small counters, and stream-framing checksums — no
/// B-tree nodes, block addresses, or cached pointers — so arbitrary writes,
/// commits, snapshots, and reclamation may run on the volume between
/// [`Volume::send_step`] calls.
///
/// While live, the cursor pins its `snapshot` and optional `parent` subvolumes
/// in memory on the [`Volume`] so [`Volume::delete_subvol`] refuses them with
/// [`NxfsError::Invalid`]. Callers must pass the cursor to [`Volume::send_end`]
/// to release those pins (even after an error); if a cursor is dropped without
/// calling `send_end`, its pins remain in memory until the volume is unmounted.
pub struct SendCursor {
    snapshot: u64,
    parent: Option<u64>,
    writer: StreamWriterState,
    pending_header: Option<HeaderRecord>,
    pending_subvol: Option<SubvolRecord>,
    /// Of the snapshot: the number of each of its inodes is below it.
    next_ino: u64,
    phase: SendPhase,
    pinned: bool,
}

fn heap_block() -> Box<[u8; BLOCK]> {
    vec![0u8; BLOCK]
        .into_boxed_slice()
        .try_into()
        .expect("fixed block allocation length")
}

/// True when two live inode items share the same lineage (creation generation
/// and file type). A mismatch means the inode number was reused across
/// divergent snapshots and must be sent as `DELETE` + create.
fn same_lineage(p: &InodeItem, s: &InodeItem) -> bool {
    p.generation == s.generation && (p.mode & S_IFMT) == (s.mode & S_IFMT)
}

#[derive(Clone, Copy)]
enum CursorHead {
    Done,
    Node(Expect),
    Item(Key),
}

enum CursorFrame {
    Pending(Expect),
    Internal { node: Node, idx: usize },
    Leaf { node: Node, idx: usize },
}

struct TreeCursor {
    stack: Vec<CursorFrame>,
}

impl TreeCursor {
    fn empty() -> Self {
        Self { stack: Vec::new() }
    }

    fn new(tree: u64, root: TreePtr) -> Self {
        let exp = Store::<crate::storage::MemoryDisk>::root_expect_pub(tree, root);
        Self {
            stack: vec![CursorFrame::Pending(exp)],
        }
    }

    fn peek(&mut self) -> Result<CursorHead> {
        loop {
            match self.stack.last() {
                None => return Ok(CursorHead::Done),
                Some(CursorFrame::Pending(e)) => return Ok(CursorHead::Node(*e)),
                Some(CursorFrame::Internal { node, idx }) => {
                    if *idx >= node.len() {
                        self.stack.pop();
                        continue;
                    }
                    let exp = Store::<crate::storage::MemoryDisk>::child_expect_pub(node, *idx)?;
                    return Ok(CursorHead::Node(exp));
                }
                Some(CursorFrame::Leaf { node, idx }) => {
                    let Body::Leaf(items) = &node.body else {
                        return Err(NxfsError::Corrupted);
                    };
                    if *idx >= items.len() {
                        self.stack.pop();
                        continue;
                    }
                    return Ok(CursorHead::Item(items[*idx].0));
                }
            }
        }
    }

    fn current_val(&self) -> &[u8] {
        match self.stack.last() {
            Some(CursorFrame::Leaf { node, idx }) => match &node.body {
                Body::Leaf(items) => &items[*idx].1,
                Body::Internal(_) => &[],
            },
            _ => &[],
        }
    }

    fn advance_item(&mut self) {
        if let Some(CursorFrame::Leaf { idx, .. }) = self.stack.last_mut() {
            *idx += 1;
        }
    }

    fn skip_node(&mut self) {
        match self.stack.last_mut() {
            Some(CursorFrame::Pending(_)) => {
                self.stack.pop();
            }
            Some(CursorFrame::Internal { idx, .. }) => {
                *idx += 1;
            }
            _ => {}
        }
    }

    fn expand_node<D: BlockDevice>(&mut self, store: &Store<D>) -> Result<()> {
        let exp = match self.stack.last_mut() {
            Some(CursorFrame::Pending(e)) => {
                let e = *e;
                self.stack.pop();
                e
            }
            Some(CursorFrame::Internal { node, idx }) => {
                let e = Store::<D>::child_expect_pub(node, *idx)?;
                *idx += 1;
                e
            }
            _ => return Err(NxfsError::Invalid),
        };
        let node = store.load_node(&exp)?;
        if node.is_leaf() {
            self.stack.push(CursorFrame::Leaf { node, idx: 0 });
        } else {
            self.stack.push(CursorFrame::Internal { node, idx: 0 });
        }
        Ok(())
    }
}

/// Walk `parent_root` (if any) and `snap_root` in ascending key order starting
/// at `min_key`, skipping identical `(block, generation)` subtrees and subtrees
/// strictly below `min_key` without reading them. Calls
/// `on_diff(key, parent_val, snap_val)` for every key present in only one tree
/// or with differing values; stops early when `on_diff` returns `Ok(false)`.
/// Changed items one send step may visit without emitting a record before it
/// yields, so a mounted send never holds the volume lock for a whole-tree walk.
/// Tests use a small cap so the byte-identity tests also resume mid-walk.
const MAX_SILENT_VISITS_PER_STEP: u32 = if cfg!(test) { 3 } else { 65_536 };

fn walk_diff<D: BlockDevice>(
    store: &Store<D>,
    parent_root: Option<(u64, TreePtr)>,
    snap_root: (u64, TreePtr),
    min_key: Key,
    mut on_diff: impl FnMut(Key, Option<&[u8]>, Option<&[u8]>) -> Result<bool>,
) -> Result<()> {
    let mut p = match parent_root {
        Some((t, r)) => TreeCursor::new(t, r),
        None => TreeCursor::empty(),
    };
    let mut s = TreeCursor::new(snap_root.0, snap_root.1);
    loop {
        let ph = match p.peek()? {
            CursorHead::Node(ep) if ep.high.is_some_and(|h| h <= min_key) => {
                p.skip_node();
                continue;
            }
            CursorHead::Item(kp) if kp < min_key => {
                p.advance_item();
                continue;
            }
            h => h,
        };
        let sh = match s.peek()? {
            CursorHead::Node(es) if es.high.is_some_and(|h| h <= min_key) => {
                s.skip_node();
                continue;
            }
            CursorHead::Item(ks) if ks < min_key => {
                s.advance_item();
                continue;
            }
            h => h,
        };
        match (ph, sh) {
            (CursorHead::Done, CursorHead::Done) => break,
            (CursorHead::Done, CursorHead::Node(_)) => s.expand_node(store)?,
            (CursorHead::Node(_), CursorHead::Done) => p.expand_node(store)?,
            (CursorHead::Done, CursorHead::Item(ks)) => {
                if !on_diff(ks, None, Some(s.current_val()))? {
                    break;
                }
                s.advance_item();
            }
            (CursorHead::Item(kp), CursorHead::Done) => {
                if !on_diff(kp, Some(p.current_val()), None)? {
                    break;
                }
                p.advance_item();
            }
            (CursorHead::Node(ep), CursorHead::Node(es)) => {
                if (ep.block, ep.generation, ep.crc) == (es.block, es.generation, es.crc) {
                    // Shared copy-on-write subtree: identical, skip without I/O.
                    p.skip_node();
                    s.skip_node();
                } else if ep.high.is_some_and(|h| h <= es.low) {
                    p.expand_node(store)?;
                } else if es.high.is_some_and(|h| h <= ep.low) {
                    s.expand_node(store)?;
                } else if ep.level > es.level {
                    p.expand_node(store)?;
                } else if es.level > ep.level {
                    s.expand_node(store)?;
                } else if ep.low < es.low {
                    p.expand_node(store)?;
                } else if es.low < ep.low {
                    s.expand_node(store)?;
                } else {
                    p.expand_node(store)?;
                    s.expand_node(store)?;
                }
            }
            (CursorHead::Item(kp), CursorHead::Node(es)) => {
                if kp < es.low {
                    if !on_diff(kp, Some(p.current_val()), None)? {
                        break;
                    }
                    p.advance_item();
                } else {
                    s.expand_node(store)?;
                }
            }
            (CursorHead::Node(ep), CursorHead::Item(ks)) => {
                if ks < ep.low {
                    if !on_diff(ks, None, Some(s.current_val()))? {
                        break;
                    }
                    s.advance_item();
                } else {
                    p.expand_node(store)?;
                }
            }
            (CursorHead::Item(kp), CursorHead::Item(ks)) => match kp.cmp(&ks) {
                Ordering::Less => {
                    if !on_diff(kp, Some(p.current_val()), None)? {
                        break;
                    }
                    p.advance_item();
                }
                Ordering::Greater => {
                    if !on_diff(ks, None, Some(s.current_val()))? {
                        break;
                    }
                    s.advance_item();
                }
                Ordering::Equal => {
                    let vp = p.current_val();
                    let vs = s.current_val();
                    if vp != vs && !on_diff(kp, Some(vp), Some(vs))? {
                        break;
                    }
                    p.advance_item();
                    s.advance_item();
                }
            },
        }
    }
    Ok(())
}

fn is_replaced_inode<D: BlockDevice>(
    store: &Store<D>,
    parent: Option<u64>,
    snapshot: u64,
    ino: u64,
) -> Result<bool> {
    if ino <= ROOT_INO {
        return Ok(false);
    }
    let Some(pid) = parent else {
        return Ok(false);
    };
    let Some(p) = get_inode_in(store, pid, ino)? else {
        return Ok(false);
    };
    if p.nlink == 0 {
        return Ok(false);
    }
    let Some(s) = get_inode_in(store, snapshot, ino)? else {
        return Ok(false);
    };
    Ok(s.nlink > 0 && !same_lineage(&p, &s))
}

/// The stream has no place for an item of a type that this version does not know. If the
/// feature behind it is one that an old version can write past, the copy is right without
/// it; else the copy would lack something without a word (STREAM 6).
fn can_be_sent(k: Key) -> Result<()> {
    match item_is_known(k.ty) || item_class(k.ty) == Some(Class::Compat) {
        true => Ok(()),
        false => Err(NxfsError::NotSupported),
    }
}

fn inode_record(ino: u64, i: &InodeItem) -> InodeRecord {
    // (A receiver refuses what does not belong to the type.)
    let i = i.corrected();
    InodeRecord {
        ino,
        mode: i.mode,
        uid: i.uid,
        gid: i.gid,
        nlink: i.nlink,
        rdev: i.rdev,
        flags: i.flags,
        size: i.size,
        atime: i.atime,
        mtime: i.mtime,
        ctime: i.ctime,
        crtime: i.crtime,
        project: i.project,
    }
}

fn get_inode_in<D: BlockDevice>(
    store: &Store<D>,
    tree: u64,
    ino: u64,
) -> Result<Option<InodeItem>> {
    match store.get_shared(tree, &Key::new(ino, T_INODE, 0))? {
        Some(v) => Ok(Some(InodeItem::decode(&v)?.understood()?)),
        None => Ok(None),
    }
}

fn read_extent_block<D: BlockDevice>(
    vol: &Volume<D>,
    ext_start: u64,
    ext: &FileExtent,
    fb: u64,
    out: &mut [u8; BLOCK],
) -> Result<()> {
    if ext.compression != 0 {
        let d = vol.decompress_extent(ext)?;
        let at = usize::try_from(ext.extent_offset + (fb - ext_start) * BLOCK as u64)
            .map_err(|_| NxfsError::Corrupted)?;
        let blk = d.get(at..at + BLOCK).ok_or(NxfsError::Corrupted)?;
        out.copy_from_slice(blk);
        return Ok(());
    }
    let pb = ext
        .disk_start
        .checked_add(fb - ext_start)
        .ok_or(NxfsError::Corrupted)?;
    let crc = vol.csum_get(pb)?.ok_or(NxfsError::Corrupted)?;
    vol.store.read_verified_into(pb, crc, out)
}

fn copy_extent_block<D: BlockDevice>(
    vol: &Volume<D>,
    ext_start: u64,
    ext: &FileExtent,
    decomp: Option<&[u8]>,
    fb: u64,
    out: &mut [u8; BLOCK],
) -> Result<()> {
    if let Some(d) = decomp {
        let at = usize::try_from(ext.extent_offset + (fb - ext_start) * BLOCK as u64)
            .map_err(|_| NxfsError::Corrupted)?;
        let blk = d.get(at..at + BLOCK).ok_or(NxfsError::Corrupted)?;
        out.copy_from_slice(blk);
        return Ok(());
    }
    read_extent_block(vol, ext_start, ext, fb, out)
}

fn read_symlink_in<D: BlockDevice>(
    vol: &Volume<D>,
    tree: u64,
    ino: u64,
    item: &InodeItem,
) -> Result<Vec<u8>> {
    let v = vol
        .store
        .get_shared(tree, &Key::new(ino, T_EXTENT_DATA, 0))?
        .ok_or(NxfsError::Corrupted)?;
    let mut e = FileExtent::decode(&v)?;
    let len = usize::try_from(item.size).map_err(|_| NxfsError::Corrupted)?;
    match e.kind {
        EXT_INLINE if e.inline.len() == len => Ok(e.inline.take()),
        EXT_REGULAR if e.disk_len == 1 && len > MAX_INLINE && len <= MAX_SYMLINK => {
            let mut blk = heap_block();
            read_extent_block(vol, 0, &e, 0, &mut blk)?;
            Ok(blk[..len].to_vec())
        }
        _ => Err(NxfsError::Corrupted),
    }
}

fn inline_in<D: BlockDevice>(store: &Store<D>, tree: u64, ino: u64) -> Result<Option<Vec<u8>>> {
    match store.get_shared(tree, &Key::new(ino, T_EXTENT_DATA, 0))? {
        Some(v) => {
            let mut e = FileExtent::decode(&v)?;
            Ok((e.kind == EXT_INLINE).then(|| e.inline.take()))
        }
        None => Ok(None),
    }
}

/// Coverage of file block `fb` in a tree (treating `EXT_PREALLOC` as a hole).
enum BlockCov {
    Inline,
    Ext {
        start: u64,
        end: u64,
        ext: FileExtent,
    },
    HoleUntil(u64),
    /// What stands for lost data, up to this block: nobody knows what was there.
    LostUntil(u64),
}

/// Find the `EXT_REGULAR` extent covering `fb`, or the start of the next
/// `EXT_REGULAR` extent before `limit_blocks`.
fn regular_cov<D: BlockDevice>(
    store: &Store<D>,
    tree: u64,
    ino: u64,
    fb: u64,
    limit_blocks: u64,
) -> Result<BlockCov> {
    let off = fb
        .checked_mul(BLOCK as u64)
        .ok_or(NxfsError::FileTooLarge)?;
    if let Some((k, v)) = store.seek_le_shared(tree, &Key::new(ino, T_EXTENT_DATA, off))?
        && k.objectid == ino
        && k.ty == T_EXTENT_DATA
    {
        let e = FileExtent::decode(&v)?;
        let s = k.offset / BLOCK as u64;
        if e.is_data() {
            let end = s
                .checked_add(e.lblocks())
                .ok_or(NxfsError::Corrupted)?
                .min(limit_blocks);
            if fb < end && e.kind == EXT_LOST {
                return Ok(BlockCov::LostUntil(end));
            }
            if fb < end {
                store.run_end(e.disk_start, e.disk_len)?;
                return Ok(BlockCov::Ext {
                    start: s,
                    end,
                    ext: e,
                });
            }
        }
    }
    let mut cursor = fb;
    while cursor < limit_blocks {
        let cur_off = cursor
            .checked_mul(BLOCK as u64)
            .ok_or(NxfsError::FileTooLarge)?;
        let from = Key::new(ino, T_EXTENT_DATA, cur_off);
        let (_, hi) = Key::all_of(ino, T_EXTENT_DATA);
        let Some((k, v)) = store.first_in_shared(tree, &from, &hi)? else {
            break;
        };
        if !k.offset.is_multiple_of(BLOCK as u64) {
            return Err(NxfsError::Corrupted);
        }
        let s = k.offset / BLOCK as u64;
        if s >= limit_blocks {
            break;
        }
        let e = FileExtent::decode(&v)?;
        if e.is_data() {
            if s <= fb {
                return Err(NxfsError::Corrupted);
            }
            return Ok(BlockCov::HoleUntil(s));
        }
        let step = if e.is_mapped() { e.lblocks().max(1) } else { 1 };
        cursor = s.checked_add(step).ok_or(NxfsError::Corrupted)?;
    }
    Ok(BlockCov::HoleUntil(limit_blocks))
}

fn flush_write<W: StreamSink>(
    writer: &mut StreamWriter<'_, W>,
    ino: u64,
    buf_off: &mut Option<u64>,
    buf: &mut Vec<u8>,
    cur_size: &mut u64,
) -> Result<()> {
    if let Some(off) = buf_off.take()
        && !buf.is_empty()
    {
        let end = off + buf.len() as u64;
        writer.write_record(&Record::Write {
            ino,
            offset: off,
            data: core::mem::take(buf),
        })?;
        *cur_size = (*cur_size).max(end);
    }
    Ok(())
}

fn push_write_bytes<W: StreamSink>(
    writer: &mut StreamWriter<'_, W>,
    ino: u64,
    off: u64,
    bytes: &[u8],
    buf_off: &mut Option<u64>,
    buf: &mut Vec<u8>,
    cur_size: &mut u64,
) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let contiguous = buf_off.is_some_and(|start| start + buf.len() as u64 == off);
    if !contiguous || buf.len() + bytes.len() > SEND_WRITE_CHUNK {
        flush_write(writer, ino, buf_off, buf, cur_size)?;
    }
    if buf_off.is_none() {
        *buf_off = Some(off);
    }
    buf.extend_from_slice(bytes);
    if buf.len() >= SEND_WRITE_CHUNK {
        flush_write(writer, ino, buf_off, buf, cur_size)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn step_file_data_diff<D: BlockDevice, W: StreamSink>(
    vol: &Volume<D>,
    parent: Option<u64>,
    snapshot: u64,
    ino: u64,
    p_inode: Option<&InodeItem>,
    s_inode: &InodeItem,
    next_fb: &mut u64,
    cur_size: &mut u64,
    inline_checked: &mut bool,
    budget: usize,
    writer: &mut StreamWriter<'_, CountingSink<'_, W>>,
) -> Result<bool> {
    let s_size = s_inode.size;
    if *next_fb == u64::MAX {
        if *cur_size != s_size {
            writer.write_record(&Record::Truncate { ino, size: s_size })?;
        }
        return Ok(true);
    }

    let p_size = p_inode.map_or(0, |i| i.size);
    let p_inline = if *next_fb == 0 {
        match parent {
            Some(pid) if p_inode.is_some() => inline_in(&vol.store, pid, ino)?,
            _ => None,
        }
    } else {
        None
    };

    // Fast path when S stores the file inline.
    if !*inline_checked {
        *inline_checked = true;
        if let Some(s_inline) = inline_in(&vol.store, snapshot, ino)? {
            let same = if let Some(pi) = &p_inline {
                *pi == s_inline
            } else if let Some(pid) = parent
                && p_size >= s_size
            {
                let mut pblk = heap_block();
                let known =
                    match regular_cov(&vol.store, pid, ino, 0, p_size.div_ceil(BLOCK as u64))? {
                        BlockCov::Ext { start, ext, .. } => {
                            read_extent_block(vol, start, &ext, 0, &mut pblk)?;
                            true
                        }
                        BlockCov::LostUntil(_) => false,
                        BlockCov::Inline | BlockCov::HoleUntil(_) => {
                            pblk.fill(0);
                            true
                        }
                    };
                known && pblk[..s_inline.len()] == s_inline[..]
            } else {
                false
            };
            if !same && !s_inline.is_empty() {
                let len = s_inline.len() as u64;
                writer.write_record(&Record::Write {
                    ino,
                    offset: 0,
                    data: s_inline,
                })?;
                *cur_size = (*cur_size).max(len);
                if *cur_size != s_size && writer.sink().written >= budget {
                    *next_fb = u64::MAX;
                    return Ok(false);
                }
            }
            if *cur_size != s_size {
                writer.write_record(&Record::Truncate { ino, size: s_size })?;
            }
            return Ok(true);
        }
    }

    let p_blocks = p_size.div_ceil(BLOCK as u64);
    let s_blocks = s_size.div_ceil(BLOCK as u64);
    let mut fb = *next_fb;
    let mut buf_off: Option<u64> = None;
    let mut buf: Vec<u8> = Vec::new();
    let mut pblk = heap_block();
    let mut sblk = heap_block();

    while fb < s_blocks {
        let p_cov = if fb == 0 && p_inline.is_some() {
            BlockCov::Inline
        } else if let Some(pid) = parent
            && fb < p_blocks
        {
            regular_cov(&vol.store, pid, ino, fb, p_blocks)?
        } else {
            BlockCov::HoleUntil(s_blocks)
        };
        let s_cov = regular_cov(&vol.store, snapshot, ino, fb, s_blocks)?;

        match (p_cov, s_cov) {
            (_, BlockCov::LostUntil(_)) => return Err(NxfsError::Io),
            (BlockCov::HoleUntil(np), BlockCov::HoleUntil(ns)) => {
                flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
                fb = np.min(ns).min(s_blocks);
                if writer.sink().written >= budget {
                    *next_fb = fb;
                    return Ok(false);
                }
            }
            (BlockCov::Inline, BlockCov::HoleUntil(_)) => {
                flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
                writer.write_record(&Record::Hole {
                    ino,
                    offset: 0,
                    length: BLOCK as u64,
                })?;
                fb = 1;
                if writer.sink().written >= budget {
                    *next_fb = fb;
                    return Ok(false);
                }
            }
            (
                BlockCov::Ext { end: pe_end, .. } | BlockCov::LostUntil(pe_end),
                BlockCov::HoleUntil(ns),
            ) => {
                flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
                if writer.sink().written >= budget {
                    *next_fb = fb;
                    return Ok(false);
                }
                let end = pe_end.min(ns).min(s_blocks);
                // (The last block of a file of the largest size ends behind it.)
                let offset = fb * BLOCK as u64;
                writer.write_record(&Record::Hole {
                    ino,
                    offset,
                    length: ((end - fb) * BLOCK as u64).min(i64::MAX as u64 - offset),
                })?;
                fb = end;
                if writer.sink().written >= budget {
                    *next_fb = fb;
                    return Ok(false);
                }
            }
            (
                BlockCov::HoleUntil(np) | BlockCov::LostUntil(np),
                BlockCov::Ext {
                    start: ss,
                    end: se_end,
                    ext: se,
                },
            ) => {
                let end = np.min(se_end).min(s_blocks);
                let s_decomp = if se.compression != 0 {
                    Some(vol.decompress_extent(&se)?)
                } else {
                    None
                };
                for b in fb..end {
                    copy_extent_block(vol, ss, &se, s_decomp.as_deref(), b, &mut sblk)?;
                    let off = b * BLOCK as u64;
                    let take = (s_size - off).min(BLOCK as u64) as usize;
                    push_write_bytes(
                        writer,
                        ino,
                        off,
                        &sblk[..take],
                        &mut buf_off,
                        &mut buf,
                        cur_size,
                    )?;
                    if buf.is_empty() && writer.sink().written >= budget {
                        *next_fb = b + 1;
                        return Ok(false);
                    }
                }
                fb = end;
            }
            (
                BlockCov::Inline,
                BlockCov::Ext {
                    start: ss, ext: se, ..
                },
            ) => {
                pblk.fill(0);
                if let Some(pi) = &p_inline {
                    pblk[..pi.len()].copy_from_slice(pi);
                }
                read_extent_block(vol, ss, &se, 0, &mut sblk)?;
                let take = s_size.min(BLOCK as u64) as usize;
                if pblk[..take] != sblk[..take] {
                    push_write_bytes(
                        writer,
                        ino,
                        0,
                        &sblk[..take],
                        &mut buf_off,
                        &mut buf,
                        cur_size,
                    )?;
                } else {
                    flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
                }
                fb = 1;
            }
            (
                BlockCov::Ext {
                    start: ps,
                    end: pe_end,
                    ext: pe,
                },
                BlockCov::Ext {
                    start: ss,
                    end: se_end,
                    ext: se,
                },
            ) => {
                let end = pe_end.min(se_end).min(s_blocks);
                // 1. Extent identity check (zero disk reads).
                let same_extent = if pe.compression == 0 && se.compression == 0 {
                    pe.disk_start + (fb - ps) == se.disk_start + (fb - ss)
                } else if pe.compression == COMPRESS_LZ4 && se.compression == COMPRESS_LZ4 {
                    pe.disk_start == se.disk_start
                        && pe.extent_offset + (fb - ps) * BLOCK as u64
                            == se.extent_offset + (fb - ss) * BLOCK as u64
                } else {
                    false
                };
                if same_extent {
                    flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
                    fb = end;
                    if writer.sink().written >= budget {
                        *next_fb = fb;
                        return Ok(false);
                    }
                    continue;
                }
                // 2. Checksum check (for plain extents rewritten with the same
                //    data), verified byte-for-byte on checksum equality.
                //    Decompress each compressed extent at most once per run so
                //    two differing compressed extents do not thrash `zcache`.
                let p_decomp = if pe.compression != 0 {
                    Some(vol.decompress_extent(&pe)?)
                } else {
                    None
                };
                let s_decomp = if se.compression != 0 {
                    Some(vol.decompress_extent(&se)?)
                } else {
                    None
                };
                for b in fb..end {
                    let off = b * BLOCK as u64;
                    let take = (s_size - off).min(BLOCK as u64) as usize;
                    let equal = if pe.compression == 0 && se.compression == 0 {
                        let p_pb = pe
                            .disk_start
                            .checked_add(b - ps)
                            .ok_or(NxfsError::Corrupted)?;
                        let s_pb = se
                            .disk_start
                            .checked_add(b - ss)
                            .ok_or(NxfsError::Corrupted)?;
                        let p_crc = vol.csum_get(p_pb)?.ok_or(NxfsError::Corrupted)?;
                        let s_crc = vol.csum_get(s_pb)?.ok_or(NxfsError::Corrupted)?;
                        if p_crc == s_crc {
                            vol.store.read_verified_into(p_pb, p_crc, &mut pblk)?;
                            vol.store.read_verified_into(s_pb, s_crc, &mut sblk)?;
                            pblk[..take] == sblk[..take]
                        } else {
                            vol.store.read_verified_into(s_pb, s_crc, &mut sblk)?;
                            false
                        }
                    } else {
                        copy_extent_block(vol, ps, &pe, p_decomp.as_deref(), b, &mut pblk)?;
                        copy_extent_block(vol, ss, &se, s_decomp.as_deref(), b, &mut sblk)?;
                        pblk[..take] == sblk[..take]
                    };
                    if equal {
                        flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
                        if writer.sink().written >= budget {
                            *next_fb = b + 1;
                            return Ok(false);
                        }
                    } else {
                        push_write_bytes(
                            writer,
                            ino,
                            off,
                            &sblk[..take],
                            &mut buf_off,
                            &mut buf,
                            cur_size,
                        )?;
                        if buf.is_empty() && writer.sink().written >= budget {
                            *next_fb = b + 1;
                            return Ok(false);
                        }
                    }
                }
                fb = end;
            }
            // S never returns BlockCov::Inline because the inline fast-path ran above.
            (_, BlockCov::Inline) => return Err(NxfsError::Corrupted),
        }
    }

    flush_write(writer, ino, &mut buf_off, &mut buf, cur_size)?;
    if *cur_size != s_size {
        if writer.sink().written >= budget {
            *next_fb = u64::MAX;
            return Ok(false);
        }
        writer.write_record(&Record::Truncate { ino, size: s_size })?;
    }
    Ok(true)
}

fn collect_xattrs_in<D: BlockDevice>(
    store: &Store<D>,
    tree: u64,
    ino: u64,
) -> Result<BTreeMap<Vec<u8>, XValue>> {
    let items = store.range_shared(
        tree,
        Key::new(ino, T_XATTR, 0),
        Key::new(ino, T_XATTR + 1, 0),
        usize::MAX,
    )?;
    let mut map = BTreeMap::new();
    for (_, v) in items {
        for e in decode_xattrs(&v)?.1 {
            map.insert(e.name, e.value);
        }
    }
    Ok(map)
}

#[allow(clippy::too_many_arguments)]
fn step_xattr_diff<D: BlockDevice, W: StreamSink>(
    vol: &mut Volume<D>,
    parent: Option<u64>,
    snapshot: u64,
    ino: u64,
    s_inode: &InodeItem,
    set_phase: &mut bool,
    after_name: &mut Option<Vec<u8>>,
    budget: usize,
    writer: &mut StreamWriter<'_, CountingSink<'_, W>>,
) -> Result<bool> {
    let p_map = match parent {
        Some(pid) => collect_xattrs_in(&vol.store, pid, ino)?,
        None => BTreeMap::new(),
    };
    let s_map = collect_xattrs_in(&vol.store, snapshot, ino)?;
    // (The copy would lack one, an ACL for example, without a word.)
    if s_map.len() as u64 != s_inode.xattr_count {
        return Err(NxfsError::Corrupted);
    }
    if !*set_phase {
        for name in p_map.keys() {
            if after_name
                .as_ref()
                .is_some_and(|prev| name.as_slice() <= prev.as_slice())
            {
                continue;
            }
            if !s_map.contains_key(name) {
                writer.write_record(&Record::XattrDel {
                    ino,
                    name: name.clone(),
                })?;
                if writer.sink().written >= budget {
                    *after_name = Some(name.clone());
                    return Ok(false);
                }
            }
        }
        *set_phase = true;
        *after_name = None;
    }
    for (name, s_val) in s_map {
        if after_name
            .as_ref()
            .is_some_and(|prev| name.as_slice() <= prev.as_slice())
        {
            continue;
        }
        if let Some(p_val) = p_map.get(&name) {
            if *p_val == s_val {
                continue;
            }
            let p_bytes = vol.xattr_read_value(p_val)?;
            let s_bytes = vol.xattr_read_value(&s_val)?;
            if p_bytes == s_bytes {
                continue;
            }
            writer.write_record(&Record::XattrSet {
                ino,
                name: name.clone(),
                value: s_bytes,
            })?;
        } else {
            let s_bytes = vol.xattr_read_value(&s_val)?;
            writer.write_record(&Record::XattrSet {
                ino,
                name: name.clone(),
                value: s_bytes,
            })?;
        }
        if writer.sink().written >= budget {
            *after_name = Some(name);
            return Ok(false);
        }
    }
    Ok(true)
}

fn inode_diff_context<D: BlockDevice>(
    store: &Store<D>,
    parent: Option<u64>,
    snapshot: u64,
    ino: u64,
) -> Result<(Option<u64>, Option<InodeItem>, InodeItem)> {
    let s_inode = get_inode_in(store, snapshot, ino)?.ok_or(NxfsError::Corrupted)?;
    let raw_p_inode = match parent {
        Some(pid) => get_inode_in(store, pid, ino)?.filter(|i| i.nlink > 0),
        None => None,
    };
    // (Also one that the parent has only as an orphan: the receiver does not have it.)
    let replaced = ino > ROOT_INO
        && raw_p_inode
            .as_ref()
            .is_none_or(|p| !same_lineage(p, &s_inode));
    if replaced {
        Ok((None, None, s_inode))
    } else {
        Ok((parent, raw_p_inode, s_inode))
    }
}

fn next_data_phase(next_scan: Option<Key>) -> SendPhase {
    match next_scan {
        Some(min_key) => SendPhase::DataScan { min_key },
        None => SendPhase::FinalInodes { min_key: Key::MIN },
    }
}

impl<D: BlockDevice> Volume<D> {
    /// Identity `(uuid, generation)` used in send stream headers: a received
    /// subvolume's `T_RECEIVED` identity if present, else its own
    /// `(uuid, parent_generation)`.
    fn subvol_identity_shared(&self, id: u64, sv: &SubvolItem) -> Result<([u8; 16], u64)> {
        if let Some(raw) = self
            .store
            .get_shared(ROOT_TREE, &Key::new(id, T_RECEIVED, 0))?
        {
            let rec = ReceivedItem::decode(&raw)?;
            return Ok((rec.uuid, rec.generation));
        }
        Ok((sv.uuid, sv.parent_generation))
    }

    /// The file whose data or attributes the last `send` was reading when it failed: its
    /// path in the snapshot, or "inode N" if that cannot be found. `None`: it was at none.
    pub fn send_failed_at(&mut self) -> Option<String> {
        let (snapshot, ino) = self.send_failed_at?;
        Some(match self.path_of_inode(snapshot, ino) {
            Some(p) => String::from_utf8_lossy(&p).into_owned(),
            None => format!("inode {ino}"),
        })
    }

    /// Begin a resumable send of read-only `snapshot` (optionally incremental
    /// from read-only `parent`).
    ///
    /// Pins `snapshot` and `parent` in memory so [`Self::delete_subvol`]
    /// refuses them until [`Self::send_end`] is called (or the volume is
    /// unmounted). Works on both read-only and read-write mounts, including
    /// when a batched transaction is open on the writable selected subvolume.
    pub fn send_begin(
        &mut self,
        snapshot: u64,
        parent: Option<u64>,
        opts: &SendOptions,
    ) -> Result<SendCursor> {
        self.send_failed_at = None;
        let snap_sv = self.subvol_item_shared(snapshot)?;
        if snap_sv.flags & SUBVOL_DELETING != 0 {
            return Err(NxfsError::NotFound);
        }
        SubvolItem::understood(snap_sv.flags)?;
        if snap_sv.flags & SUBVOL_F_ENCRYPTED != 0 {
            return Err(NxfsError::NotSupported);
        }
        if snap_sv.flags & SUBVOL_RECEIVING != 0 || snap_sv.flags & SUBVOL_READ_ONLY == 0 {
            return Err(NxfsError::Invalid);
        }
        // What this version does not know would be missing without a word (STREAM 6).
        let slot = SlotRef::over(&self.store.slot_bytes[..])?;
        if has_unknown(&slot, Class::RoCompat) {
            return Err(NxfsError::NotSupported);
        }
        let born = |g: u64| (1..=MAX_GENERATION).contains(&g);
        let (snap_uuid, snap_gen) = self.subvol_identity_shared(snapshot, &snap_sv)?;
        if snap_uuid == [0u8; 16] || !born(snap_gen) {
            return Err(NxfsError::Invalid);
        }
        // No receiver takes a number behind it, or one that is none.
        if !(FIRST_FREE_INO..=END_INODE).contains(&snap_sv.next_ino) {
            return Err(NxfsError::Corrupted);
        }
        // Verify root pointer is readable up front, and that the root directory is one
        // that this version knows.
        self.store.root_ptr_shared(snapshot)?;
        get_inode_in(&self.store, snapshot, ROOT_INO)?;

        let (parent_uuid, parent_gen) = if let Some(pid) = parent {
            let p_sv = self.subvol_item_shared(pid)?;
            if p_sv.flags & SUBVOL_DELETING != 0 {
                return Err(NxfsError::NotFound);
            }
            SubvolItem::understood(p_sv.flags)?;
            if p_sv.flags & SUBVOL_F_ENCRYPTED != 0 {
                return Err(NxfsError::NotSupported);
            }
            if p_sv.flags & SUBVOL_RECEIVING != 0 || p_sv.flags & SUBVOL_READ_ONLY == 0 {
                return Err(NxfsError::Invalid);
            }
            let (pu, pg) = self.subvol_identity_shared(pid, &p_sv)?;
            if pu == [0u8; 16] || !born(pg) {
                return Err(NxfsError::Invalid);
            }
            self.store.root_ptr_shared(pid)?;
            (pu, pg)
        } else {
            ([0u8; 16], 0u64)
        };

        self.pin_subvol(snapshot);
        if let Some(pid) = parent {
            self.pin_subvol(pid);
        }

        let header = HeaderRecord {
            volume_uuid: self.store.committed.public_uuid,
            snapshot_uuid: snap_uuid,
            snapshot_generation: snap_gen,
            parent_uuid,
            parent_generation: parent_gen,
            engine_version: String::from(env!("CARGO_PKG_VERSION")),
        };
        let subvol = SubvolRecord {
            // (The first one of a volume has no name, and a stream needs one.)
            name: match is_name(&snap_sv.name) {
                true => snap_sv.name,
                false => format!("subvolume-{snapshot}").into_bytes(),
            },
            next_ino: snap_sv.next_ino,
            created: snap_sv.created,
        };

        Ok(SendCursor {
            snapshot,
            parent,
            writer: StreamWriterState::new(opts.lz4),
            pending_header: Some(header),
            next_ino: subvol.next_ino,
            pending_subvol: Some(subvol),
            phase: SendPhase::Header,
            pinned: true,
        })
    }

    /// Emit records into `sink` until about `budget_bytes` have been written or
    /// the stream is complete.
    ///
    /// Returns `Ok(true)` once the terminating `END` record has been written
    /// (subsequent calls also return `Ok(true)` without emitting more bytes),
    /// or `Ok(false)` when more steps remain. Between steps, arbitrary writes,
    /// commits, snapshots, and reclamation may run on the volume. The caller
    /// must still call [`Self::send_end`] after completion or error to unpin
    /// the snapshot and parent.
    pub fn send_step<W: StreamSink>(
        &mut self,
        cur: &mut SendCursor,
        sink: &mut W,
        budget_bytes: usize,
    ) -> Result<bool> {
        match cur.phase {
            SendPhase::Done => return Ok(true),
            SendPhase::Failed => return Err(NxfsError::Invalid),
            _ => {}
        }
        let budget = budget_bytes.max(1);
        let snap_root = (cur.snapshot, self.store.root_ptr_shared(cur.snapshot)?);
        let parent_root = match cur.parent {
            Some(pid) => Some((pid, self.store.root_ptr_shared(pid)?)),
            None => None,
        };

        let mut counting = CountingSink {
            inner: sink,
            written: 0,
        };
        let mut writer = StreamWriter::from_state(&mut counting, cur.writer);
        // Data and attribute values are read as those of the selected subvolume,
        // which can be an encrypted one.
        let selected = self.store.selected();
        self.store.select_for_read(cur.snapshot);
        let res = self.send_step_inner(cur, parent_root, snap_root, budget, &mut writer);
        self.store.select_for_read(selected);
        cur.writer = writer.into_state();
        if res.is_err() {
            // Bytes of a partial record may already be in the sink: a retry
            // must never report a truncated stream as complete.
            cur.phase = SendPhase::Failed;
        }
        res
    }

    fn send_step_inner<W: StreamSink>(
        &mut self,
        cur: &mut SendCursor,
        parent_root: Option<(u64, TreePtr)>,
        snap_root: (u64, TreePtr),
        budget: usize,
        writer: &mut StreamWriter<'_, CountingSink<'_, W>>,
    ) -> Result<bool> {
        let snapshot = cur.snapshot;
        let parent = cur.parent;
        // An unbounded step (`send()`) never yields early.
        let visit_cap = if budget == usize::MAX {
            u32::MAX
        } else {
            MAX_SILENT_VISITS_PER_STEP
        };

        loop {
            let phase = core::mem::replace(&mut cur.phase, SendPhase::Done);
            match phase {
                SendPhase::Header => {
                    let hdr = cur.pending_header.take().ok_or(NxfsError::Invalid)?;
                    writer.write_record(&Record::Header(hdr))?;
                    cur.phase = SendPhase::Subvol;
                }
                SendPhase::Subvol => {
                    let sv = cur.pending_subvol.take().ok_or(NxfsError::Invalid)?;
                    writer.write_record(&Record::Subvol(sv))?;
                    cur.phase = if parent.is_some() {
                        SendPhase::UnlinkDirIndex { min_key: Key::MIN }
                    } else {
                        SendPhase::CreateInodes { min_key: Key::MIN }
                    };
                }
                SendPhase::UnlinkDirIndex { min_key } => {
                    match step_dir_index(
                        &self.store,
                        parent_root,
                        snap_root,
                        false,
                        min_key,
                        budget,
                        writer,
                    )? {
                        Some(resume) => {
                            cur.phase = SendPhase::UnlinkDirIndex { min_key: resume };
                            return Ok(false);
                        }
                        None => {
                            cur.phase = match parent_root {
                                Some(_) => SendPhase::UnlinkReplaced(ReplacedPos::Scan {
                                    min_key: Key::MIN,
                                }),
                                None => SendPhase::Delete { min_key: Key::MIN },
                            };
                        }
                    }
                }
                SendPhase::UnlinkReplaced(mut pos) => {
                    let Some(proot) = parent_root else {
                        cur.phase = SendPhase::Delete { min_key: Key::MIN };
                        continue;
                    };
                    if step_replaced_dirs(
                        &self.store,
                        proot,
                        snap_root,
                        false,
                        &mut pos,
                        budget,
                        writer,
                    )? {
                        cur.phase = SendPhase::Delete { min_key: Key::MIN };
                    } else {
                        cur.phase = SendPhase::UnlinkReplaced(pos);
                        return Ok(false);
                    }
                }
                SendPhase::Delete { min_key } => {
                    let mut resume: Option<Key> = None;
                    let mut exhausted = false;
                    let mut visits = 0u32;
                    walk_diff(&self.store, parent_root, snap_root, min_key, |k, vp, vs| {
                        if k.ty == T_INODE
                            && k.objectid > ROOT_INO
                            && let Some(vp) = vp
                        {
                            let p_item = InodeItem::decode(vp)?.understood()?;
                            if p_item.nlink > 0 {
                                let keep = match vs {
                                    Some(b) => {
                                        let s_item = InodeItem::decode(b)?.understood()?;
                                        s_item.nlink > 0 && same_lineage(&p_item, &s_item)
                                    }
                                    None => false,
                                };
                                if !keep {
                                    writer.write_record(&Record::Delete { ino: k.objectid })?;
                                    if writer.sink().written >= budget {
                                        match next_key(k) {
                                            Some(nk) => resume = Some(nk),
                                            None => exhausted = true,
                                        }
                                        return Ok(false);
                                    }
                                }
                            }
                        }
                        visits += 1;
                        if visits >= visit_cap {
                            match next_key(k) {
                                Some(nk) => resume = Some(nk),
                                None => exhausted = true,
                            }
                            return Ok(false);
                        }
                        Ok(true)
                    })?;
                    if let Some(nk) = resume
                        && !exhausted
                    {
                        cur.phase = SendPhase::Delete { min_key: nk };
                        return Ok(false);
                    }
                    cur.phase = SendPhase::CreateInodes { min_key: Key::MIN };
                }
                SendPhase::CreateInodes { min_key } => {
                    let mut resume: Option<Key> = None;
                    let mut exhausted = false;
                    let mut visits = 0u32;
                    let next_ino = cur.next_ino;
                    walk_diff(&self.store, parent_root, snap_root, min_key, |k, vp, vs| {
                        if vs.is_some() {
                            can_be_sent(k)?;
                        }
                        if k.ty == T_INODE
                            && k.objectid > ROOT_INO
                            && let Some(vs) = vs
                        {
                            // (No receiver would take it.)
                            if k.objectid >= next_ino {
                                return Err(NxfsError::Corrupted);
                            }
                            let s_item = InodeItem::decode(vs)?.understood()?;
                            if s_item.nlink > 0 {
                                let same = match vp {
                                    Some(b) => {
                                        let p_item = InodeItem::decode(b)?.understood()?;
                                        p_item.nlink > 0 && same_lineage(&p_item, &s_item)
                                    }
                                    None => false,
                                };
                                if !same {
                                    let new = InodeRecord {
                                        nlink: 0,
                                        size: 0,
                                        ..inode_record(k.objectid, &s_item)
                                    };
                                    writer.write_record(&Record::Inode(new))?;
                                    if writer.sink().written >= budget {
                                        match next_key(k) {
                                            Some(nk) => resume = Some(nk),
                                            None => exhausted = true,
                                        }
                                        return Ok(false);
                                    }
                                }
                            }
                        }
                        visits += 1;
                        if visits >= visit_cap {
                            match next_key(k) {
                                Some(nk) => resume = Some(nk),
                                None => exhausted = true,
                            }
                            return Ok(false);
                        }
                        Ok(true)
                    })?;
                    if let Some(nk) = resume
                        && !exhausted
                    {
                        cur.phase = SendPhase::CreateInodes { min_key: nk };
                        return Ok(false);
                    }
                    cur.phase = SendPhase::LinkDirIndex { min_key: Key::MIN };
                }
                SendPhase::LinkDirIndex { min_key } => {
                    match step_dir_index(
                        &self.store,
                        parent_root,
                        snap_root,
                        true,
                        min_key,
                        budget,
                        writer,
                    )? {
                        Some(resume) => {
                            cur.phase = SendPhase::LinkDirIndex { min_key: resume };
                            return Ok(false);
                        }
                        None => {
                            cur.phase = match parent_root {
                                Some(_) => {
                                    SendPhase::LinkReplaced(ReplacedPos::Scan { min_key: Key::MIN })
                                }
                                None => SendPhase::DataScan { min_key: Key::MIN },
                            };
                        }
                    }
                }
                SendPhase::LinkReplaced(mut pos) => {
                    let Some(proot) = parent_root else {
                        cur.phase = SendPhase::DataScan { min_key: Key::MIN };
                        continue;
                    };
                    if step_replaced_dirs(
                        &self.store,
                        proot,
                        snap_root,
                        true,
                        &mut pos,
                        budget,
                        writer,
                    )? {
                        cur.phase = SendPhase::DataScan { min_key: Key::MIN };
                    } else {
                        cur.phase = SendPhase::LinkReplaced(pos);
                        return Ok(false);
                    }
                }
                SendPhase::DataScan { min_key } => {
                    let mut found: Option<(u64, bool, bool, Option<Key>)> = None;
                    let mut cur_ino: Option<u64> = None;
                    let mut cur_data = false;
                    let mut cur_xattr = false;
                    walk_diff(&self.store, parent_root, snap_root, min_key, |k, _, _| {
                        if cur_ino != Some(k.objectid) {
                            if let Some(prev) = cur_ino
                                && (cur_data || cur_xattr)
                            {
                                found = Some((
                                    prev,
                                    cur_data,
                                    cur_xattr,
                                    Some(Key::new(k.objectid, 0, 0)),
                                ));
                                cur_ino = None;
                                return Ok(false);
                            }
                            cur_ino = Some(k.objectid);
                            cur_data = false;
                            cur_xattr = false;
                        }
                        match k.ty {
                            T_INODE | T_EXTENT_DATA => cur_data = true,
                            T_XATTR => cur_xattr = true,
                            _ => {}
                        }
                        Ok(true)
                    })?;
                    if found.is_none()
                        && let Some(prev) = cur_ino
                        && (cur_data || cur_xattr)
                    {
                        found = Some((prev, cur_data, cur_xattr, None));
                    }

                    let Some((ino, data_flag, xattr_flag, next_scan)) = found else {
                        cur.phase = SendPhase::FinalInodes { min_key: Key::MIN };
                        continue;
                    };
                    let Some(s_inode) = get_inode_in(&self.store, snapshot, ino)? else {
                        cur.phase = next_data_phase(next_scan);
                        continue;
                    };
                    if s_inode.nlink == 0 {
                        cur.phase = next_data_phase(next_scan);
                        continue;
                    }
                    let raw_p_inode = match parent {
                        Some(pid) => get_inode_in(&self.store, pid, ino)?.filter(|i| i.nlink > 0),
                        None => None,
                    };
                    // (As in `inode_diff_context`.)
                    let replaced = ino > ROOT_INO
                        && raw_p_inode
                            .as_ref()
                            .is_none_or(|p| !same_lineage(p, &s_inode));
                    let eff_parent = if replaced { None } else { parent };
                    let p_inode = if replaced { None } else { raw_p_inode };
                    let emit_data = data_flag || replaced;
                    let emit_xattr = xattr_flag || replaced;

                    if emit_data {
                        match s_inode.mode & S_IFMT {
                            S_IFLNK => {
                                let failed = |v: &mut Self, r: Result<Vec<u8>>| {
                                    r.inspect_err(|_| v.send_failed_at = Some((snapshot, ino)))
                                };
                                let r = read_symlink_in(self, snapshot, ino, &s_inode);
                                let s_target = failed(self, r)?;
                                let same = if let (Some(pid), Some(pi)) = (eff_parent, &p_inode)
                                    && pi.mode & S_IFMT == S_IFLNK
                                {
                                    let r = read_symlink_in(self, pid, ino, pi);
                                    failed(self, r)? == s_target
                                } else {
                                    false
                                };
                                if !same {
                                    writer.write_record(&Record::Symlink {
                                        ino,
                                        target: s_target,
                                    })?;
                                }
                                cur.phase = if emit_xattr {
                                    SendPhase::XattrDiff {
                                        ino,
                                        set_phase: false,
                                        after_name: None,
                                        next_scan,
                                    }
                                } else {
                                    next_data_phase(next_scan)
                                };
                            }
                            S_IFREG => {
                                cur.phase = SendPhase::FileData {
                                    ino,
                                    next_fb: 0,
                                    cur_size: p_inode.map_or(0, |i| i.size),
                                    inline_checked: false,
                                    emit_xattr,
                                    next_scan,
                                };
                            }
                            _ => {
                                cur.phase = if emit_xattr {
                                    SendPhase::XattrDiff {
                                        ino,
                                        set_phase: false,
                                        after_name: None,
                                        next_scan,
                                    }
                                } else {
                                    next_data_phase(next_scan)
                                };
                            }
                        }
                    } else if emit_xattr {
                        cur.phase = SendPhase::XattrDiff {
                            ino,
                            set_phase: false,
                            after_name: None,
                            next_scan,
                        };
                    } else {
                        cur.phase = next_data_phase(next_scan);
                    }
                }
                SendPhase::FileData {
                    ino,
                    mut next_fb,
                    mut cur_size,
                    mut inline_checked,
                    emit_xattr,
                    next_scan,
                } => {
                    let (eff_parent, p_inode, s_inode) =
                        inode_diff_context(&self.store, parent, snapshot, ino)?;
                    let done = step_file_data_diff(
                        self,
                        eff_parent,
                        snapshot,
                        ino,
                        p_inode.as_ref(),
                        &s_inode,
                        &mut next_fb,
                        &mut cur_size,
                        &mut inline_checked,
                        budget,
                        writer,
                    )
                    .inspect_err(|_| self.send_failed_at = Some((snapshot, ino)))?;
                    if !done {
                        cur.phase = SendPhase::FileData {
                            ino,
                            next_fb,
                            cur_size,
                            inline_checked,
                            emit_xattr,
                            next_scan,
                        };
                        return Ok(false);
                    }
                    cur.phase = if emit_xattr {
                        SendPhase::XattrDiff {
                            ino,
                            set_phase: false,
                            after_name: None,
                            next_scan,
                        }
                    } else {
                        next_data_phase(next_scan)
                    };
                }
                SendPhase::XattrDiff {
                    ino,
                    mut set_phase,
                    mut after_name,
                    next_scan,
                } => {
                    let (eff_parent, _, s_inode) =
                        inode_diff_context(&self.store, parent, snapshot, ino)?;
                    let done = step_xattr_diff(
                        self,
                        eff_parent,
                        snapshot,
                        ino,
                        &s_inode,
                        &mut set_phase,
                        &mut after_name,
                        budget,
                        writer,
                    )
                    .inspect_err(|_| self.send_failed_at = Some((snapshot, ino)))?;
                    if !done {
                        cur.phase = SendPhase::XattrDiff {
                            ino,
                            set_phase,
                            after_name,
                            next_scan,
                        };
                        return Ok(false);
                    }
                    cur.phase = next_data_phase(next_scan);
                }
                SendPhase::FinalInodes { min_key } => {
                    let mut last_emitted: Option<u64> = None;
                    let mut resume: Option<Key> = None;
                    let mut exhausted = false;
                    walk_diff(&self.store, parent_root, snap_root, min_key, |k, _, _| {
                        if last_emitted == Some(k.objectid) {
                            return Ok(true);
                        }
                        last_emitted = Some(k.objectid);
                        if let Some(s_inode) = get_inode_in(&self.store, snapshot, k.objectid)?
                            && s_inode.nlink > 0
                        {
                            writer.write_inode_final(&inode_record(k.objectid, &s_inode))?;
                            if writer.sink().written >= budget {
                                match k.objectid.checked_add(1) {
                                    Some(n) => resume = Some(Key::new(n, 0, 0)),
                                    None => exhausted = true,
                                }
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    })?;
                    if let Some(nk) = resume
                        && !exhausted
                    {
                        cur.phase = SendPhase::FinalInodes { min_key: nk };
                        return Ok(false);
                    }
                    cur.phase = SendPhase::End;
                }
                SendPhase::End => {
                    writer.finish_in_place()?;
                    cur.phase = SendPhase::Done;
                    return Ok(true);
                }
                SendPhase::Done => {
                    cur.phase = SendPhase::Done;
                    return Ok(true);
                }
                SendPhase::Failed => {
                    cur.phase = SendPhase::Failed;
                    return Err(NxfsError::Invalid);
                }
            }

            if writer.sink().written >= budget {
                return Ok(false);
            }
        }
    }

    /// Release the in-memory subvolume pins held by `cur`.
    ///
    /// Must be called for every cursor returned by [`Self::send_begin`],
    /// whether the send completed or stopped early on error. If a cursor is
    /// dropped without calling `send_end`, its pins stay in memory until the
    /// volume is unmounted.
    pub fn send_end(&mut self, mut cur: SendCursor) {
        if cur.pinned {
            cur.pinned = false;
            self.unpin_subvol(cur.snapshot);
            if let Some(pid) = cur.parent {
                self.unpin_subvol(pid);
            }
        }
    }

    /// Serialize read-only `snapshot` into `sink` as an NXFS v1 send stream.
    ///
    /// When `parent` is `None`, emits a full stream; when `Some(parent_id)`,
    /// emits only the differences from `parent_id` to `snapshot`, skipping
    /// copy-on-write shared subtrees without reading them. Both `snapshot` and
    /// `parent` must be read-only snapshots (never writable, deleting, or
    /// receiving subvolumes). Works on both read-only and read-write mounts.
    pub fn send<W: StreamSink>(
        &mut self,
        snapshot: u64,
        parent: Option<u64>,
        opts: &SendOptions,
        sink: &mut W,
    ) -> Result<()> {
        let mut cur = self.send_begin(snapshot, parent, opts)?;
        let res = loop {
            match self.send_step(&mut cur, sink, usize::MAX) {
                Ok(true) => break Ok(()),
                Ok(false) => continue,
                Err(e) => break Err(e),
            }
        };
        self.send_end(cur);
        res
    }
}

#[allow(clippy::too_many_arguments)]
fn step_dir_index<D: BlockDevice, W: StreamSink>(
    store: &Store<D>,
    parent_root: Option<(u64, TreePtr)>,
    snap_root: (u64, TreePtr),
    emit_links: bool,
    min_key: Key,
    budget: usize,
    writer: &mut StreamWriter<'_, CountingSink<'_, W>>,
) -> Result<Option<Key>> {
    let parent_id = parent_root.map(|(id, _)| id);
    let snap_id = snap_root.0;

    if !emit_links && parent_id.is_none() {
        return Ok(None);
    }

    let mut last_dir: Option<(u64, bool)> = None;
    let mut resume: Option<Key> = None;
    let mut exhausted = false;
    walk_diff(store, parent_root, snap_root, min_key, |k, vp, vs| {
        if k.ty != T_DIR_INDEX {
            return Ok(true);
        }
        let dir = k.objectid;
        let replaced = match last_dir {
            Some((d, r)) if d == dir => r,
            _ => {
                let r = is_replaced_inode(store, parent_id, snap_id, dir)?;
                last_dir = Some((dir, r));
                r
            }
        };
        if replaced {
            return Ok(true);
        }
        let emitted = if emit_links {
            if let Some(vs) = vs {
                let (ino, _, name) = decode_index(vs)?;
                write_link(store, snap_id, dir, ino, name, writer)?;
                true
            } else {
                false
            }
        } else if let Some(vp) = vp {
            let (_, _, name) = decode_index(vp)?;
            writer.write_record(&Record::Unlink { dir_ino: dir, name })?;
            true
        } else {
            false
        };
        if emitted && writer.sink().written >= budget {
            match next_key(k) {
                Some(nk) => resume = Some(nk),
                None => exhausted = true,
            }
            return Ok(false);
        }
        Ok(true)
    })?;
    if exhausted { Ok(None) } else { Ok(resume) }
}

#[allow(clippy::too_many_arguments)]
fn step_replaced_dirs<D: BlockDevice, W: StreamSink>(
    store: &Store<D>,
    parent_root: (u64, TreePtr),
    snap_root: (u64, TreePtr),
    emit_links: bool,
    pos: &mut ReplacedPos,
    budget: usize,
    writer: &mut StreamWriter<'_, CountingSink<'_, W>>,
) -> Result<bool> {
    let pid = parent_root.0;
    let snap_id = snap_root.0;
    let ref_tree = if emit_links { snap_id } else { pid };

    loop {
        match *pos {
            ReplacedPos::Scan { min_key } => {
                let mut found: Option<(u64, bool)> = None;
                walk_diff(store, Some(parent_root), snap_root, min_key, |k, vp, vs| {
                    if k.ty != T_INODE || k.objectid <= ROOT_INO {
                        return Ok(true);
                    }
                    let (Some(vp), Some(vs)) = (vp, vs) else {
                        return Ok(true);
                    };
                    let p_item = InodeItem::decode(vp)?.understood()?;
                    let s_item = InodeItem::decode(vs)?.understood()?;
                    if p_item.nlink == 0 || s_item.nlink == 0 || same_lineage(&p_item, &s_item) {
                        return Ok(true);
                    }
                    let dir_item = if emit_links { &s_item } else { &p_item };
                    found = Some((k.objectid, dir_item.is_dir()));
                    Ok(false)
                })?;
                let Some((ino, is_dir)) = found else {
                    return Ok(true);
                };
                *pos = if is_dir {
                    ReplacedPos::DirIndex {
                        ino,
                        item_key: Key::new(ino, T_DIR_INDEX, 0),
                    }
                } else {
                    ReplacedPos::InodeRef {
                        ino,
                        item_key: Key::new(ino, T_INODE_REF, 0),
                        entry_idx: 0,
                    }
                };
            }
            ReplacedPos::DirIndex { ino, mut item_key } => {
                let hi = Key::new(ino, T_DIR_INDEX + 1, 0);
                while item_key < hi {
                    let Some((k, v)) = store.first_in_shared(ref_tree, &item_key, &hi)? else {
                        break;
                    };
                    let (child_ino, _, name) = decode_index(&v)?;
                    if emit_links {
                        write_link(store, snap_id, ino, child_ino, name, writer)?;
                    } else {
                        writer.write_record(&Record::Unlink { dir_ino: ino, name })?;
                    }
                    item_key = next_key(k).unwrap_or(hi);
                    if writer.sink().written >= budget {
                        if item_key < hi {
                            *pos = ReplacedPos::DirIndex { ino, item_key };
                        } else {
                            *pos = ReplacedPos::InodeRef {
                                ino,
                                item_key: Key::new(ino, T_INODE_REF, 0),
                                entry_idx: 0,
                            };
                        }
                        return Ok(false);
                    }
                }
                *pos = ReplacedPos::InodeRef {
                    ino,
                    item_key: Key::new(ino, T_INODE_REF, 0),
                    entry_idx: 0,
                };
            }
            ReplacedPos::InodeRef {
                ino,
                mut item_key,
                mut entry_idx,
            } => {
                let hi = Key::new(ino, T_INODE_REF + 1, 0);
                while item_key < hi {
                    let Some((k, v)) = store.first_in_shared(ref_tree, &item_key, &hi)? else {
                        break;
                    };
                    let refs = decode_refs(&v)?;
                    for (j, (idx, name)) in refs.into_iter().enumerate().skip(entry_idx) {
                        let emitted = emit_if_identical_link(
                            store, pid, snap_id, emit_links, ino, k.offset, idx, name, writer,
                        )?;
                        if emitted && writer.sink().written >= budget {
                            *pos = ReplacedPos::InodeRef {
                                ino,
                                item_key: k,
                                entry_idx: j + 1,
                            };
                            return Ok(false);
                        }
                    }
                    entry_idx = 0;
                    match next_key(k) {
                        Some(nk) => item_key = nk,
                        None => break,
                    }
                }
                *pos = ReplacedPos::InodeExtref {
                    ino,
                    item_key: Key::new(ino, T_INODE_EXTREF, 0),
                    entry_idx: 0,
                };
            }
            ReplacedPos::InodeExtref {
                ino,
                mut item_key,
                mut entry_idx,
            } => {
                let hi = Key::new(ino, T_INODE_EXTREF + 1, 0);
                while item_key < hi {
                    let Some((k, v)) = store.first_in_shared(ref_tree, &item_key, &hi)? else {
                        break;
                    };
                    let extrefs = decode_extrefs(&v)?;
                    for (j, (parent_dir, idx, name)) in
                        extrefs.into_iter().enumerate().skip(entry_idx)
                    {
                        let emitted = emit_if_identical_link(
                            store, pid, snap_id, emit_links, ino, parent_dir, idx, name, writer,
                        )?;
                        if emitted && writer.sink().written >= budget {
                            *pos = ReplacedPos::InodeExtref {
                                ino,
                                item_key: k,
                                entry_idx: j + 1,
                            };
                            return Ok(false);
                        }
                    }
                    entry_idx = 0;
                    match next_key(k) {
                        Some(nk) => item_key = nk,
                        None => break,
                    }
                }
                match ino.checked_add(1) {
                    Some(next_ino) => {
                        *pos = ReplacedPos::Scan {
                            min_key: Key::new(next_ino, 0, 0),
                        };
                    }
                    None => return Ok(true),
                }
            }
        }
    }
}

/// Write a name of `target_ino`. The inode has to be there, with links: without
/// them the stream has no record of it (as of a deleted file that is still open),
/// and nobody could receive it. So a damaged volume gives an error now, and not a
/// backup that turns out to be useless.
fn write_link<D: BlockDevice, W: StreamSink>(
    store: &Store<D>,
    snap_id: u64,
    dir_ino: u64,
    target_ino: u64,
    name: Vec<u8>,
    writer: &mut StreamWriter<'_, W>,
) -> Result<()> {
    if get_inode_in(store, snap_id, target_ino)?.is_none_or(|i| i.nlink == 0) {
        return Err(NxfsError::Corrupted);
    }
    writer.write_record(&Record::Link {
        dir_ino,
        target_ino,
        name,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_if_identical_link<D: BlockDevice, W: StreamSink>(
    store: &Store<D>,
    pid: u64,
    snap_id: u64,
    emit_links: bool,
    target_ino: u64,
    parent_dir: u64,
    idx: u64,
    name: Vec<u8>,
    writer: &mut StreamWriter<'_, W>,
) -> Result<bool> {
    if is_replaced_inode(store, Some(pid), snap_id, parent_dir)? {
        return Ok(false);
    }
    let key = Key::new(parent_dir, T_DIR_INDEX, idx);
    let p_val = store.get_shared(pid, &key)?;
    let s_val = store.get_shared(snap_id, &key)?;
    if let (Some(pv), Some(sv)) = (p_val, s_val)
        && pv == sv
    {
        if emit_links {
            write_link(store, snap_id, parent_dir, target_ino, name, writer)?;
        } else {
            writer.write_record(&Record::Unlink {
                dir_ino: parent_dir,
                name,
            })?;
        }
        return Ok(true);
    }
    Ok(false)
}
