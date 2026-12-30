// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Receive-side stream validator and applier (`docs/v1/STREAM.md`).
//!
//! Creates a new subvolume flagged [`SUBVOL_RECEIVING`], applies validated
//! stream records in bounded copy-on-write batches, keeps a mark on every inode
//! without a name until its first `LINK`, and atomically
//! finalizes on `END` (clearing `SUBVOL_RECEIVING`, setting `SUBVOL_READ_ONLY`,
//! and recording `T_RECEIVED`).

use zeroize::Zeroize;

use super::ReceiveOptions;
use super::stream::{
    FLAG_FINAL, HeaderRecord, InodeRecord, MAX_DATA_LEN, Record, StreamReader, StreamSource,
    SubvolRecord,
};
use crate::engine::format::{
    BLOCK, Key, MAX_EXTENT_BLOCKS, ROOT_INO, ROOT_TREE, ReceivedItem, Result, T_EXTENT_DATA,
    T_INODE, T_INODE_REF, T_RECEIVED, T_SUBVOL,
};
use crate::engine::fs::{
    Class, Cost, FIRST_INDEX, FileExtent, InodeItem, MAX_INLINE, MAX_SYMLINK, S_IFDIR, S_IFLNK,
    S_IFMT, S_IFREG, SUBVOL_BASIC, SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SUBVOL_READ_ONLY,
    SUBVOL_RECEIVING, SUBVOL_UNKNOWN, SUBVOL_WORK, SV, SubvolItem, Volume, WayUp, XATTR_VALUE_MAX,
    XEntry, file_type, io, valid_name, valid_xattr_name,
};
use crate::engine::store::BackRef;
use crate::error::NxfsError;
use crate::format::registry::FIRST_LOCAL_BIT;
use crate::storage::{BlockDevice, crc32c};

/// Dirty-node threshold for periodic batch commits during a receive.
const RECEIVE_BATCH_NODES: usize = 256;

#[cfg(test)]
std::thread_local! {
    /// Calls of `receive_step`: what one does cannot be split over commits.
    pub(crate) static TEST_RECEIVE_STEPS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// If not 0: the commit with this number finds no space and loses its batch.
    pub(crate) static TEST_LOST_COMMIT: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
}

struct ReceiveState {
    dst_id: u64,
    max_ino: u64,
}

impl<D: BlockDevice> Volume<D> {
    /// Receive a send stream (docs/v1/STREAM.md) from `source` into a new read-only
    /// subvolume, returning its subvolume id.
    ///
    /// Any incomplete `SUBVOL_RECEIVING` subvolume left by an earlier crash or
    /// failed receive is removed first. For an incremental stream, the base
    /// snapshot is located by matching `(parent_uuid, parent_generation)`
    /// against either a subvolume's `T_RECEIVED` identity or its own
    /// `(uuid, parent_generation)`. On error, the destination remains
    /// consistent: any partial subvolume stays flagged `SUBVOL_RECEIVING`
    /// (invisible to `list_subvols` and reported by `fsck` as an incomplete
    /// receive, not corruption).
    pub fn receive<R: StreamSource>(
        &mut self,
        source: &mut R,
        opts: &ReceiveOptions,
    ) -> Result<u64> {
        self.receive_from(&mut StreamReader::new(source), opts)
    }

    /// `receive` with a reader of the caller, who can ask it afterwards what the stream
    /// had that this version does not know. Nothing was read from it yet.
    pub fn receive_from<R: StreamSource>(
        &mut self,
        reader: &mut StreamReader<'_, R>,
        opts: &ReceiveOptions,
    ) -> Result<u64> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        if self.store.needs_remount() {
            return Err(NxfsError::Io);
        }
        // (Whatever is refused here leaves the volume as it is.)
        let hdr = match reader.next_record()? {
            Some(Record::Header(h)) => h,
            _ => return Err(NxfsError::Corrupted),
        };
        let sv_rec = match reader.next_record()? {
            Some(Record::Subvol(s)) => s,
            _ => return Err(NxfsError::Corrupted),
        };

        let name = match &opts.name {
            Some(n) => n.as_slice(),
            None => sv_rec.name.as_slice(),
        };
        valid_name(name)?;
        if self.list_subvols()?.iter().any(|s| s.name == name) {
            return Err(NxfsError::Exist);
        }

        let base_id = if hdr.is_incremental() {
            let Some(id) = self.find_receive_base(&hdr, opts.basic)? else {
                return Err(NxfsError::NotFound);
            };
            Some(id)
        } else {
            None
        };
        let basic = match base_id {
            Some(base) => self.subvol_item(base)?.flags & SUBVOL_BASIC != 0,
            None => opts.basic,
        };
        if opts.basic && !basic {
            return Err(NxfsError::Invalid);
        }
        let used = self.store.committed.incompat;
        if basic && (0..FIRST_LOCAL_BIT).any(|b| used.has(b)) {
            return Err(NxfsError::BasicSubvolume);
        }
        self.sync()?;
        self.receive_lost = false;

