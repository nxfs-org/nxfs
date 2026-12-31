// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Subvolumes, snapshots and clones (docs/v1/FORMAT.md 7.1).
//!
//! A `Volume` operates on one selected subvolume (the `SV` alias). A
//! snapshot copies the selected subvolume's root node and adds a reference
//! to each of its children (lazy reference counting, FORMAT 7.2);
//! later copy-on-write of shared nodes and extents keeps both views intact.
//! Deletion marks the subvolume deleting and drops its items in bounded,
//! resumable batches.

use alloc::vec::Vec;

use super::*;
use crate::engine::store::ToDrop;
use crate::format::ptr::Ptr40;

/// Default-subvolume item key in the root tree.
pub(super) fn default_key() -> Key {
    Key::new(0, T_DEFAULT_SUBVOL, 0)
}

/// What stands in `Volume::stuck` for a subvolume whose deletion cannot go on.
pub(super) fn drop_key(id: u64) -> Key {
    Key::new(id, T_SUBVOL, 0)
}

/// One subvolume as listed by `list_subvols`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubvolInfo {
    pub id: u64,
    pub name: Vec<u8>,
    pub parent: u64,
    pub read_only: bool,
    pub deleting: bool,
    /// Also if only some of its fields say so.
    pub encrypted: bool,
    /// A small reader can always read it (FORMAT 9).
    pub basic: bool,
    pub created: (u64, u32),
    /// Its fields contradict each other. It cannot be opened, only repaired or
    /// deleted.
    pub damaged: bool,
}

/// What one step of a deletion has left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dropped {
    Part,
    All,
    /// Only what may belong to somebody else.
    Stays,
}

