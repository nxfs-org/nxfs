// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Extended attributes (NAMESPACE.md 4).
//!
//! Layout: FORMAT 7.7 and `format::items::xattr`. Names with the same hash share
//! an item; what does not fit goes into the item at the next hash.

use alloc::vec::Vec;

use zeroize::Zeroize;

use super::super::crypt::TAG_LEN;
use super::*;
use crate::format::items::names::Entry;
use crate::format::items::xattr::{Attribute, Attributes, Runs, Value};
use crate::format::registry::{VALUE_IN_EXTENTS, VALUE_INLINE};

pub const XATTR_CREATE: u32 = 1;
pub const XATTR_REPLACE: u32 = 2;
/// Largest value stored inside the item.
pub const XATTR_INLINE_MAX: usize = 1024;
/// Largest value (NAMESPACE 4, FORMAT 10).
pub const XATTR_VALUE_MAX: usize = 1 << 20;
/// Most data runs one extent-backed value may use.
pub const XATTR_MAX_RUNS: usize = 32;
/// Back-reference offset marking xattr value blocks (bit 63 set: not a
/// file offset). Block j of a run maps to "file block" 2^51 + j.
pub const XATTR_BACKREF: u64 = 1 << 63;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum XValue {
    Inline(Vec<u8>),
    Extent {
        len: u32,
        generation: u64,
        runs: Vec<(u64, u64)>,
    },
    /// Of a later version. It stays as it is, and cannot be read, replaced or
    /// removed: it can have blocks.
    Unknown {
        kind: u8,
        len: u32,
        stored: Vec<u8>,
    },
}