        // Clean up any partial subvolumes left by an earlier interrupted receive.
        self.cleanup_receiving_subvols()?;

        let (dst_id, dst_last_snap, max_ino) =
            self.start_receiving_subvol(base_id, &sv_rec, name, basic)?;

        let orig_sv = self.store.selected();
        let orig_ro = self.sv_read_only;
        let orig_last_snap = self.sv_last_snapshot;
        let orig_basic = self.sv_basic;
        let orig_durability = self.durability;

        self.store.select_subvol(dst_id)?;
        self.sv_read_only = false;
        self.sv_last_snapshot = dst_last_snap;
        self.sv_basic = basic;

        // If an incremental base carried un-reclaimed orphans or truncate
        // tails (e.g., under reclaim_on_request), finish them on dst_id before
        // applying stream records so dst_id starts clean.
        let res = if base_id.is_some() {
            let mut short = false;
            let r = self.reclaim_selected(u64::MAX, false, &mut short);
            r.and_then(|_| {
                if short {
                    return Err(NxfsError::NoSpace);
                }
                self.apply_receive_stream(reader, &hdr, dst_id, max_ino, sv_rec.next_ino)
            })
        } else {
            self.apply_receive_stream(reader, &hdr, dst_id, max_ino, sv_rec.next_ino)
        };

        if self.store.in_txn() {
            self.store.abort();
        }
        let _ = self.store.select_subvol(orig_sv);
        // Re-read the original subvolume item because an incremental receive
        // whose base is `orig_sv` updated its `last_snapshot` generation.
        if let Ok(sv) = self.subvol_item(orig_sv) {
            self.sv_read_only = sv.flags & SUBVOL_READ_ONLY != 0;
            self.sv_last_snapshot = sv.last_snapshot;
        } else {
            self.sv_read_only = orig_ro;
            self.sv_last_snapshot = orig_last_snap;
        }
        self.sv_basic = orig_basic;
        self.durability = orig_durability;