impl<D: BlockDevice> Volume<D> {
    pub(crate) fn subvol_item(&mut self, id: u64) -> Result<SubvolItem> {
        if id & super::super::store::TAG_TREE_BIT != 0 {
            return Err(NxfsError::Invalid);
        }
        let v = self
            .store
            .get(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))?
            .ok_or(NxfsError::NotFound)?;
        self.decode_subvol(id, &v)
    }

    pub(super) fn decode_subvol(&self, id: u64, item: &[u8]) -> Result<SubvolItem> {
        SubvolItem::decode(&self.store.subvol_view(id, item)?, id, self.store.later())
    }

    pub(crate) fn subvol_item_shared(&self, id: u64) -> Result<SubvolItem> {
        if id & super::super::store::TAG_TREE_BIT != 0 {
            return Err(NxfsError::Invalid);
        }
        let v = self
            .store
            .get_shared(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))?
            .ok_or(NxfsError::NotFound)?;
        self.decode_subvol(id, &v)
    }

    /// The default subvolume (selected at mount); 256 when none is set.
    pub fn default_subvol(&mut self) -> Result<u64> {
        self.store
            .get_with_shared(ROOT_TREE, &default_key(), |v| match v {
                Some(v) if v.len() >= 8 => Ok(get_u64(v, 0)),
                Some(_) => Err(NxfsError::Corrupted),
                None => Ok(FIRST_SUBVOL),
            })
    }

    /// Flags and `last_snapshot` of subvolume `id`, to open it.
    fn flags_to_open(&self, id: u64) -> Result<(u32, u64)> {
        // (From there on, numbers are those of internal trees, and one stands for "none".)
        if id >= crate::format::END_SUBVOL {
            return Err(NxfsError::Invalid);
        }
        self.store
            .get_with_shared(ROOT_TREE, &Key::new(id, T_SUBVOL, 0), |v| {
                let v = v.ok_or(NxfsError::NotFound)?;
                let view = self.store.subvol_view(id, v)?;
                let (_, flags) = SubvolItem::to_open(&view, id, self.store.later())?;
                SubvolItem::understood(flags)?;
                Ok((flags, SubvolItem::last_snapshot_of(v)?))
            })
    }

    /// Select the default subvolume. If it cannot be opened, none is: the volume is
    /// mounted all the same, for `check`, `repair` and all other subvolumes, and
    /// `root` says `NoDefaultSubvolume` until another one is selected.
    pub(super) fn select_default(&mut self) -> Result<()> {
        match self.default_subvol().and_then(|id| self.select_inner(id)) {
            Err(e @ (NxfsError::NoMem | NxfsError::Io)) => Err(e),
            Err(_) => {
                self.store.select_subvol(crate::format::END_SUBVOL)?;
                self.sv_read_only = true;
                self.sv_basic = false;
                self.sv_last_snapshot = 0;
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// Whether a subvolume is selected (`select_default`).
    pub fn is_any_selected(&self) -> bool {
        self.store.selected() != crate::format::END_SUBVOL
    }

    /// `flags_to_open`, and `NotFound` for one that is being deleted or received.
    fn flags_to_select(&self, id: u64) -> Result<(u32, u64)> {
        let (flags, last_snapshot) = self.flags_to_open(id)?;
        if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::NotFound);
        }
        Ok((flags, last_snapshot))
    }

    /// Whether `select_subvol` finds a subvolume with this number (it can need a key).
    pub fn check_subvol(&self, id: u64) -> Result<()> {
        self.flags_to_select(id).map(|_| ())
    }

    pub(crate) fn select_inner(&mut self, id: u64) -> Result<()> {
        let (flags, last_snapshot) = self.flags_to_select(id)?;
        if flags & SUBVOL_F_ENCRYPTED != 0 {
            if !self.store.is_root_unlocked(id) {
                return Err(NxfsError::Locked);
            }
            if self.compress && !self.store.allow_lz4_for_root(id) {
                return Err(NxfsError::NotSupported);
            }
        }
        self.store.select_subvol(id)?;
        self.sv_read_only = flags & SUBVOL_READ_ONLY != 0;
        self.sv_basic = flags & SUBVOL_BASIC != 0;
        self.sv_last_snapshot = last_snapshot;
        Ok(())
    }

    /// Select the subvolume later calls operate on. Commits a running
    /// batch first; refused while handles are open (they belong to the
    /// current subvolume).
    pub fn select_subvol(&mut self, id: u64) -> Result<()> {
        if !self.open.is_empty() {
            return Err(NxfsError::Invalid);
        }
        self.sync()?;
        self.select_inner(id)
    }

    /// Select subvolume `id` without synchronous whole-volume reclamation
    /// (as `select_subvol` does via `sync`). Commits any open batch first;
    /// refused while handles are open.
    pub fn select_subvol_now(&mut self, id: u64) -> Result<()> {
        if !self.open.is_empty() {
            return Err(NxfsError::Invalid);
        }
        self.commit_batch()?;
        self.select_inner(id)
    }

    // ------------------------------------------------------------------
    // Read-only access to another subvolume
    // ------------------------------------------------------------------

    /// Run a read-only call against subvolume `id` without changing the
    /// selected subvolume: no commit, no check of open handles (they belong
    /// to the selected subvolume and are untouched). A subvolume that does
    /// not exist or is being deleted gives `Stale`, so a ref kept from a
    /// deleted snapshot never reads other data (subvolume ids are never
    /// reused).
    fn read_in<T>(&mut self, id: u64, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let flags = match self.flags_to_open(id) {
            Ok((flags, _)) => flags,
            Err(NxfsError::NotFound) => return Err(NxfsError::Stale),
            Err(e) => return Err(e),
        };
        if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::Stale);
        }
        if flags & SUBVOL_F_ENCRYPTED != 0 && !self.store.is_root_unlocked(id) {
            return Err(NxfsError::Locked);
        }
        let prev = self.store.selected();
        let prev_read_in = self.in_read_in;
        self.store.select_for_read(id);
        self.in_read_in = true;
        let r = f(self);
        self.in_read_in = prev_read_in;
        self.store.select_for_read(prev);
        r
    }

    /// The root directory of subvolume `id` (read-only access).
    pub fn root_in(&mut self, id: u64) -> Result<InodeRef> {
        self.read_in(id, |v| v.root())
    }

    /// `lookup` in subvolume `id` (read-only access).
    pub fn lookup_in(&mut self, id: u64, dir: InodeRef, name: &[u8]) -> Result<InodeRef> {
        self.read_in(id, |v| v.lookup(dir, name))
    }

    /// `getattr` in subvolume `id` (read-only access).
    pub fn getattr_in(&mut self, id: u64, r: InodeRef) -> Result<InodeItem> {
        self.read_in(id, |v| v.getattr(r))
    }

    /// `readdir` in subvolume `id` (read-only access).
    pub fn readdir_in(
        &mut self,
        id: u64,
        dir: InodeRef,
        cookie: u64,
        limit: usize,
    ) -> Result<Vec<DirEntry>> {
        self.read_in(id, |v| v.readdir(dir, cookie, limit))
    }

    /// `read_at` in subvolume `id` (read-only access).
    pub fn read_at_in(&mut self, id: u64, r: InodeRef, off: u64, buf: &mut [u8]) -> Result<usize> {
        self.read_in(id, |v| v.read_at(r, off, buf))
    }

    /// `readlink` in subvolume `id` (read-only access).
    pub fn readlink_in(&mut self, id: u64, r: InodeRef) -> Result<Vec<u8>> {
        self.read_in(id, |v| v.readlink(r))
    }

    /// The selected subvolume.
    pub fn selected_subvol(&self) -> u64 {
        self.store.selected()
    }

    /// The number of the subvolume with exactly this name, or `NotFound`. It takes a few
    /// items at a time: there can be many snapshots, and a kernel has no memory for a list.
    /// (One that a receive has not finished is not there, as in the list.)
    pub fn subvol_by_name(&self, name: &[u8]) -> Result<u64> {
        self.find_name(name, false)
    }

    /// `receiving`: look only for one that a receive has not finished, not for the others.
    fn find_name(&self, name: &[u8], receiving: bool) -> Result<u64> {
        const STEP: usize = 32;
        let mut from = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
        loop {
            let items = self.store.range_shared(ROOT_TREE, from, Key::MAX, STEP)?;
            for (k, v) in items.iter().filter(|(k, _)| is_subvol_key(k)) {
                let is_receiving = || {
                    SubvolItem::validate(v, k.objectid, self.store.later())
                        .is_ok_and(|(_, flags)| flags & SUBVOL_RECEIVING != 0)
                };
                if SubvolRef::parse(v).is_ok_and(|item| item.name() == name)
                    && is_receiving() == receiving
                {
                    return Ok(k.objectid);
                }
            }
            match items.last().and_then(|(k, _)| k.next()) {
                Some(next) if items.len() == STEP => from = next,
                _ => return Err(NxfsError::NotFound),
            }
        }
    }

    /// All subvolumes, in the order of their numbers.
    pub fn list_subvols(&mut self) -> Result<Vec<SubvolInfo>> {
        self.list_subvols_after(0, usize::MAX)
    }

    /// `list_subvols`, but only up to `limit` of those with numbers above `after`.
    pub fn list_subvols_after(&mut self, after: u64, limit: usize) -> Result<Vec<SubvolInfo>> {
        let mut out = Vec::new();
        let mut from = Key::new(after.saturating_add(1).max(FIRST_SUBVOL), T_SUBVOL, 0);
        while out.len() < limit {
            // (Some of them are not for the list: look for more until there are enough.)
            let want = limit - out.len();
            let items = self.store.range(ROOT_TREE, from, Key::MAX, want)?;
            let last = items.last().map(|(k, _)| *k);
            let end = items.len() < want;
            out.try_reserve(items.len()).map_err(|_| no_mem())?;
            self.add_to_list(items, &mut out)?;
            match last.and_then(Key::next) {
                Some(next) if !end => from = next,
                _ => break,
            }
        }
        Ok(out)
    }

    fn add_to_list(&self, items: Vec<(Key, Vec<u8>)>, out: &mut Vec<SubvolInfo>) -> Result<()> {
        for (k, v) in items {
            if !is_subvol_key(&k) {
                continue;
            }
            let (sound, damaged) = match SubvolItem::validate(&v, k.objectid, self.store.later()) {
                Ok(_) => (true, false),
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                // (Of a later version: opening it says so.)
                Err(NxfsError::NotSupported) if self.store.later() => (false, false),
                Err(_) => (false, true),
            };
            // (One that cannot be taken apart has a number, no more.)
            let it = SubvolRef::parse(&v).ok();
            let has = |flag| it.as_ref().is_some_and(|i| i.has(flag));
            if sound && has(SUBVOL_RECEIVING) {
                continue;
            }
            let from = it.as_ref().map_or(&[][..], |i| i.name());
            let mut name = Vec::new();
            name.try_reserve_exact(from.len()).map_err(|_| no_mem())?;
            name.extend_from_slice(from);
            out.push(SubvolInfo {
                id: k.objectid,
                name,
                parent: it.as_ref().map_or(0, |i| i.parent()),
                read_only: has(SUBVOL_READ_ONLY),
                deleting: sound && has(SUBVOL_DELETING),
                encrypted: it.as_ref().is_some_and(|i| i.may_be_encrypted()),
                basic: sound && has(SUBVOL_BASIC),
                created: it.as_ref().map_or((0, 0), |i| {
                    (
                        i.created_seconds() as u64,
                        i.created_nanos().min(999_999_999),
                    )
                }),
                damaged,
            });
        }
        Ok(())
    }

    /// `Exist` if a subvolume has the name, also one that is being deleted (FORMAT 7.1). A
    /// receive that broke off has it as well, but nobody can see that one: it goes now.
    pub(crate) fn name_is_free(&mut self, name: &[u8]) -> Result<()> {
        match self.find_name(name, false) {
            Ok(_) => return Err(NxfsError::Exist),
            Err(NxfsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        match self.find_name(name, true) {
            Ok(_) => self.cleanup_receiving_subvols().map(|_| ()),
            Err(NxfsError::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// One administrative transaction, committed before returning in any
    /// durability mode (a running batch is committed first).
    pub(crate) fn admin_txn<T>(
        &mut self,
        class: Class,
        cost: Cost,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.sync()?;
        if !self.store.is_read_only() && !self.store.needs_remount() {
            match self.make_room(class, &cost) {
                // (Deletions may use more than `make_room` knows: `enter`.)
                Err(NxfsError::NoSpace)
                    if class == Class::Freeing || self.store.has_room(class, &cost) => {}
                r => r?,
            }
        }
        self.txn_now(class, |v| {
            v.store.enter(class, &cost);
            f(v)
        })
    }

    /// Snapshot (read-only) or clone (writable) the selected subvolume.
    /// Returns the new subvolume id. O(fan-out).
    pub fn snapshot(&mut self, name: &[u8], read_only: bool) -> Result<u64> {
        valid_name(name)?;
        if self.subvol_item(self.store.selected())?.flags & SUBVOL_F_ENCRYPTED != 0 {
            return Err(NxfsError::NotSupported);
        }
        self.name_is_free(name)?;
        self.admin_txn(Class::Adding, Cost::SNAPSHOT, |v| {
            let src = v.store.selected();
            let dst = v.store.next_subvol_id()?;
            // A damaged counter must not overwrite an existing subvolume
            // (and leak its tree).
            if v.store
                .get(ROOT_TREE, &Key::new(dst, T_SUBVOL, 0))?
                .is_some()
            {
                return Err(NxfsError::Corrupted);
            }
            let mut src_item = v.subvol_item(src)?;
            let root = v.store.clone_subvol(src, dst)?;
            // Everything older is now shared: record it in both subvolumes.
            let snap_gen = v.store.txn_gen();
            src_item.last_snapshot = snap_gen;
            let cur = v
                .store
                .get(ROOT_TREE, &Key::new(src, T_SUBVOL, 0))?
                .ok_or(NxfsError::Corrupted)?;
            let enc = src_item.encode_over(&cur)?;
            v.store
                .insert(ROOT_TREE, Key::new(src, T_SUBVOL, 0), &enc)?;
            let uuid = v.new_subvol_uuid(dst);
            let item = SubvolItem {
                root,
                uuid,
                parent: src,
                parent_generation: v.store.txn_gen(),
                created: v.now,
                // (The marks of unfinished work are in the tree. What a small
                // reader can read, it can read in the snapshot too.)
                flags: if read_only { SUBVOL_READ_ONLY } else { 0 }
                    | src_item.flags & (SUBVOL_WORK | SUBVOL_BASIC | SUBVOL_UNKNOWN),
                next_ino: src_item.next_ino,
                last_snapshot: snap_gen,
                // (The hashes that stand in the tree were made with it.)
                dir_hash_key: src_item.dir_hash_key,
                pending_ino: src_item.pending_ino,
                name: name.to_vec(),
                ..SubvolItem::default()
            };
            // (With what a later version has put into that of its origin.)
            let item = item.encode_with_root(&cur)?;
            v.store
                .insert(ROOT_TREE, Key::new(dst, T_SUBVOL, 0), &item)?;
            Ok((dst, snap_gen))
        })
        .map(|(dst, snap_gen)| {
            // Preallocated space that is older may not be written in place now.
            // (Nothing is read for that: it could fail.)
            self.sv_last_snapshot = snap_gen;
            dst
        })
    }

    /// Uuid for the new subvolume `dst`, or a new one for `dst` (FORMAT 7.1). An
    /// incremental receive finds its base by it, so it differs between volumes
    /// that were one: the number of the session is in it.
    pub(crate) fn new_subvol_uuid(&self, dst: u64) -> [u8; 16] {
        let s = &self.store;
        crate::format::slot::subvol_uuid(s.session_id(), s.commit_id(), s.txn_gen(), dst)
    }

    /// Key for the names in a new, empty subvolume.
    pub(crate) fn new_dir_hash_key(&self) -> Result<[u8; 16]> {
        let mut key = [0u8; 16];
        self.random_bytes(&mut key)?;
        Ok(key)
    }

    /// Random numbers of the caller. A weaker value is never used silently.
    pub(crate) fn random_bytes(&self, out: &mut [u8]) -> Result<()> {
        let source = self.random.ok_or(NxfsError::NoRandom)?;
        source(out).then_some(()).ok_or(NxfsError::NoRandom)
    }

    /// Where random numbers come from (`MountOptions::random`).
    pub fn set_random_source(&mut self, source: Option<RandomSource>) {
        self.random = source;
    }

    /// Subvolume selected at mount from now on.
    pub fn set_default_subvol(&mut self, id: u64) -> Result<()> {
        let it = self.subvol_item(id)?;
        if it.flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::NotFound);
        }
        if it.flags & SUBVOL_F_ENCRYPTED != 0 {
            return Err(NxfsError::NotSupported);
        }
        self.admin_txn(Class::Adding, Cost::ROOTS, |v| {
            v.store
                .insert_over(ROOT_TREE, default_key(), &id.to_le_bytes(), 8)
        })
    }

    /// Files of the basic subvolume `id` may be written from now on in ways that a
    /// small reader does not know. This cannot be taken back (FORMAT 9).
    pub fn clear_basic(&mut self, id: u64) -> Result<()> {
        let flags = self.subvol_item(id)?.flags;
        if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::NotFound);
        }
        if flags & SUBVOL_BASIC == 0 {
            return Ok(());
        }
        self.admin_txn(Class::Adding, Cost::ROOTS.without_new(), |v| {
            v.edit_subvol(id, |sv| sv.flags &= !SUBVOL_BASIC)
        })?;
        if id == self.store.selected() {
            self.sv_basic = false;
        }
        Ok(())
    }

    /// `delete_subvol` for a volume in use: in batched mode it returns after
    /// the first commit, and the caller's `reclaim(budget)` calls drop the
    /// items, so that other calls do not wait for a large subvolume.
    pub fn delete_subvol_later(&mut self, id: u64) -> Result<()> {
        let was = self.reclaim_on_request;
        self.reclaim_on_request = was || self.durability != Durability::PerCall;
        let r = self.delete_subvol(id);
        self.reclaim_on_request = was;
        r
    }

    /// Delete a subvolume (not the selected, default, or send-pinned one).
    /// Returns [`NxfsError::Invalid`] if `id` is currently selected, is the
    /// default subvolume, or is pinned by a live [`crate::engine::send::SendCursor`].
    /// The first commit marks it deleting; its items are then dropped in
    /// bounded, resumable batches (now in per-call mode, else by
    /// `reclaim`/mount).
    pub fn delete_subvol(&mut self, id: u64) -> Result<()> {
        if id == self.store.selected() || id == self.default_subvol()? || self.is_subvol_pinned(id)
        {
            return Err(NxfsError::Invalid);
        }
        match self.subvol_item(id) {
            Ok(it) if it.flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 => {
                return Err(NxfsError::NotFound);
            }
            // (One whose fields do not agree can be deleted like any other.)
            Ok(_) | Err(NxfsError::Corrupted | NxfsError::NotSupported) => {}
            Err(e) => return Err(e),
        }
        let encrypted = self.admin_txn(Class::Freeing, Cost::ROOTS.without_new(), |v| {
            v.begin_drop(id)
        })?;
        if encrypted {
            // Only now: if the marking fails, it stays as it was, unlocked.
            self.forget_root_key(id);
        }
        // With reclamation on request the drop waits for `reclaim(budget)`
        // (R7); the subvolume is already invisible (deleting).
        if !self.reclaim_on_request {
            let res = if encrypted {
                self.drop_encrypted_subvol_counted(id, u64::MAX)
            } else {
                self.drop_subvol_counted(id, u64::MAX)
            };
            if res.is_err() {
                self.deferred_reclaim_errors += 1;
            }
        }
        Ok(())
    }

    /// Subvolume `id` is being deleted from now on, in the running transaction,
    /// and its fields agree about that, whatever they were (FORMAT 7.1). An
    /// encrypted one has no root pointer any more: nobody can unlock it, and
    /// its root is a node like the others (ENCRYPTION 10). `true` if it is one.
    pub(super) fn begin_drop(&mut self, id: u64) -> Result<bool> {
        // (Read now: a commit before can have changed it.)
        let key = Key::new(id, T_SUBVOL, 0);
        let item = self.store.get(ROOT_TREE, &key)?;
        let mut item = item.ok_or(NxfsError::NotFound)?;
        let old = SubvolRef::parse(&item)?;
        let (root, flags) = (old.tree().0, old.flags());
        // The node says what it is; if it cannot be read, the pointer to it. If that
        // does not know either, only damage may take the pointer away: what the
        // device cannot read now may be all that names the blocks.
        let known = matches!(root.kind, NODE_PLAIN | NODE_ENCRYPTED);
        let kind = if root.is_none() {
            0
        } else {
            let node = self.store.kind_of_root(id, &item);
            let node = match known {
                true => but_no_mem(node)?,
                false => repair::unless_damaged(node)?,
            };
            let pointer = if known { root.kind } else { 0 };
            node.flatten().unwrap_or(pointer)
        };
        let marks = old.encryption_marks() + usize::from(self.has_key_items(id)?);
        // One wrong bit makes no plain one encrypted.
        let encrypted = match kind {
            NODE_ENCRYPTED => true,
            NODE_PLAIN => marks > 1,
            _ => marks > 0,
        };
        let mut new = SubvolMut::over(&mut item)?;
        new.set_flags(flags & !SUBVOL_BASIC);
        if kind == 0 {
            new.set_tree(Ptr40(TreePtr::NONE));
        }
        if encrypted {
            new.set_cursor(Cursor::BEGIN);
        }
        let state = State::Deleted;
        Status { state, encrypted }.write(&mut item, id)?;
        self.store.insert(ROOT_TREE, key, &item)?;
        Ok(encrypted)
    }

    /// Whether there are items CRYPT_ROOT (header or slot) with this number.
    pub(crate) fn has_key_items(&mut self, id: u64) -> Result<bool> {
        let (lo, hi) = Key::all_of(id, T_CRYPT_ROOT);
        Ok(self.store.first_in(ROOT_TREE, &lo, &hi)?.is_some())
    }

    /// Whether nothing is left of subvolume `id`, which is being deleted, but its
    /// items in the root tree.
    pub(super) fn has_no_tree(&mut self, id: u64) -> Result<bool> {
        Ok(self.subvol_item(id)?.root.is_none())
    }

    /// Delete an encrypted subvolume without its key, by going through
    /// `EXTENT_TREE` for extents that name it as their owner (ENCRYPTION 10).
    /// Never decrypts a node.
    #[inline(never)]
    pub(crate) fn drop_encrypted_subvol_counted(
        &mut self,
        id: u64,
        budget: u64,
    ) -> Result<(bool, u64)> {
        let mut used = 0;
        while used < budget {
            used += 1;
            // After a mount, what had to stay is looked at again.
            let again = !self.dropping.contains(&id);
            let step = self.txn_now(Class::Freeing, |v| v.drop_encrypted_step(id, again))?;
            self.dropping.insert(id);
            match step {
                Dropped::Part => {}
                Dropped::All => {
                    self.store.lock_root(id);
                    self.dropping.remove(&id);
                    return Ok((true, used));
                }
                Dropped::Stays => {
                    self.pass_over(drop_key(id));
                    return Ok((false, used));
                }
            }
        }
        Ok((false, used))
    }

    /// One transaction of `drop_encrypted_subvol_counted`.
    fn drop_encrypted_step(&mut self, id: u64, again: bool) -> Result<Dropped> {
        const MAX_DROP_SCAN: usize = 4096;
        // The first address not looked at, and the first extent that had to
        // stay, or 0.
        let c = self.subvol_item(id)?.cursor.key;
        let (mut at, mut stays) = match c.offset {
            0 => (c.objectid, 0),
            first if again => (first, 0),
            first => (c.objectid, first),
        };
        let limit = self.reclaim_items_per_txn;
        let mut freed = 0usize;
        let mut scanned = 0usize;
        let mut end = false;
        let mut commit_budget = self.store.commit_budget();
        while freed < limit
            && scanned < MAX_DROP_SCAN
            && !(freed >= COMMIT_MIN_FREES && self.store.commit_is_full(&mut commit_budget)?)
        {
            let from = Key::new(at, T_EXTENT, 0);
            let Some((ek, ev)) = self.store.seek_ge(EXTENT_TREE, &from)? else {
                end = true;
                break;
            };
            scanned += 1;
            if ek.ty != T_EXTENT {
                if ek.ty < T_EXTENT && ek.objectid > at {
                    at = ek.objectid;
                } else if ek.objectid == u64::MAX {
                    end = true;
                    break;
                } else {
                    at = ek.objectid + 1;
                }
                continue;
            }
            // An item that cannot be decoded names no owner: fsck reports it.
            let item = super::super::store::ExtentItem::decode(&ek, &ev).ok();
            let what = match item.map(|i| (i, i.backref)) {
                Some((item, BackRef::Meta { owner, .. })) if owner == id => {
                    self.store.node_to_drop(ek.objectid, &item, id)?
                }
                Some((_, BackRef::Encrypted { subvol })) if subvol == id => ToDrop::Its,
                // (Plain data with this number is not its own, but damage: a file
                // of a living subvolume can have it.)
                _ => ToDrop::Plain,
            };
            let next = ek.objectid.saturating_add(ek.offset.max(1));
            // (What is used twice keeps its item: nobody knows whose it is.)
            let used = self.known_use.contains_any(ek.objectid, next);
            let may_go = match what {
                ToDrop::Plain => None,
                ToDrop::Its => Some(!used),
                ToDrop::Other => Some(!used && self.owners_are_right),
            };
            if may_go == Some(true) {
                // (The item of the subvolume, too: where it goes on.)
                if !self.store.may(Class::Freeing, &Cost::DROP) {
                    if scanned == 1 {
                        return Err(NxfsError::NoSpace);
                    }
                    break;
                }
                if item.is_some_and(|i| !i.is_node()) {
                    self.store.csum_clear(ek.objectid, ek.offset)?;
                }
                self.store.free_blocks(ek.objectid, ek.offset)?;
                freed += 1;
            } else if may_go == Some(false) && stays == 0 {
                stays = ek.objectid;
            }
            if next <= at {
                end = true;
                break;
            }
            at = next;
        }
        if !end || stays != 0 {
            self.edit_subvol(id, |sv| sv.cursor.key = Key::new(at, 0, stays))?;
            return Ok(if end { Dropped::Stays } else { Dropped::Part });
        }
        Ok(match self.forget_subvol(id)? {
            true => Dropped::All,
            false => Dropped::Part,
        })
    }

    /// Take the items of a subvolume that is gone out of the root tree, that of the
    /// subvolume last. `false`: there was no room for all of them yet.
    fn forget_subvol(&mut self, id: u64) -> Result<bool> {
        let (from, to) = (T_CRYPT_ROOT, T_CRYPT_ROOT + 1);
        let (from, to) = (Key::new(id, from, 0), Key::new(id, to, 0));
        let slots = self.store.range(ROOT_TREE, from, to, usize::MAX)?;
        let more = [T_RECEIVED, T_SUBVOL].map(|ty| Key::new(id, ty, 0));
        let mut done = 0;
        for k in slots.into_iter().map(|(k, _)| k).chain(more) {
            // (The commit changes the item of the subvolume, or removes it.)
            if !self.store.may(Class::Freeing, &Cost::ROOTS.without_new()) {
                return match done == 0 && !self.store.has_changes() {
                    true => Err(NxfsError::NoSpace),
                    false => Ok(false),
                };
            }
            done += u64::from(self.store.delete(ROOT_TREE, &k)?);
        }
        Ok(true)
    }

    /// Give back what subvolume `id`, which is being deleted, still has, in
    /// bounded transactions; then its items in the root tree go. Returns
    /// (finished, transactions used).
    #[inline(never)]
    pub(crate) fn drop_subvol_counted(&mut self, id: u64, budget: u64) -> Result<(bool, u64)> {
        let mut used = 0;
        // What a salvage left goes first (REPAIR 4).
        let mut whole = self.store.has_new_tree(id)?;
        while used < budget {
            used += 1;
            if whole {
                whole = !self.new_tree_step(id)?;
            } else if self.txn_now(Class::Freeing, |v| v.drop_plain_step(id))? {
                return Ok((true, used));
            }
        }
        Ok((false, used))
    }

    /// One transaction of it. The tree itself never changes, only the cursor in the
    /// subvolume item: what lies before it is given back.
    fn drop_plain_step(&mut self, id: u64) -> Result<bool> {
        let sv = self.subvol_item(id)?;
        if !sv.root.is_none() {
            let (mut at, limit) = (sv.cursor, self.reclaim_items_per_txn);
            if !self.store.drop_nodes(id, sv.root, &mut at, limit)? {
                self.edit_subvol(id, |sv| sv.cursor = at)?;
                return Ok(false);
            }
        }
        // (Not again, if the rest has to wait.)
        if self.forget_subvol(id)? {
            return Ok(true);
        }
        self.edit_subvol(id, |sv| sv.root = TreePtr::NONE)?;
        Ok(false)
    }

    /// Reclamation over the whole volume: orphans and tail markers of
    /// every live subvolume, then pending subvolume drops.
    #[inline(never)]
    pub(crate) fn reclaim_all(&mut self, budget: u64) -> Result<u64> {
        if self.store.in_txn() {
            return Ok(0);
        }
        let orig = self.store.selected();
        let mut done = 0;
        let mut left = budget;
        // What a snapshot shares can have no room now, but when that is gone.
        let mut short = false;
        let mut dropped = false;
        for (id, flags) in self.sound_subvols()? {
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 || left == 0 {
                continue;
            }
            if flags & SUBVOL_F_ENCRYPTED != 0 && !self.store.is_root_unlocked(id) {
                continue;
            }
            if flags & (SUBVOL_F_ENCRYPTED | SUBVOL_WORK) == 0 {
                continue; // (The flag of an encrypted one is not protected.)
            }
            // One that is being sent stays as it is until that is done.
            if self.is_subvol_pinned(id) {
                continue;
            }
            self.store.select_subvol(id)?;
            let r = self.reclaim_selected(left, id == orig, &mut short);
            self.store.select_subvol(orig)?;
            // Only the transactions actually spent count against the budget:
            // a clean subvolume costs nothing.
            let (d, spent) = r?;
            done += d;
            left = left.saturating_sub(spent);
        }
        for (id, flags) in self.sound_subvols()? {
            if left == 0 {
                break;
            }
            if flags & SUBVOL_DELETING == 0 || self.stuck.contains(&drop_key(id)) {
                continue;
            }
            let r = if flags & SUBVOL_F_ENCRYPTED != 0 {
                self.drop_encrypted_subvol_counted(id, left)
            } else {
                self.drop_subvol_counted(id, left)
            };
            let (fin, used) = match r {
                Err(NxfsError::NoSpace) if !self.store.needs_remount() => {
                    short = true;
                    (false, 1)
                }
                // Damaged: the others must not wait for it.
                Err(e) if self.cannot_be_read(e) => {
                    self.pass_over(drop_key(id));
                    (false, 1)
                }
                r => r?,
            };
            left = left.saturating_sub(used);
            if fin {
                done += 1;
                dropped = true;
            }
        }
        if short && dropped && left > 0 {
            return Ok(done + self.reclaim_all(left)?);
        }
        match short && done == 0 {
            true => Err(NxfsError::NoSpace),
            false => Ok(done),
        }
    }

    /// Mark every `SUBVOL_RECEIVING` subvolume as deleting, then drop it
    /// completely. Returns the ids of removed incomplete receives.
    #[inline(never)]
    pub(crate) fn cleanup_receiving_subvols(&mut self) -> Result<Vec<u64>> {
        let mut removed = Vec::new();
        for (id, flags) in self.sound_subvols()? {
            if flags & SUBVOL_RECEIVING == 0 {
                continue;
            }
            self.admin_txn(Class::Freeing, Cost::ROOTS.without_new(), |v| {
                v.receive_to_deleting(id)
            })?;
            self.drop_subvol_counted(id, u64::MAX)?;
            removed.push(id);
        }
        Ok(removed)
    }

    /// Mark every subvolume of an incomplete receive as deleted, in the running
    /// transaction: the reclamation drops them.
    pub(super) fn receiving_to_deleting(&mut self) -> Result<Vec<u64>> {
        let mut ids = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            if flags & SUBVOL_RECEIVING != 0 {
                self.receive_to_deleting(id)?;
                ids.push(id);
            }
        }
        Ok(ids)
    }

    pub(super) fn receive_to_deleting(&mut self, id: u64) -> Result<()> {
        if id == self.store.selected() {
            return Err(NxfsError::Invalid);
        }
        self.begin_drop(id)?;
        Ok(())
    }
}