impl XValue {
    /// The blocks that the value has.
    pub fn mappings(&self) -> impl Iterator<Item = Mapping> + '_ {
        let (generation, runs) = match self {
            XValue::Extent {
                generation, runs, ..
            } => (*generation, runs.as_slice()),
            _ => (0, [].as_slice()),
        };
        runs.iter().map(move |&(start, len)| Mapping {
            start,
            len,
            generation,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct XEntry {
    pub name: Vec<u8>,
    pub value: XValue,
}

impl XEntry {
    fn wipe(&mut self) {
        self.name.zeroize();
        if let XValue::Inline(d) = &mut self.value {
            d.zeroize();
        }
    }

    /// Whether the value has all its blocks.
    pub fn is_whole(&self) -> bool {
        let XValue::Extent { len, runs, .. } = &self.value else {
            return true;
        };
        let blocks: u64 = runs.iter().map(|r| r.1).sum();
        blocks == u64::from(*len).div_ceil(BLOCK as u64)
    }

    /// Bytes in the item, or a few more.
    fn room(&self) -> usize {
        let value = match &self.value {
            XValue::Inline(d) => d.len(),
            XValue::Extent { runs, .. } => 9 + 16 * runs.len(),
            XValue::Unknown { stored, .. } => stored.len(),
        };
        8 + self.name.len() + value
    }
}

pub(crate) type XattrHit = (Key, Chain, Vec<XEntry>, usize);

fn encode_xattrs(cont: Chain, v: &[XEntry]) -> Vec<u8> {
    // (At once: a list that grows would leave copies behind.)
    let mut b = Vec::with_capacity(1 + v.iter().map(XEntry::room).sum::<usize>());
    b.push(cont.0);
    let mut buf = Vec::new();
    for e in v {
        buf.clear();
        let (kind, value_len, stored) = match &e.value {
            XValue::Inline(d) => (VALUE_INLINE, d.len() as u32, d),
            XValue::Extent {
                len,
                generation,
                runs,
            } => {
                Runs::append_to(*generation, runs, &mut buf);
                (VALUE_IN_EXTENTS, *len, &buf)
            }
            XValue::Unknown { kind, len, stored } => (*kind, *len, stored),
        };
        let name = &e.name;
        Attribute {
            name,
            kind,
            value_len,
            stored,
        }
        .append_to(&mut b);
    }
    b
}

/// What the entry says about its value.
fn value_of(a: &Attribute) -> Result<XValue> {
    let value = match a.value_alone() {
        Err(crate::format::FormatError::Unsupported { .. }) => {
            return Ok(XValue::Unknown {
                kind: a.kind,
                len: a.value_len,
                stored: try_vec_from_slice(a.stored)?,
            });
        }
        v => v?,
    };
    match value {
        Value::Inline(d) => Ok(XValue::Inline(try_vec_from_slice(d)?)),
        Value::InExtents(r) => {
            // (Too few blocks are right while the file is being deleted.)
            if !(1..=MAX_GENERATION).contains(&r.generation) {
                return Err(NxfsError::Corrupted);
            }
            let mut runs = try_vec_with_capacity(XATTR_MAX_RUNS)?;
            runs.extend(r.iter());
            Ok(XValue::Extent {
                len: a.value_len,
                generation: r.generation,
                runs,
            })
        }
    }
}

/// All entries, also those with a value of an unknown kind.
fn decode_all(b: &[u8]) -> Result<(Chain, Vec<XEntry>)> {
    let item = Attributes::parse(b)?;
    let mut v = Vec::new();
    for a in item.entries.iter() {
        let value = value_of(&a)?;
        let name = try_vec_from_slice(a.name)?;
        try_push(&mut v, XEntry { name, value })?;
    }
    Ok((Chain(item.flags), v))
}

/// The entries, for whoever has to know all their blocks: `NotSupported` if one
/// of them has a value of an unknown kind.
pub(crate) fn decode_xattrs(b: &[u8]) -> Result<(Chain, Vec<XEntry>)> {
    let (cont, list) = decode_all(b)?;
    let unknown = |e: &XEntry| matches!(e.value, XValue::Unknown { .. });
    if list.iter().any(unknown) {
        return Err(NxfsError::NotSupported);
    }
    Ok((cont, list))
}

/// The item `b` without its first `n` runs of values, counted over the whole
/// item. An attribute that has no run left goes with them.
pub(crate) fn without_runs(b: &[u8], mut n: usize) -> Result<Vec<u8>> {
    let (cont, mut list) = decode_all(b)?;
    list.retain_mut(|e| {
        let XValue::Extent { runs, .. } = &mut e.value else {
            return true;
        };
        let gone = n.min(runs.len());
        n -= gone;
        runs.drain(..gone);
        !runs.is_empty()
    });
    Ok(encode_xattrs(cont, &list))
}

/// The value of `target`, if it is in this item. Out of line so its frame stays
/// off `get_xattr_shared`.
#[inline(never)]
fn scan_xattr_value(b: &[u8], target: &[u8]) -> Result<(Chain, Option<XValue>)> {
    let item = Attributes::parse(b)?;
    let mut entries = item.entries.iter();
    let hit = entries.find(|a| a.name == target);
    Ok((Chain(item.flags), hit.map(|a| value_of(&a)).transpose()?))
}

pub(crate) fn valid_xattr_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.contains(&0) {
        return Err(NxfsError::Invalid);
    }
    if name.len() > MAX_NAME {
        return Err(NxfsError::ArgTooBig);
    }
    Ok(())
}

impl<D: BlockDevice> Volume<D> {
    pub(crate) fn xattr_hash(&self, name: &[u8]) -> Result<u64> {
        self.xattr_hash_in(self.store.selected(), name)
    }

    fn xattr_hash_in(&self, subvol: u64, name: &[u8]) -> Result<u64> {
        let key = self.store.dir_hash_key_for(subvol)?;
        Ok(siphash24_two(&key, b"x:", name) & self.hash_mask)
    }

    /// The value of attribute `name` of inode `ino` in subvolume `tree`.
    pub(crate) fn xattr_value_in(
        &self,
        tree: u64,
        ino: u64,
        name: &[u8],
    ) -> Result<Option<XValue>> {
        let h = self.xattr_hash_in(tree, name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(ino, T_XATTR, h.checked_add(j).ok_or(NxfsError::Corrupted)?);
            let item = self.store.get_with_shared(tree, &k, |v| {
                v.map(|b| scan_xattr_value(b, name)).transpose()
            })?;
            match item {
                Some((_, Some(value))) => return Ok(Some(value)),
                Some((cont, None)) if cont.goes_on() => {}
                _ => return Ok(None),
            }
        }
        Err(NxfsError::Corrupted)
    }

    pub(crate) fn locate_xattr_item(&self, ino: u64, name: &[u8]) -> Result<Option<XattrHit>> {
        self.locate_xattr_item_with_gap(ino, name, &mut None)
    }

    pub(crate) fn locate_xattr_item_with_gap(
        &self,
        ino: u64,
        name: &[u8],
        gap: &mut Option<Key>,
    ) -> Result<Option<XattrHit>> {
        let h = self.xattr_hash(name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(ino, T_XATTR, h.checked_add(j).ok_or(NxfsError::Corrupted)?);
            let found = self
                .store
                .get_with_shared(SV, &k, |v| v.map(decode_all).transpose())?;
            let Some((cont, mut list)) = found else {
                *gap = Some(k);
                return Ok(None);
            };
            if let Some(pos) = list.iter().position(|e| e.name == name) {
                return Ok(Some((k, cont, list, pos)));
            }
            self.forget_xattrs(&mut list);
            if !cont.goes_on() {
                return Ok(None);
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// Insert an entry on its hash chain (first item with room).
    pub(crate) fn xattr_insert_after(
        &mut self,
        ino: u64,
        mut e: XEntry,
        gap: Option<Key>,
    ) -> Result<()> {
        let r = self.xattr_insert_in(ino, &e, gap);
        self.forget_xattrs(core::slice::from_mut(&mut e));
        r
    }

    /// Overwrite decoded entries, if they are of an encrypted subvolume.
    fn forget_xattrs(&self, list: &mut [XEntry]) {
        if self.selected_is_encrypted() {
            list.iter_mut().for_each(XEntry::wipe);
        }
    }

    /// Write an item; `false` if the entries do not fit.
    fn put_xattrs(&mut self, k: Key, cont: Chain, list: &[XEntry]) -> Result<bool> {
        let mut item = encode_xattrs(cont, list);
        let fits = item.len() <= crate::engine::node::MAX_ITEM;
        let r = match fits {
            true => self.store.insert(SV, k, &item),
            false => Ok(()),
        };
        self.wipe_secret(&mut item);
        r.map(|()| fits)
    }

    /// Write an item with nothing but entries that were in it before: they fit, or
    /// something is wrong and the call must not go on.
    fn put_rest(&mut self, k: Key, cont: Chain, list: &[XEntry]) -> Result<()> {
        match self.put_xattrs(k, cont, list)? {
            true => Ok(()),
            false => Err(NxfsError::Corrupted),
        }
    }

    fn xattr_insert_in(&mut self, ino: u64, e: &XEntry, gap: Option<Key>) -> Result<()> {
        if let Some(k) = gap
            && self.put_xattrs(k, Chain::default(), core::slice::from_ref(e))?
        {
            return Ok(());
        }
        let h = self.xattr_hash(&e.name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(ino, T_XATTR, h.checked_add(j).ok_or(NxfsError::NoSpace)?);
            let (cont, mut list) = self
                .store
                .get_with_shared(SV, &k, |v| v.map(decode_all).transpose())?
                .unwrap_or_default();
            list.push(e.clone());
            let mut done = self.put_xattrs(k, cont, &list);
            if done == Ok(false) && !cont.goes_on() {
                let others = &list[..list.len() - 1];
                done = self.put_rest(k, cont.going_on(), others).map(|()| false);
            }
            self.forget_xattrs(&mut list);
            if done? {
                return Ok(());
            }
        }
        Err(NxfsError::NoSpace)
    }

    /// All items that an insertion of `name` can come to can be decoded: a search
    /// ends sooner, where an item lost its flag.
    fn can_read_chain(&self, ino: u64, name: &[u8]) -> Result<()> {
        let h = self.xattr_hash(name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(ino, T_XATTR, h.checked_add(j).ok_or(NxfsError::NoSpace)?);
            let item = self
                .store
                .get_with_shared(SV, &k, |v| v.map(decode_all).transpose())?;
            let Some((_, mut list)) = item else {
                return Ok(());
            };
            self.forget_xattrs(&mut list);
        }
        Err(NxfsError::NoSpace)
    }

    /// Put an entry of item `k` that no search finds into its chain. `Some(false)`: a
    /// search finds another one with this name, and this one is removed. `None`: it is
    /// found by now, because the chain before it was closed again.
    pub(crate) fn rechain_xattr(&mut self, k: Key, name: &[u8]) -> Result<Option<bool>> {
        // (Before anything is changed: something in the chain can be damaged.)
        let mut other = self.locate_xattr_item(k.objectid, name)?;
        if let Some((_, _, list, _)) = &mut other {
            self.forget_xattrs(list);
        }
        let item = self
            .store
            .get_with_shared(SV, &k, |v| v.map(decode_all).transpose())?;
        let (cont, mut list) = item.ok_or(NxfsError::Corrupted)?;
        let at = list.iter().rposition(|e| e.name == name);
        if let Some((found, _, _, pos)) = &other
            && *found == k
            && Some(*pos) == at
        {
            self.forget_xattrs(&mut list);
            return Ok(None);
        }
        if other.is_none() {
            self.can_read_chain(k.objectid, name)?;
        }
        let mut e = list.remove(at.ok_or(NxfsError::Corrupted)?);
        let r = match list.is_empty() && !cont.goes_on() {
            true => self.store.delete(SV, &k).map(|_| ()),
            false => self.put_rest(k, cont, &list),
        };
        self.forget_xattrs(&mut list);
        let r = r.and_then(|()| match other.is_some() {
            true => Ok(Some(false)),
            false => self
                .xattr_insert_in(k.objectid, &e, None)
                .map(|()| Some(true)),
        });
        self.forget_xattrs(core::slice::from_mut(&mut e));
        r
    }

    /// Remove an entry from the item at `k`; returns it, for its blocks (what
    /// was in the item itself is wiped, if it is of an encrypted subvolume).
    pub(crate) fn xattr_remove_at(
        &mut self,
        k: Key,
        cont: Chain,
        mut list: Vec<XEntry>,
        pos: usize,
    ) -> Result<XEntry> {
        let known = |e: &XEntry| !matches!(e.value, XValue::Unknown { .. });
        if !list.get(pos).is_some_and(known) {
            return Err(NxfsError::NotSupported);
        }
        let mut e = list.remove(pos);
        self.forget_xattrs(core::slice::from_mut(&mut e));
        let r = if list.is_empty() && !cont.goes_on() {
            self.store.delete_existing(SV, &k)
        } else {
            self.put_rest(k, cont, &list)
        };
        self.forget_xattrs(&mut list);
        r.map(|()| e)
    }

    /// Store a value: inline, or in newly allocated checksummed blocks.
    pub(crate) fn xattr_write_value(&mut self, ino: u64, value: &[u8]) -> Result<XValue> {
        if value.len() <= XATTR_INLINE_MAX {
            return Ok(XValue::Inline(value.to_vec()));
        }
        if self.selected_is_encrypted() {
            return self.xattr_write_value_enc(ino, value);
        }
        let blocks = (value.len() as u64).div_ceil(BLOCK as u64);
        let mut runs = Vec::new();
        let mut done = 0u64;
        while done < blocks {
            if runs.len() == XATTR_MAX_RUNS {
                return Err(NxfsError::NoSpace); // too fragmented for one value
            }
            let backref = BackRef::Data {
                subvol: self.store.selected(),
                ino,
                offset: XATTR_BACKREF,
            };
            let (s, n) = self.store.alloc_data(blocks - done, None, backref)?;
            let mut crcs = Vec::with_capacity(n as usize);
            for j in 0..n {
                let off = ((done + j) * BLOCK as u64) as usize;
                let end = (off + BLOCK).min(value.len());
                io(&mut self.io_block).fill(0);
                io(&mut self.io_block)[..end - off].copy_from_slice(&value[off..end]);
                self.store.write_data(s + j, io(&mut self.io_block))?;
                crcs.push(crc32c(io(&mut self.io_block).as_ref()));
            }
            self.csum_insert(s, &crcs)?;
            runs.push((s, n));
            done += n;
        }
        Ok(XValue::Extent {
            len: value.len() as u32,
            generation: self.store.txn_gen(),
            runs,
        })
    }

    /// Encrypted counterpart of `xattr_write_value`: encrypts each block with
    /// `tgen`, writes `CRC32C(ciphertext)` to `CSUM_TREE` and tags to the
    /// root's tag tree.
    #[inline(never)]
    fn xattr_write_value_enc(&mut self, ino: u64, value: &[u8]) -> Result<XValue> {
        let root = self.store.selected();
        let tgen = self.store.txn_gen();
        let blocks = (value.len() as u64).div_ceil(BLOCK as u64);
        let mut runs = Vec::new();
        let mut done = 0u64;
        while done < blocks {
            if runs.len() == XATTR_MAX_RUNS {
                return Err(NxfsError::NoSpace);
            }
            let backref = self.store.data_backref(ino, XATTR_BACKREF);
            let (s, n) = self.store.alloc_data(blocks - done, None, backref)?;
            let mut crcs = Vec::with_capacity(n as usize);
            let mut tags: Vec<[u8; TAG_LEN]> = Vec::with_capacity(n as usize);
            for j in 0..n {
                let off = ((done + j) * BLOCK as u64) as usize;
                let end = (off + BLOCK).min(value.len());
                let blk = io(&mut self.io_block);
                blk.fill(0);
                blk[..end - off].copy_from_slice(&value[off..end]);
                let tag = self.store.seal_data_block_for(root, s + j, tgen, blk)?;
                let crc = crc32c(blk.as_ref());
                self.store.write_data(s + j, blk)?;
                crcs.push(crc);
                tags.push(tag);
            }
            self.csum_insert(s, &crcs)?;
            self.store.tag_insert(root, s, &tags)?;
            runs.push((s, n));
            done += n;
        }
        Ok(XValue::Extent {
            len: value.len() as u32,
            generation: tgen,
            runs,
        })
    }

    pub(crate) fn xattr_read_value(&self, v: &XValue) -> Result<Vec<u8>> {
        match v {
            XValue::Inline(d) => try_vec_from_slice(d),
            XValue::Extent {
                len,
                generation,
                runs,
            } => {
                let len = *len as usize;
                if runs.iter().map(|r| r.1).sum::<u64>() != len.div_ceil(BLOCK) as u64 {
                    return Err(NxfsError::Corrupted);
                }
                if self.selected_is_encrypted() {
                    self.xattr_read_extent_enc(len, *generation, runs)
                } else {
                    self.xattr_read_extent(len, runs)
                }
            }
            XValue::Unknown { .. } => Err(NxfsError::NotSupported),
        }
    }

    #[inline(never)]
    fn xattr_read_extent_enc(
        &self,
        len: usize,
        write_gen: u64,
        runs: &[(u64, u64)],
    ) -> Result<Vec<u8>> {
        let mut blk = self.try_take_io()?;
        let res = (|| -> Result<Vec<u8>> {
            let mut out = try_vec_with_capacity(len)?;
            for &(s, n) in runs {
                if let Err(e) = self.store.run_end(s, n) {
                    out.as_mut_slice().zeroize();
                    return Err(e);
                }
                for b in s..s + n {
                    if let Err(e) = self.read_enc_block_into(b, write_gen, &mut blk) {
                        out.as_mut_slice().zeroize();
                        return Err(e);
                    }
                    let take = (len - out.len()).min(BLOCK);
                    out.extend_from_slice(&blk[..take]);
                }
            }
            if out.len() != len {
                out.as_mut_slice().zeroize();
                return Err(NxfsError::Corrupted);
            }
            Ok(out)
        })();
        blk.as_mut_slice().zeroize();
        self.put_io(blk);
        res
    }

    #[inline(never)]
    fn xattr_read_extent(&self, len: usize, runs: &[(u64, u64)]) -> Result<Vec<u8>> {
        let mut blk = self.try_take_io()?;
        let res = (|| -> Result<Vec<u8>> {
            let mut out = try_vec_with_capacity(len)?;
            for &(s, n) in runs {
                self.store.run_end(s, n)?;
                for b in s..s + n {
                    let c = self.csum_get(b)?.ok_or(NxfsError::Corrupted)?;
                    self.store.read_verified_into(b, c, &mut blk)?;
                    let take = (len - out.len()).min(BLOCK);
                    out.extend_from_slice(&blk[..take]);
                }
            }
            if out.len() != len {
                return Err(NxfsError::Corrupted);
            }
            Ok(out)
        })();
        self.put_io(blk);
        res
    }

    #[inline(never)]
    fn checked_xattr_count(&self, r: InodeRef) -> Result<u64> {
        Ok(self.checked(r)?.xattr_count)
    }

    #[inline(never)]
    fn find_xattr_value(&self, ino: u64, name: &[u8]) -> Result<Option<XValue>> {
        let h = self.xattr_hash(name)?;
        for j in 0..MAX_HASH_CHAIN {
            let k = Key::new(ino, T_XATTR, h.checked_add(j).ok_or(NxfsError::Corrupted)?);
            let step = self.store.get_with_shared(SV, &k, |v| match v {
                Some(v) => scan_xattr_value(v, name).map(Some),
                None => Ok(None),
            })?;
            let Some((cont, hit)) = step else {
                return Ok(None);
            };
            if hit.is_some() {
                return Ok(hit);
            }
            if !cont.goes_on() {
                return Ok(None);
            }
        }
        Err(NxfsError::Corrupted)
    }

    pub(crate) fn xattr_free_value(&mut self, v: &XValue) -> Result<()> {
        match v {
            XValue::Inline(_) => Ok(()),
            XValue::Extent { .. } => {
                for m in v.mappings() {
                    self.unmap_all(&m)?;
                }
                Ok(())
            }
            XValue::Unknown { .. } => Err(NxfsError::NotSupported),
        }
    }

    /// Value of an extended attribute (`NoData` if absent).
    pub fn get_xattr(&mut self, r: InodeRef, name: &[u8]) -> Result<Vec<u8>> {
        self.get_xattr_shared(r, name)
    }

    /// `get_xattr` through `&self` (shared readers).
    pub fn get_xattr_shared(&self, r: InodeRef, name: &[u8]) -> Result<Vec<u8>> {
        let count = self.checked_xattr_count(r)?;
        valid_xattr_name(name)?;
        // No xattrs: skip the tree lookup (the FUSE frontend asks every
        // new entry's directory for its default ACL).
        if count == 0 {
            return Err(NxfsError::NoData);
        }
        let val = self
            .find_xattr_value(r.ino, name)?
            .ok_or(NxfsError::NoData)?;
        match val {
            XValue::Inline(d) => Ok(d),
            val => self.xattr_read_value(&val),
        }
    }

    /// Names of all extended attributes of the inode.
    pub fn list_xattr(&mut self, r: InodeRef) -> Result<Vec<Vec<u8>>> {
        self.list_xattr_shared(r)
    }

    /// `list_xattr` through `&self` (shared readers).
    pub fn list_xattr_shared(&self, r: InodeRef) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        let mut kept = Ok(());
        self.list_xattr_visit_shared(r, |name| {
            kept = try_vec_from_slice(name).and_then(|n| try_push(&mut out, n));
            kept.is_ok()
        })?;
        kept.map(|()| out)
    }

    /// Visit the names one by one, until `visit` returns false: a file can
    /// have more of them than the caller wants in memory.
    pub fn list_xattr_visit_shared(
        &self,
        r: InodeRef,
        mut visit: impl FnMut(&[u8]) -> bool,
    ) -> Result<()> {
        let inode = self.checked(r)?;
        if inode.xattr_count == 0 {
            return Ok(());
        }
        self.store.range_visit_shared(
            SV,
            Key::new(r.ino, T_XATTR, 0),
            Key::new(r.ino, T_XATTR + 1, 0),
            usize::MAX,
            |_, v| {
                let mut entries = Attributes::parse(v)?.entries.iter();
                Ok(entries.all(|a| visit(a.name)))
            },
        )
    }

    /// Set an extended attribute. `XATTR_CREATE` fails with `Exist` if it
    /// exists, `XATTR_REPLACE` with `NoData` if it does not. A replaced
    /// value's blocks are freed in the same transaction. On a full volume a value in
    /// the item can still be replaced by one that is not longer.
    pub fn set_xattr(&mut self, r: InodeRef, name: &[u8], value: &[u8], flags: u32) -> Result<()> {
        valid_xattr_name(name)?;
        if value.len() > XATTR_VALUE_MAX {
            return Err(NxfsError::ArgTooBig);
        }
        if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 || flags == XATTR_CREATE | XATTR_REPLACE {
            return Err(NxfsError::Invalid);
        }
        let cost = Cost::attribute(value.len());
        self.in_place(Class::Adding, cost, Cost::items(2, 0), |v| {
            let mut i = v.checked(r)?;
            let mut gap = None;
            let existing = v.locate_xattr_item_with_gap(r.ino, name, &mut gap)?;
            match (&existing, flags) {
                (Some(_), XATTR_CREATE) => return Err(NxfsError::Exist),
                (None, XATTR_REPLACE) => return Err(NxfsError::NoData),
                _ => {}
            }
            if v.store.class() == Class::Freeing {
                let hit = existing.ok_or(NxfsError::NoSpace)?;
                v.xattr_change_at(r.ino, hit, value)?;
                i.ctime = v.now;
                return v.put_inode(r.ino, &mut i);
            }
            let value = v.xattr_write_value(r.ino, value)?;
            if let Some((k, cont, list, pos)) = existing {
                let old = v.xattr_remove_at(k, cont, list, pos)?;
                v.xattr_free_value(&old.value)?;
            } else {
                i.xattr_count = i.xattr_count.checked_add(1).ok_or(NxfsError::NoSpace)?;
            }
            v.xattr_insert_after(
                r.ino,
                XEntry {
                    name: name.to_vec(),
                    value,
                },
                gap,
            )?;
            i.ctime = v.now;
            v.put_inode(r.ino, &mut i)
        })
    }

    /// Put `value` in the place of a value in the item that is not shorter, with the
    /// last blocks if need be. `NoSpace` for everything else.
    #[inline(never)]
    fn xattr_change_at(&mut self, ino: u64, hit: XattrHit, value: &[u8]) -> Result<()> {
        let (k, cont, mut list, pos) = hit;
        let fits = matches!(&list[pos].value, XValue::Inline(old) if value.len() <= old.len());
        let r = match fits {
            false => Ok(false),
            true => self.may_change_with_last(&[k, inode_key(ino)], &Cost::items(2, 0)),
        };
        let r = match r {
            Ok(true) => {
                let new = XValue::Inline(value.to_vec());
                let mut old = core::mem::replace(&mut list[pos].value, new);
                if let XValue::Inline(old) = &mut old {
                    self.wipe_secret(old);
                }
                self.put_rest(k, cont, &list)
            }
            r => r.and(Err(NxfsError::NoSpace)),
        };
        self.forget_xattrs(&mut list);
        r
    }

    /// Remove an extended attribute (`NoData` if absent). A deletion: one that has
    /// its value in the item may use the last blocks.
    pub fn remove_xattr(&mut self, r: InodeRef, name: &[u8]) -> Result<()> {
        valid_xattr_name(name)?;
        // (So that room is made for a long value as well.)
        let value = self.xattr_cost(r.ino, name)?.unwrap_or(Cost::NONE);
        self.txn(Class::Freeing, Cost::items(2, 0) + value, |v| {
            let mut i = v.checked(r)?;
            let Some((k, cont, mut list, pos)) = v.locate_xattr_item(r.ino, name)? else {
                return Err(NxfsError::NoData);
            };
            let cost = Cost::items(2, 0) + Cost::old_value(&list[pos].value);
            let room = match list[pos].value {
                XValue::Inline(_) => v.may_free(&[k, inode_key(r.ino)], &cost),
                _ => Ok(v.store.may(v.store.class().min(Class::Giving), &cost)),
            };
            if !matches!(room, Ok(true)) {
                v.forget_xattrs(&mut list);
                return Err(room.err().unwrap_or(NxfsError::NoSpace));
            }
            v.remove_found_xattr(&mut i, (k, cont, list, pos))?;
            v.put_inode(r.ino, &mut i)
        })
    }

    /// Remove an attribute in the running transaction; the caller stores the
    /// inode. Returns whether there was one.
    fn remove_xattr_in(&mut self, ino: u64, i: &mut InodeItem, name: &[u8]) -> Result<bool> {
        let Some((k, cont, list, pos)) = self.locate_xattr_item(ino, name)? else {
            return Ok(false);
        };
        self.remove_found_xattr(i, (k, cont, list, pos))?;
        Ok(true)
    }

    /// Remove the attribute that `locate_xattr_item` found in this transaction.
    fn remove_found_xattr(&mut self, i: &mut InodeItem, hit: XattrHit) -> Result<()> {
        let (k, cont, list, pos) = hit;
        let old = self.xattr_remove_at(k, cont, list, pos)?;
        self.xattr_free_value(&old.value)?;
        i.xattr_count = i.xattr_count.checked_sub(1).ok_or(NxfsError::Corrupted)?;
        i.ctime = self.now;
        Ok(())
    }

    /// What `strip_in` changes in inode `ino`, beside its item.
    pub(super) fn strip_cost(&self, ino: u64) -> Result<Cost> {
        if !self.strip.capability || !matches!(self.inode(ino), Ok(i) if i.xattr_count != 0) {
            return Ok(Cost::NONE);
        }
        let old = self.xattr_cost(ino, b"security.capability")?;
        Ok(old.map_or(Cost::NONE, |old| Cost::items(1, 0) + old))
    }

    /// Whether there is room in a call of class `Freeing` for a change of inode `ino`
    /// with what `strip_in` does; `cost`: both. A long value goes only like other work
    /// that gives space back.
    pub(super) fn may_strip(&mut self, ino: u64, cost: &Cost) -> Result<bool> {
        if *cost == Cost::INODE {
            return self.may_change_with_last(&[inode_key(ino)], cost);
        }
        let hit = self.locate_xattr_item(ino, b"security.capability")?;
        let Some((k, _, mut list, pos)) = hit else {
            return self.may_change_with_last(&[inode_key(ino)], cost);
        };
        let inline = matches!(list[pos].value, XValue::Inline(_));
        self.forget_xattrs(&mut list);
        match inline {
            true => self.may_change_with_last(&[k, inode_key(ino)], cost),
            false => Ok(self.store.may(Class::Giving, cost)),
        }
    }

    /// What goes with the value of an attribute, if there is one.
    fn xattr_cost(&self, ino: u64, name: &[u8]) -> Result<Option<Cost>> {
        let Some(mut value) = self.find_xattr_value(ino, name)? else {
            return Ok(None);
        };
        if let XValue::Inline(v) = &mut value {
            self.wipe_secret(v);
        }
        Ok(Some(Cost::old_value(&value)))
    }

    /// The part of a change that `with_strip` asks for, in its transaction;
    /// the caller stores the inode.
    #[inline(never)]
    pub(crate) fn strip_in(&mut self, ino: u64, i: &mut InodeItem) -> Result<()> {
        if i.mode & self.strip.mode != 0 {
            i.mode &= !self.strip.mode;
            i.ctime = self.now;
        }
        if self.strip.capability && i.xattr_count != 0 {
            self.remove_xattr_in(ino, i, b"security.capability")?;
        }
        Ok(())
    }
}