        res.map(|()| dst_id)
    }

    /// The parent that the header names. If there are several copies of it: the first one,
    /// or the first basic one if that is wanted.
    fn find_receive_base(&mut self, hdr: &HeaderRecord, basic: bool) -> Result<Option<u64>> {
        let (uuid, generation) = (hdr.parent_uuid, hdr.parent_generation);
        let mut first = None;
        for (id, flags) in self.sound_subvols()? {
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 || flags & SUBVOL_READ_ONLY == 0 {
                continue;
            }
            let raw = self
                .store
                .get(ROOT_TREE, &Key::new(id, T_RECEIVED, 0))?
                .unwrap_or_default();
            // (An item that says nothing: then this is not the parent.)
            let copy = ReceivedItem::decode(&raw)
                .is_ok_and(|rec| rec.uuid == uuid && rec.generation == generation);
            let sv = self.subvol_item(id)?;
            if copy || sv.uuid == uuid && sv.parent_generation == generation {
                // (Nothing of what counts as encrypted, ENCRYPTION 12, was ever sent.)
                if sv.flags & SUBVOL_F_ENCRYPTED != 0 || self.has_key_items(id)? {
                    continue;
                }
                if !basic || flags & SUBVOL_BASIC != 0 {
                    return Ok(Some(id));
                }
                first = first.or(Some(id));
            }
        }
        Ok(first)
    }

    fn start_receiving_subvol(
        &mut self,
        base_id: Option<u64>,
        sv_rec: &SubvolRecord,
        name: &[u8],
        basic: bool,
    ) -> Result<(u64, u64, u64)> {
        self.admin_txn(Class::Adding, Cost::SUBVOL + Cost::SNAPSHOT, |v| {
            let dst = v.store.next_subvol_id()?;
            if v.store
                .get(ROOT_TREE, &Key::new(dst, T_SUBVOL, 0))?
                .is_some()
            {
                return Err(NxfsError::Corrupted);
            }
            let tgen = v.store.txn_gen();
            let uuid = v.new_subvol_uuid(dst);

            let flags = if basic { SUBVOL_BASIC } else { 0 };
            // The item of the parent, with what a later version has put into it.
            let mut origin = None;
            let (root, parent, last_snapshot, next_ino, dir_hash_key, work, pending_ino) =
                if let Some(base) = base_id {
                    let mut base_item = v.subvol_item(base)?;
                    // The target may descend from an older snapshot than the
                    // parent (§6 lineage), so its counter can be behind the
                    // base's. Keep the larger: the stream deletes the base's
                    // inodes the target lacks, and new local inodes never reuse
                    // a number the base had.
                    let next_ino = sv_rec.next_ino.max(base_item.next_ino);
                    let root = v.store.clone_subvol(base, dst)?;
                    base_item.last_snapshot = tgen;
                    let cur = v
                        .store
                        .get(ROOT_TREE, &Key::new(base, T_SUBVOL, 0))?
                        .ok_or(NxfsError::Corrupted)?;
                    let enc = base_item.encode_over(&cur)?;
                    v.store
                        .insert(ROOT_TREE, Key::new(base, T_SUBVOL, 0), &enc)?;
                    origin = Some(enc);
                    let work = base_item.flags & (SUBVOL_WORK | SUBVOL_UNKNOWN);
                    (
                        root,
                        base,
                        tgen,
                        next_ino,
                        base_item.dir_hash_key,
                        work,
                        base_item.pending_ino,
                    )
                } else {
                    let root = v.store.create_empty_subvol(dst)?;
                    let root_inode = InodeItem::new_dir(tgen, 0o755, sv_rec.created);
                    v.store
                        .insert(dst, Key::new(ROOT_INO, T_INODE, 0), &root_inode.encode())?;
                    (root, 0, 0, sv_rec.next_ino, v.new_dir_hash_key()?, 0, 0)
                };

            let item = SubvolItem {
                root,
                uuid,
                parent,
                parent_generation: tgen,
                created: sv_rec.created,
                flags: SUBVOL_RECEIVING | work | flags,
                next_ino,
                last_snapshot,
                dir_hash_key,
                pending_ino,
                name: name.to_vec(),
                ..SubvolItem::default()
            };
            let item = match origin {
                Some(origin) => item.encode_with_root(&origin)?,
                None => item.encode(),
            };
            v.store
                .insert(ROOT_TREE, Key::new(dst, T_SUBVOL, 0), &item)?;
            Ok((dst, last_snapshot, next_ino))
        })
    }

    fn apply_receive_stream<R: StreamSource>(
        &mut self,
        reader: &mut StreamReader<'_, R>,
        hdr: &HeaderRecord,
        dst_id: u64,
        max_ino: u64,
        next_ino: u64,
    ) -> Result<()> {
        let mut st = ReceiveState { dst_id, max_ino };

        while let Some((rec, flags)) = reader.next_record_with_flags()? {
            match rec {
                Record::Header(_) | Record::Subvol(_) => return Err(NxfsError::Corrupted),
                Record::Inode(irec) => {
                    self.recv_inode(&st, &irec, flags & FLAG_FINAL != 0)?;
                }
                Record::Unlink { dir_ino, name } => self.recv_unlink(&st, dir_ino, &name)?,
                Record::Link {
                    dir_ino,
                    target_ino,
                    name,
                } => self.recv_link(&mut st, dir_ino, target_ino, &name)?,
                Record::Symlink { ino, target } => self.recv_symlink(&st, ino, &target)?,
                Record::Write { ino, offset, data } => {
                    self.recv_write(&st, ino, offset, &data)?;
                }
                Record::Hole {
                    ino,
                    offset,
                    length,
                } => self.recv_hole(&st, ino, offset, length)?,
                Record::Truncate { ino, size } => self.recv_truncate(&st, ino, size)?,
                Record::XattrSet { ino, name, value } => {
                    self.recv_xattr_set(&st, ino, &name, &value)?;
                }
                Record::XattrDel { ino, name } => self.recv_xattr_del(&st, ino, &name)?,
                Record::Delete { ino } => self.recv_delete(&mut st, ino)?,
                Record::End(_) => {
                    self.commit_receive_batch()?;
                    self.verify_receive_end(&st)?;
                    self.finalize_receive(dst_id, hdr, next_ino)?;
                    return Ok(());
                }
            }
        }
        // Stream ended without an END record.
        Err(NxfsError::Corrupted)
    }

    fn commit_receive_batch(&mut self) -> Result<()> {
        if self.store.in_txn() {
            #[cfg(test)]
            if TEST_LOST_COMMIT.replace(TEST_LOST_COMMIT.get().saturating_sub(1)) == 1 {
                self.store.abort();
                self.receive_lost = true;
                return Err(NxfsError::NoSpace);
            }
            let r = self.store.commit(self.now);
            self.receive_lost |= r.is_err();
            r?;
        }
        Ok(())
    }

    pub(crate) fn receive_step<T>(
        &mut self,
        class: Class,
        cost: Cost,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        #[cfg(test)]
        TEST_RECEIVE_STEPS.with(|n| n.set(n.get() + 1));
        if let Some((_, mut cached)) = self.zcache.get_mut().take() {
            cached.zeroize();
        }
        self.store.refresh_blocked();
        // What the batch has removed is usable once it is committed.
        if self.store.batch_is_long() || !self.store.has_room_with_chunk(class, &cost) {
            self.commit_receive_batch()?;
            self.store.refresh_blocked();
        }
        if !self.store.has_room_with_chunk(class, &cost) {
            if self.store.is_dynamic() {
                self.commit_receive_batch()?;
                let grown = self.txn_now(Class::Freeing, |v| v.store.grow_for(class, &cost));
                if !matches!(grown, Ok(_) | Err(NxfsError::NoSpace)) {
                    grown?;
                }
            }
            if !self.store.has_room(class, &cost) {
                return Err(NxfsError::NoSpace);
            }
        }
        if !self.store.in_txn() {
            self.store.begin()?;
        }
        self.store.enter(class, &cost);
        #[cfg(test)]
        let limit = self.store.test_limit(&cost);
        let sp = self.store.savepoint().ok_or(NxfsError::Invalid)?;
        let res = f(self).and_then(|val| self.store.not_poisoned().map(|()| val));
        let res = res.and_then(|v| match self.store.has_room(class, &Cost::NONE) {
            true => Ok(v),
            false => Err(NxfsError::NoSpace),
        });
        match res {
            Ok(val) => {
                self.store.release_savepoint();
                #[cfg(test)]
                self.store.test_check_limit(limit, &cost);
                if self.store.dirty_len() >= RECEIVE_BATCH_NODES || self.store.batch_is_long() {
                    self.commit_receive_batch()?;
                }
                Ok(val)
            }
            Err(e) => {
                self.store.rollback(sp);
                Err(e)
            }
        }
    }

    /// Create an inode with a caller-specified inode number.
    ///
    /// Internal to send/receive: refused unless the currently selected
    /// subvolume carries `SUBVOL_RECEIVING` and `rec.ino` lies inside
    /// `(ROOT_INO, sv.next_ino)`. The inode is created with `nlink = 0` and
    /// has a mark until its first `LINK`.
    pub(crate) fn create_inode_with_ino(&mut self, rec: &InodeRecord) -> Result<()> {
        let sv_id = self.store.selected();
        let sv = self.subvol_item(sv_id)?;
        if sv.flags & SUBVOL_RECEIVING == 0 {
            return Err(NxfsError::Invalid);
        }
        if rec.ino <= ROOT_INO || rec.ino >= sv.next_ino {
            return Err(NxfsError::Corrupted);
        }
        if self
            .store
            .get(SV, &Key::new(rec.ino, T_INODE, 0))?
            .is_some()
        {
            return Err(NxfsError::Exist);
        }
        let tgen = self.store.txn_gen();
        let is_dir = rec.mode & S_IFMT == S_IFDIR;
        let mut item = InodeItem {
            generation: tgen,
            change_seq: 0,
            size: 0,
            blocks: 0,
            mode: rec.mode,
            uid: rec.uid,
            gid: rec.gid,
            nlink: 0,
            rdev: rec.rdev,
            flags: rec.flags,
            atime: rec.atime,
            mtime: rec.mtime,
            ctime: rec.ctime,
            crtime: rec.crtime,
            project: rec.project,
            last_txn: tgen,
            xattr_count: 0,
            next_index: if is_dir { FIRST_INDEX } else { 0 },
        };
        self.store.mark_set(sv_id, rec.ino)?;
        self.put_inode(rec.ino, &mut item)
    }

    fn recv_inode(&mut self, st: &ReceiveState, rec: &InodeRecord, is_final: bool) -> Result<()> {
        // (Its fields are looked at when it is read. The flags stay as they are, also
        // those that this version does not know: STREAM 4.)
        let fmt = rec.mode & S_IFMT;
        if rec.ino >= st.max_ino || rec.ino == ROOT_INO && fmt != S_IFDIR {
            return Err(NxfsError::Corrupted);
        }

        self.receive_step(Class::Adding, Cost::items(2, 2), |v| {
            match v.inode(rec.ino) {
                Err(NxfsError::NotFound) => {
                    // Only creates may be non-final; a FINAL record must target an
                    // already-existing inode.
                    if is_final {
                        return Err(NxfsError::Corrupted);
                    }
                    v.create_inode_with_ino(rec)
                }
                Ok(mut existing) => {
                    // Updating an existing inode requires FLAG_FINAL so nlink,
                    // size, and symlink-target checks are never bypassed.
                    if !is_final {
                        return Err(NxfsError::Corrupted);
                    }
                    if existing.mode & S_IFMT != fmt {
                        return Err(NxfsError::Corrupted);
                    }
                    if existing.nlink != rec.nlink || existing.size != rec.size {
                        return Err(NxfsError::Corrupted);
                    }
                    if fmt == S_IFLNK && existing.size == 0 {
                        return Err(NxfsError::Corrupted);
                    }
                    existing.mode = rec.mode;
                    existing.uid = rec.uid;
                    existing.gid = rec.gid;
                    existing.rdev = rec.rdev;
                    existing.flags = rec.flags;
                    existing.atime = rec.atime;
                    existing.mtime = rec.mtime;
                    existing.ctime = rec.ctime;
                    existing.crtime = rec.crtime;
                    existing.project = rec.project;
                    v.put_inode(rec.ino, &mut existing)
                }
                Err(e) => Err(e),
            }
        })
    }

    fn recv_unlink(&mut self, st: &ReceiveState, dir_ino: u64, name: &[u8]) -> Result<()> {
        if dir_ino < ROOT_INO || dir_ino >= st.max_ino {
            return Err(NxfsError::Corrupted);
        }
        valid_name(name).map_err(|_| NxfsError::Corrupted)?;
        self.receive_step(Class::Giving, Cost::UNLINK, |v| {
            let mut dir = v.inode(dir_ino).map_err(not_found_corrupted)?;
            if !dir.is_dir() {
                return Err(NxfsError::Corrupted);
            }
            let located = v
                .locate_entry_full(dir_ino, name)?
                .ok_or(NxfsError::Corrupted)?;
            let target_ino = located.entry.ino;
            let mut target = v.inode(target_ino).map_err(not_found_corrupted)?;
            v.remove_located_entry(dir_ino, located)?;
            v.remove_ref(target_ino, dir_ino, name)?;
            if target.is_dir() {
                dir.nlink = dir.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
                target.nlink = target.nlink.checked_sub(2).ok_or(NxfsError::Corrupted)?;
                v.store.mark_set(st.dst_id, target_ino)?;
            } else {
                target.nlink = target.nlink.checked_sub(1).ok_or(NxfsError::Corrupted)?;
                if target.nlink == 0 {
                    v.store.mark_set(st.dst_id, target_ino)?;
                }
            }
            v.put_inode(target_ino, &mut target)?;
            v.put_inode(dir_ino, &mut dir)
        })
    }

    /// Linking directory `target_ino` into `dir_ino` makes no circle: it is not
    /// above it. As `END` requires that there are no marks (so every directory but
    /// the root has a parent), all directories reach the root then.
    fn check_dir_link_ancestry(&self, dir_ino: u64, target_ino: u64) -> Result<()> {
        let mut cur = dir_ino;
        let mut way = WayUp::from(dir_ino);
        while cur != ROOT_INO {
            if cur == target_ino {
                return Err(NxfsError::Corrupted);
            }
            let (lo, hi) = Key::all_of(cur, T_INODE_REF);
            match self.store.first_in_shared(SV, &lo, &hi)? {
                Some((k, _)) => cur = k.offset,
                None => return Ok(()), // it is not linked itself
            }
            way.goes_to(cur)?;
        }
        Ok(())
    }

    fn recv_link(
        &mut self,
        st: &mut ReceiveState,
        dir_ino: u64,
        target_ino: u64,
        name: &[u8],
    ) -> Result<()> {
        if dir_ino < ROOT_INO
            || dir_ino >= st.max_ino
            || target_ino <= ROOT_INO
            || target_ino >= st.max_ino
            || dir_ino == target_ino
        {
            return Err(NxfsError::Corrupted);
        }
        valid_name(name).map_err(|_| NxfsError::Corrupted)?;
        self.receive_step(Class::Adding, Cost::items(7, 4), |v| {
            let mut dir = v.inode(dir_ino).map_err(not_found_corrupted)?;
            if !dir.is_dir() {
                return Err(NxfsError::Corrupted);
            }
            let mut target = v.inode(target_ino).map_err(not_found_corrupted)?;
            if v.locate_entry(dir_ino, name)?.is_some() {
                return Err(NxfsError::Corrupted);
            }
            let target_is_dir = target.is_dir();
            if target_is_dir {
                // Directories may have at most one parent link.
                let (lo, hi) = Key::all_of(target_ino, T_INODE_REF);
                if v.store.first_in(SV, &lo, &hi)?.is_some() {
                    return Err(NxfsError::Corrupted);
                }
                // Before it gets its 2 links for itself, any others are of folders
                // in it. Without one it is above nothing. (To look each time makes
                // a deep tree take its depth squared.)
                if target.nlink > 0 {
                    v.check_dir_link_ancestry(dir_ino, target_ino)?;
                }
                dir.nlink = dir.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
                target.nlink = target.nlink.checked_add(2).ok_or(NxfsError::TooManyLinks)?;
                v.store.mark_clear(st.dst_id, target_ino)?;
            } else {
                // Keep the mark of a newly created symlink until its
                // `SYMLINK` target arrives (`size > 0`), so omitting both
                // `SYMLINK` and `FLAG_FINAL` is still rejected at `END`.
                if target.nlink == 0 && (target.mode & S_IFMT != S_IFLNK || target.size > 0) {
                    v.store.mark_clear(st.dst_id, target_ino)?;
                }
                target.nlink = target.nlink.checked_add(1).ok_or(NxfsError::TooManyLinks)?;
            }
            let index =
                v.add_entry_to_inode(&mut dir, dir_ino, name, target_ino, file_type(target.mode))?;
            v.add_ref(target_ino, dir_ino, index, name)?;
            v.put_inode(target_ino, &mut target)?;
            v.put_inode(dir_ino, &mut dir)
        })
    }

    fn recv_symlink(&mut self, st: &ReceiveState, ino: u64, target: &[u8]) -> Result<()> {
        if ino <= ROOT_INO
            || ino >= st.max_ino
            || target.is_empty()
            || target.len() > MAX_SYMLINK
            || target.contains(&0)
        {
            return Err(NxfsError::Corrupted);
        }
        let cost = Cost::INLINE + Cost::written(1, 1) + Cost::freed(1, 1);
        self.receive_step(Class::Adding, cost, |v| {
            let mut i = v.inode(ino).map_err(not_found_corrupted)?;
            if i.mode & S_IFMT != S_IFLNK {
                return Err(NxfsError::Corrupted);
            }
            // (Another link can have had this number in the parent: STREAM 6.)
            let had_target = i.size > 0;
            let k = Key::new(ino, T_EXTENT_DATA, 0);
            if let Some(old_raw) = v.store.get(SV, &k)? {
                let old = FileExtent::decode(&old_raw)?;
                v.store.delete(SV, &k)?;
                if let Some(m) = old.mapping() {
                    v.unmap_all(&m)?;
                    i.blocks = i
                        .blocks
                        .checked_sub(old.lblocks())
                        .ok_or(NxfsError::Corrupted)?;
                }
            }
            let tg = v.store.txn_gen();
            let e = if target.len() <= MAX_INLINE {
                FileExtent::inline(target.to_vec(), tg)
            } else {
                let backref = BackRef::Data {
                    subvol: v.store.selected(),
                    ino,
                    offset: 0,
                };
                let (b, _) = v.store.alloc_data(1, None, backref)?;
                io(&mut v.io_block).fill(0);
                io(&mut v.io_block)[..target.len()].copy_from_slice(target);
                v.store.write_data(b, io(&mut v.io_block))?;
                let c = crc32c(io(&mut v.io_block).as_ref());
                v.csum_insert(b, &[c])?;
                i.blocks = i.blocks.checked_add(1).ok_or(NxfsError::Corrupted)?;
                FileExtent::written(b, 1, tg)
            };
            v.store.insert(SV, k, &e.encode())?;
            i.size = target.len() as u64;
            if !had_target && i.nlink > 0 {
                v.store.mark_clear(st.dst_id, ino)?;
            }
            v.put_inode(ino, &mut i)
        })
    }

    fn recv_write(&mut self, st: &ReceiveState, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
        if ino <= ROOT_INO || ino >= st.max_ino || data.len() > MAX_DATA_LEN {
            return Err(NxfsError::Corrupted);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&e| e <= i64::MAX as u64)
            .ok_or(NxfsError::Corrupted)?;
        if data.is_empty() {
            let i = self.inode(ino).map_err(not_found_corrupted)?;
            if i.mode & S_IFMT != S_IFREG {
                return Err(NxfsError::Corrupted);
            }
            return Ok(());
        }
        // Short of space it goes in smaller parts: what a batch has freed can be used
        // once it is committed, and one large piece may not be there.
        let block = BLOCK as u64;
        let (mut at, mut most) = (offset, u64::MAX);
        while at < end {
            let to = (at / block).saturating_add(most).saturating_mul(block);
            let part = &data[(at - offset) as usize..(to.min(end) - offset) as usize];
            // (Asked before: the attempt itself opens a batch, and leaves it empty.)
            let batch = self.store.in_txn();
            match self.recv_write_once(ino, at, part) {
                Ok(()) => at += part.len() as u64,
                // The records before this one are gone.
                Err(e) if self.receive_lost => return Err(e),
                Err(NxfsError::NoSpace) if batch => self.commit_receive_batch()?,
                Err(NxfsError::NoSpace) if part.len() as u64 > block - at % block => {
                    most = (to.min(end).div_ceil(block) - at / block) / 2;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn recv_write_once(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
        let end = offset + data.len() as u64;
        let (b0, b1) = (offset / BLOCK as u64, end.div_ceil(BLOCK as u64));
        let cost = self.write_cost(ino, b0, b1)?.0;
        self.receive_step(Class::Adding, cost, |v| {
            let mut i = v.inode(ino).map_err(not_found_corrupted)?;
            if i.mode & S_IFMT != S_IFREG {
                return Err(NxfsError::Corrupted);
            }
            if let Some(old) = v.inline_write_data(ino, &i, end)? {
                v.write_inline(ino, &mut i, offset, data, old)?;
            } else {
                v.write_inner(ino, &mut i, offset, data)?;
            }
            v.put_inode(ino, &mut i)
        })
    }

    fn recv_hole(&mut self, st: &ReceiveState, ino: u64, offset: u64, length: u64) -> Result<()> {
        if ino <= ROOT_INO || ino >= st.max_ino || length == 0 {
            return Err(NxfsError::Corrupted);
        }
        let end = offset
            .checked_add(length)
            .filter(|&e| e <= i64::MAX as u64)
            .ok_or(NxfsError::Corrupted)?;
        let w0 = offset.div_ceil(BLOCK as u64);
        let w1 = end / BLOCK as u64;
        // A hole over many extents takes several transactions.
        // The inode, and both ends are written.
        let mut close = Cost::INODE + Cost::write(1, 1, 1).times(2);
        if self.can_be_inline(ino) {
            close = close + Cost::items(2, 1) + Cost::written(1, 1);
        }
        let first = match w0 < w1 {
            true => Cost::punched(1),
            false => Cost::NONE,
        };
        while !self.receive_step(Class::Giving, close + first, |v| {
            let mut i = v.inode(ino).map_err(not_found_corrupted)?;
            if i.mode & S_IFMT != S_IFREG {
                return Err(NxfsError::Corrupted);
            }
            v.uninline(ino, &mut i)?;
            if w0 < w1 {
                let limit = v.reclaim_items_per_txn;
                let (freed, finished) = v.punch_limited(ino, w0, w1, limit, &close)?;
                i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
                if !finished {
                    v.put_inode(ino, &mut i)?;
                    return Ok(false);
                }
            }
            if w0 > w1 {
                v.zero_partial(ino, &mut i, offset, end)?;
            } else {
                v.zero_partial(ino, &mut i, offset, (w0 * BLOCK as u64).min(end))?;
                v.zero_partial(ino, &mut i, (w1 * BLOCK as u64).max(offset), end)?;
            }
            v.put_inode(ino, &mut i)?;
            Ok(true)
        })? {
            self.commit_receive_batch()?;
        }
        Ok(())
    }

    fn recv_truncate(&mut self, st: &ReceiveState, ino: u64, size: u64) -> Result<()> {
        if ino <= ROOT_INO || ino >= st.max_ino || size > i64::MAX as u64 {
            return Err(NxfsError::Corrupted);
        }
        // The inode, and the last block is written.
        let mut close = Cost::INODE + Cost::write(1, 1, 1);
        if self.can_be_inline(ino) {
            close = close + Cost::INLINE;
        }
        loop {
            let done = self.receive_step(Class::Giving, close + Cost::punched(1), |v| {
                let mut i = v.inode(ino).map_err(not_found_corrupted)?;
                if i.mode & S_IFMT != S_IFREG {
                    return Err(NxfsError::Corrupted);
                }
                let inline = v.inline_truncate(ino, &mut i, size)?;
                if !inline && size < i.size {
                    let keep = size.div_ceil(BLOCK as u64);
                    let limit = v.reclaim_items_per_txn;
                    let (freed, finished) = v.punch_limited(ino, keep, u64::MAX, limit, &close)?;
                    i.blocks = i.blocks.checked_sub(freed).ok_or(NxfsError::Corrupted)?;
                    if !finished {
                        v.put_inode(ino, &mut i)?;
                        return Ok(false);
                    }
                    let tail = (size % BLOCK as u64) as usize;
                    if tail != 0
                        && let Some((s, e)) = v.good_extent_at(ino, keep - 1)?
                    {
                        let fb = keep - 1;
                        v.read_file_block_scratch(ino, fb)?;
                        io(&mut v.io_block)[tail..].fill(0);
                        let backref = BackRef::Data {
                            subvol: v.store.selected(),
                            ino,
                            offset: fb * BLOCK as u64,
                        };
                        let hint = Some(e.disk_start + (fb - s));
                        let (nb, _) = v.store.alloc_data(1, hint, backref)?;
                        v.store.write_data(nb, io(&mut v.io_block))?;
                        let crc = crc32c(io(&mut v.io_block).as_ref());
                        v.csum_insert(nb, &[crc])?;
                        let f = v.punch(ino, fb, fb + 1)?;
                        let ne = FileExtent::written(nb, 1, v.store.txn_gen());
                        v.store.insert(
                            SV,
                            Key::new(ino, T_EXTENT_DATA, fb * BLOCK as u64),
                            &ne.encode(),
                        )?;
                        i.blocks = i
                            .blocks
                            .checked_add(1)
                            .and_then(|b| b.checked_sub(f))
                            .ok_or(NxfsError::Corrupted)?;
                    }
                } else if !inline && size > i.size {
                    let e_old = i.size.div_ceil(BLOCK as u64);
                    let e_new = size.div_ceil(BLOCK as u64);
                    v.expose(ino, &mut i, e_old, e_new)?;
                }
                i.size = size;
                v.put_inode(ino, &mut i)?;
                Ok(true)
            })?;
            if done {
                return Ok(());
            }
            self.commit_receive_batch()?;
        }
    }

    fn recv_xattr_set(
        &mut self,
        st: &ReceiveState,
        ino: u64,
        name: &[u8],
        value: &[u8],
    ) -> Result<()> {
        if ino < ROOT_INO || ino >= st.max_ino || value.len() > XATTR_VALUE_MAX {
            return Err(NxfsError::Corrupted);
        }
        valid_xattr_name(name).map_err(|_| NxfsError::Corrupted)?;
        let cost = Cost::attribute(value.len());
        self.receive_step(Class::Adding, cost, |v| {
            let mut i = v.inode(ino).map_err(not_found_corrupted)?;
            let mut gap = None;
            let existing = v.locate_xattr_item_with_gap(ino, name, &mut gap)?;
            let xval = v.xattr_write_value(ino, value)?;
            if let Some((k, cont, list, pos)) = existing {
                let old = v.xattr_remove_at(k, cont, list, pos)?;
                v.xattr_free_value(&old.value)?;
            } else {
                i.xattr_count = i.xattr_count.checked_add(1).ok_or(NxfsError::NoSpace)?;
            }
            v.xattr_insert_after(
                ino,
                XEntry {
                    name: name.to_vec(),
                    value: xval,
                },
                gap,
            )?;
            v.put_inode(ino, &mut i)
        })
    }

    fn recv_xattr_del(&mut self, st: &ReceiveState, ino: u64, name: &[u8]) -> Result<()> {
        if ino < ROOT_INO || ino >= st.max_ino {
            return Err(NxfsError::Corrupted);
        }
        valid_xattr_name(name).map_err(|_| NxfsError::Corrupted)?;
        let cost = Cost::items(2, 0) + Cost::old_attribute();
        self.receive_step(Class::Giving, cost, |v| {
            let mut i = v.inode(ino).map_err(not_found_corrupted)?;
            let (k, cont, list, pos) = v
                .locate_xattr_item(ino, name)?
                .ok_or(NxfsError::Corrupted)?;
            let old = v.xattr_remove_at(k, cont, list, pos)?;
            v.xattr_free_value(&old.value)?;
            i.xattr_count = i.xattr_count.checked_sub(1).ok_or(NxfsError::Corrupted)?;
            v.put_inode(ino, &mut i)
        })
    }

    fn recv_delete(&mut self, st: &mut ReceiveState, ino: u64) -> Result<()> {
        if ino <= ROOT_INO || ino >= st.max_ino {
            return Err(NxfsError::Corrupted);
        }
        // Validate preconditions before dropping items.
        let i = self.inode(ino).map_err(not_found_corrupted)?;
        if i.nlink != 0 {
            return Err(NxfsError::Corrupted);
        }
        if i.is_dir() && !self.dir_is_empty(ino)? {
            return Err(NxfsError::Corrupted);
        }
        if !self.store.mark_has(st.dst_id, ino)? {
            return Err(NxfsError::Corrupted);
        }
        loop {
            let step = Cost::items(2, 0) + Cost::freed(MAX_EXTENT_BLOCKS, 1);
            let finished = self.receive_step(Class::Giving, step, |v| {
                let mut allowance = v.reclaim_items_per_txn;
                {
                    let mut budget = v.store.commit_budget();
                    v.reclaim_orphan_step(ino, &mut allowance, &mut budget)
                }
            })?;
            if finished {
                break;
            }
            self.commit_receive_batch()?;
        }
        Ok(())
    }

    fn verify_receive_end(&mut self, st: &ReceiveState) -> Result<()> {
        // No unlinked/unreclaimed orphans, targetless symlinks, or truncate
        // tails may remain.
        if self.store.next_mark(st.dst_id, 0)?.is_some() {
            return Err(NxfsError::Corrupted);
        }
        Ok(())
    }

    /// Mark the received subvolume done. Its `next_ino` becomes the
    /// stream's: an incremental receive ran with the base's larger counter
    /// (lineage, §6), so an inode left at or above the stream's value means
    /// the stream did not delete what the target lacks.
    fn finalize_receive(&mut self, dst_id: u64, hdr: &HeaderRecord, next_ino: u64) -> Result<()> {
        if !self
            .store
            .range(SV, Key::new(next_ino, 0, 0), Key::MAX, 1)?
            .is_empty()
        {
            return Err(NxfsError::Corrupted);
        }
        let rec_item = ReceivedItem {
            uuid: hdr.snapshot_uuid,
            generation: hdr.snapshot_generation,
        };
        let rec_enc = rec_item.encode();
        self.receive_step(Class::Adding, Cost::ROOTS, |v| {
            let key = Key::new(dst_id, T_SUBVOL, 0);
            let cur = v.store.get(ROOT_TREE, &key)?.ok_or(NxfsError::Corrupted)?;
            let mut sv = SubvolItem::decode(&cur, dst_id, v.store.later())?;
            if sv.flags & SUBVOL_RECEIVING == 0 || sv.flags & SUBVOL_DELETING != 0 {
                return Err(NxfsError::Corrupted);
            }
            sv.flags = (sv.flags & !SUBVOL_RECEIVING) | SUBVOL_READ_ONLY;
            sv.next_ino = next_ino;
            // (The one from the beginning is from before its contents.)
            sv.uuid = v.new_subvol_uuid(dst_id);
            let enc = sv.encode_over(&cur)?;
            v.store.insert(ROOT_TREE, key, &enc)?;
            v.store
                .insert(ROOT_TREE, Key::new(dst_id, T_RECEIVED, 0), &rec_enc)
        })?;
        self.commit_receive_batch()
    }
}

fn not_found_corrupted(e: NxfsError) -> NxfsError {
    if e == NxfsError::NotFound {
        NxfsError::Corrupted
    } else {
        e
    }
}
