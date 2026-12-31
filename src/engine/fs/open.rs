// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    #[cfg(test)]
    pub(crate) fn test_enable_undo_successful_call(enabled: bool) {
        TEST_UNDO_SUCCESSFUL_CALL.with(|value| value.set(enabled));
    }

    pub fn format(dev: D, uuid: [u8; 16], hash_key: [u8; 16], now: (u64, u32)) -> Result<Self> {
        if !valid_time(now) {
            return Err(NxfsError::Invalid);
        }
        let store = Store::format(dev, uuid, hash_key, now.0)?;
        Ok(Self::wrap(store, now))
    }

    /// Format with the feature `lz4` on from the start.
    pub fn format_lz4(
        dev: D,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        now: (u64, u32),
        group_blocks: u32,
    ) -> Result<Self> {
        Self::format_features(dev, uuid, hash_key, now, group_blocks, WITH_LZ4)
    }

    /// Format with options: `WITH_LZ4`, `WITH_INLINE` (small files are put into
    /// the tree in this session) and `WITH_BASIC`. Other bits give `Invalid`.
    pub fn format_features(
        dev: D,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        now: (u64, u32),
        group_blocks: u32,
        options: u64,
    ) -> Result<Self> {
        if !valid_time(now) {
            return Err(NxfsError::Invalid);
        }
        let store = Store::format_features(dev, uuid, hash_key, now.0, group_blocks, options)?;
        let mut v = Self::wrap(store, now);
        v.inline = options & WITH_INLINE != 0;
        v.sv_basic = options & WITH_BASIC != 0;
        Ok(v)
    }

    /// Format with an explicit block-group size (validated by the store:
    /// at least `MIN_GROUP_BLOCKS`).
    pub fn format_with(
        dev: D,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        now: (u64, u32),
        group_blocks: u32,
    ) -> Result<Self> {
        if !valid_time(now) {
            return Err(NxfsError::Invalid);
        }
        let store = Store::format_with(dev, uuid, hash_key, now.0, group_blocks)?;
        Ok(Self::wrap(store, now))
    }

    // Inlined: `Store` is large by value, and an out-of-line `wrap` adds a
    // Store-sized frame to every mount (stack budget tests).
    #[inline(always)]
    pub(super) fn wrap(store: Store<D>, now: (u64, u32)) -> Self {
        Self {
            store: Box::new(store),
            io_block: Held::new(Some(zero_block()), wipe_block),
            send_failed_at: None,
            now,
            open: BTreeMap::new(),
            deferred_reclaim_errors: 0,
            stuck: BTreeSet::new(),
            dropping: BTreeSet::new(),
            owners_are_right: false,
            known_use: RangeSet::default(),
            ino_floor: BTreeMap::new(),
            lost_batch: false,
            receive_lost: false,
            reclaim_on_request: false,
            durability: Durability::PerCall,
            hash_mask: u64::MAX >> 1,
            sv_read_only: false,
            sv_last_snapshot: 0,
            sv_basic: false,
            inline: false,
            compress: false,
            random: RANDOM,
            tell_lost: None,
            creator: (0, 0),
            client_keeps_times: false,
            strip: Strip::default(),
            grouped: false,
            zcache: Held::new(None, wipe_decompressed),
            atime: AtimeMode::NoAtime,
            no_dir_atime: false,
            reclaim_items_per_txn: RECLAIM_ITEMS_PER_TXN,
            in_read_in: false,
            send_pins: Vec::new(),
            #[cfg(test)]
            atime_lookups: 0,
        }
    }

    #[inline(always)]
    pub(super) fn try_wrap_boxed(store: Box<Store<D>>, now: (u64, u32)) -> Result<Self> {
        let io_block = try_boxed_zero_block()?;
        Ok(Self {
            store,
            io_block: Held::new(Some(io_block), wipe_block),
            send_failed_at: None,
            now,
            open: BTreeMap::new(),
            deferred_reclaim_errors: 0,
            stuck: BTreeSet::new(),
            dropping: BTreeSet::new(),
            owners_are_right: false,
            known_use: RangeSet::default(),
            ino_floor: BTreeMap::new(),
            lost_batch: false,
            receive_lost: false,
            reclaim_on_request: false,
            durability: Durability::PerCall,
            hash_mask: u64::MAX >> 1,
            sv_read_only: false,
            sv_last_snapshot: 0,
            sv_basic: false,
            inline: false,
            compress: false,
            random: RANDOM,
            tell_lost: None,
            creator: (0, 0),
            client_keeps_times: false,
            strip: Strip::default(),
            grouped: false,
            zcache: Held::new(None, wipe_decompressed),
            atime: AtimeMode::NoAtime,
            no_dir_atime: false,
            reclaim_items_per_txn: RECLAIM_ITEMS_PER_TXN,
            in_read_in: false,
            send_pins: Vec::new(),
            #[cfg(test)]
            atime_lookups: 0,
        })
    }

    /// Whether `dev` belongs to a pool: its newest commit says so.
    pub fn is_pool_member(dev: &D) -> bool {
        super::super::store::is_pool_member(dev)
    }

    /// The `device_uuid` in the label of `dev`, if it has a good one.
    pub fn device_uuid(dev: &D) -> Option<[u8; 16]> {
        super::super::store::label_uuid(dev)
    }

    /// Mount; a read-write mount finishes interrupted reclamation (orphan
    /// tree) before returning.
    #[inline(never)]
    pub fn mount(dev: D, read_only: bool, now: (u64, u32)) -> Result<Self> {
        Self::mount_with(dev, read_only, now, &MountOptions::default())
    }

    /// `mount` with options: the node-cache cap is in force from
    /// the first node read, and mount-time reclamation can be deferred to
    /// later `reclaim(budget)` calls.
    #[inline(never)]
    pub fn mount_with(
        dev: D,
        read_only: bool,
        now: (u64, u32),
        opts: &MountOptions,
    ) -> Result<Self> {
        if !valid_time(now) || opts.reclaim_items_per_txn < MIN_RECLAIM_ITEMS_PER_TXN {
            return Err(NxfsError::Invalid);
        }
        let store = Store::mount_boxed_with_lz4(
            dev,
            read_only,
            opts.cache_limit,
            opts.cache_bytes.unwrap_or(usize::MAX),
            opts.compress,
        )?;
        let mut v = Self::try_wrap_boxed(store, now)?;
        v.finish_mount(opts)?;
        Ok(v)
    }

    /// The part of `mount_with` after the store is open, out of line so
    /// its callees' frames do not add to the caller's.
    #[inline(never)]
    pub(super) fn finish_mount(&mut self, opts: &MountOptions) -> Result<()> {
        let v = self;
        v.inline = opts.inline_data;
        v.compress = opts.compress;
        v.random = opts.random;
        v.set_bitmap_bytes(opts.bitmap_bytes);
        v.start_session();
        // Select the default subvolume.
        v.select_default()?;
        v.reclaim_on_request = opts.reclaim_on_request;
        v.store.set_locality(opts.locality);
        v.store.discards = opts.discards;
        v.atime = opts.atime;
        v.no_dir_atime = opts.no_dir_atime;
        v.reclaim_items_per_txn = opts.reclaim_items_per_txn;
        if !opts.defer_reclaim && !opts.reclaim_on_request {
            v.mount_reclaim();
        }
        Ok(())
    }

    /// A session that writes gets its number (FORMAT 3.1). It has to differ from
    /// others, not to be secret: without random numbers the time must do.
    fn start_session(&mut self) {
        if !self.store.is_read_only() {
            let (extra, n) = self.session_bytes();
            self.store.start_session(self.now, &extra[..n]);
        }
    }

    fn session_bytes(&self) -> ([u8; 32], usize) {
        let mut extra = [0; 32];
        let n = if self.random_bytes(&mut extra).is_ok() {
            32
        } else {
            0
        };
        (extra, n)
    }

    /// For `repair`: see `Store::go_on_from_second_ring`.
    pub(super) fn go_on_from_second_ring(&mut self) -> Result<()> {
        let (extra, n) = self.session_bytes();
        self.store.go_on_from_second_ring(self.now, &extra[..n])
    }

    fn can_write_atime(&self) -> bool {
        !self.is_read_only() && !self.in_read_in && !self.lost_batch && !self.store.needs_remount()
    }

    /// The policy and mutability allow an atime update at all (no lookup).
    fn atime_may_update(&self, is_dir: bool, now: (u64, u32)) -> bool {
        self.atime != AtimeMode::NoAtime
            && !(is_dir && self.no_dir_atime)
            && self.can_write_atime()
            && valid_time(now)
    }

    /// Whether a read of `r` now would update its atime (`touch_atime`
    /// would write it). Shared readers report it, and the caller runs
    /// `touch_atime` with exclusive access.
    /// `now` is the caller's clock: shared readers cannot refresh the
    /// volume's (`set_now` needs exclusive access).
    pub fn atime_due(&self, r: InodeRef, is_dir: bool, now: (u64, u32)) -> Result<bool> {
        if !self.atime_may_update(is_dir, now) {
            return Ok(false);
        }
        let i = self.checked(r)?;
        Ok(should_update_atime(
            self.atime,
            self.no_dir_atime,
            is_dir,
            &i,
            now,
        ))
    }

    /// Update the atime of `r` if policy says a read now should (what the
    /// `&mut` reads do after reading). For callers of the shared reads
    /// that were told atime is due. `NoSpace` and `Io` are not errors.
    pub fn update_atime(&mut self, r: InodeRef, is_dir: bool) -> Result<bool> {
        self.touch_atime(r, is_dir)
    }

    /// Update `atime` on disk when configured policy and mutability allow it.
    /// The read is done by then: that its time cannot be written (`NoSpace`,
    /// `Io`) does not make it fail.
    /// With `NoAtime` (the default) it returns before any lookup, so a read
    /// costs nothing extra and cannot fail here after its data is copied.
    pub(super) fn touch_atime(&mut self, r: InodeRef, is_dir: bool) -> Result<bool> {
        if !self.atime_may_update(is_dir, self.now) {
            return Ok(false);
        }
        #[cfg(test)]
        {
            self.atime_lookups += 1;
        }
        let i = self.checked(r)?;
        if !should_update_atime(self.atime, self.no_dir_atime, is_dir, &i, self.now) {
            return Ok(false);
        }
        let res = self.txn(Class::Adding, Cost::INODE, |v| {
            let mut cur = v.checked(r)?;
            if !should_update_atime(v.atime, v.no_dir_atime, is_dir, &cur, v.now) {
                return Ok(false);
            }
            cur.atime = v.now;
            v.put_inode(r.ino, &mut cur)?;
            Ok(true)
        });
        match res {
            Ok(updated) => Ok(updated),
            Err(NxfsError::NoSpace | NxfsError::NoMem | NxfsError::Io) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn into_dev(self) -> D {
        self.store.into_dev()
    }

    /// Set the node-cache capacity of this mounted volume, in nodes. The cap counts nodes, not bytes: a cached node takes at most
    /// about 9 KiB of heap, so the cache alone stays under about `n` × 9 KiB
    /// (`set_cache_bytes` bounds it in bytes); the running transaction's
    /// nodes are extra (`docs/API.md` 7). A
    /// smaller cap means more reads from the device. 0 disables the cache.
    /// The default is `store::CACHE_LIMIT` (4,096). It can be set at any
    /// time after mount.
    pub fn set_cache_limit(&mut self, n: usize) {
        self.store.set_cache_limit(n);
    }

    /// Bound the node cache in heap bytes (`None`: no byte limit), as
    /// `Node::heap_bytes` accounts them: whichever of this and the node cap
    /// is reached first evicts, so the cache never holds more than `n`
    /// bytes, for any on-disk state. Takes effect at once.
    pub fn set_cache_bytes(&mut self, n: Option<usize>) {
        self.store.set_cache_bytes(n.unwrap_or(usize::MAX));
    }

    /// See `MountOptions::bitmap_bytes`.
    pub fn set_bitmap_bytes(&mut self, n: Option<usize>) {
        self.store.set_bitmap_bytes(n.unwrap_or(usize::MAX));
    }

    /// Heap bytes the node cache holds now.
    pub fn cache_bytes(&self) -> usize {
        self.store.cache_bytes()
    }

    /// Clean nodes currently held in the node cache.
    pub fn cache_nodes(&self) -> usize {
        self.store.cache_nodes()
    }

    /// Evict up to `nr` clean cached nodes without allocating or doing I/O.
    /// Dirty nodes in an open transaction are not affected. Returns how many
    /// nodes were evicted.
    pub fn shrink_cache(&mut self, nr: usize) -> usize {
        self.store.shrink_cache(nr)
    }

    /// Configured item budget per internal reclamation transaction.
    pub fn reclaim_items_per_txn(&self) -> usize {
        self.reclaim_items_per_txn
    }

    /// Set the item budget per internal reclamation transaction (at least
    /// [`MIN_RECLAIM_ITEMS_PER_TXN`], default [`RECLAIM_ITEMS_PER_TXN`]).
    pub fn set_reclaim_items_per_txn(&mut self, items: usize) -> Result<()> {
        if items < MIN_RECLAIM_ITEMS_PER_TXN {
            return Err(NxfsError::Invalid);
        }
        self.reclaim_items_per_txn = items;
        Ok(())
    }

    /// Let a reclamation transaction also end when it may take `blocks` new
    /// blocks until it is committed (`settle_limit`): for more items than
    /// usual, which can each change a leaf that a snapshot shares.
    /// `None` (the default): only the items count. A volume with a small node
    /// cache has a tighter bound of its own.
    pub fn set_reclaim_blocks_per_txn(&mut self, blocks: Option<usize>) {
        self.store.commit_blocks = blocks;
    }

    /// Set the caller-supplied clock.
    pub fn set_now(&mut self, t: (u64, u32)) -> Result<()> {
        if !valid_time(t) {
            return Err(NxfsError::Invalid);
        }
        self.now = t;
        Ok(())
    }

    pub fn now(&self) -> (u64, u32) {
        self.now
    }

    /// Configured access-time policy for this mounted volume.
    pub fn atime_mode(&self) -> AtimeMode {
        self.atime
    }

    /// Update the access-time policy for this mounted volume.
    pub fn set_atime_mode(&mut self, mode: AtimeMode, no_dir_atime: bool) {
        self.atime = mode;
        self.no_dir_atime = no_dir_atime;
    }

    /// Toggle reclamation-on-request mode (used when remounting RW).
    pub fn set_reclaim_on_request(&mut self, on: bool) {
        self.reclaim_on_request = on;
    }

    /// True after an I/O error left the commit outcome unknown: writes are
    /// refused until the volume is mounted again.
    pub fn needs_remount(&self) -> bool {
        self.store.needs_remount()
    }

    /// True when changes that were reported as done may be lost: a commit
    /// failed. Until the volume is mounted again, `sync` and `fsync` fail and
    /// changes are refused.
    pub fn changes_lost(&self) -> bool {
        self.lost_batch || self.store.needs_remount()
    }

    /// Whether inode `ino`, which is not there, may be one that was reported as
    /// made and then lost: its number is given again after the next mount.
    /// Otherwise it was deleted.
    pub fn may_be_lost(&self, ino: u64) -> bool {
        // (Unreadable: nobody can say.)
        self.changes_lost() && self.next_ino().is_none_or(|next| ino >= next)
    }

    /// The number of the next inode to be made here.
    pub(super) fn next_ino(&self) -> Option<u64> {
        let sv = self.store.selected();
        if !self.store.is_encrypted_tree(sv) {
            return Some(self.subvol_item_shared(sv).ok()?.next_ino);
        }
        let key = Key::new(0, T_CRYPT_META, 0);
        let v = self.store.get_shared(SV, &key).ok()??;
        Some(CryptMetaItem::decode(&v).ok()?.next_ino)
    }

    /// Whether an inode has an open handle.
    pub fn is_open(&self, r: InodeRef) -> bool {
        self.open.get(&r.ino).is_some_and(|o| o.0 == r.generation)
    }

    /// The kernel module's name for `changes_lost`.
    pub fn is_aborted(&self) -> bool {
        self.changes_lost()
    }

    /// Switch this mounted volume between read-write and read-only.
    ///
    /// - RW -> RO commits any open batch and writes a clean slot (unless
    ///   already aborted, in which case uncommitted state is discarded and
    ///   the volume transitions to read-only without further I/O).
    /// - RO -> RW refuses aborted volumes (`Io`), read-only subvolumes, and
    ///   structurally read-only mounts (`ReadOnly`); otherwise heals backup
    ///   labels and protects older ring slots before accepting writes.
    pub fn remount(&mut self, read_only: bool, now: (u64, u32)) -> Result<()> {
        if !valid_time(now) {
            return Err(NxfsError::Invalid);
        }
        self.now = now;
        if read_only {
            if !self.store.is_read_only() {
                if self.changes_lost() {
                    if self.store.in_txn() {
                        self.store.abort();
                    }
                    self.store.remount_ro()?;
                } else {
                    self.commit_batch()?;
                    self.store.mark_clean(self.now)?;
                    self.store.remount_ro()?;
                }
            }
            Ok(())
        } else {
            if self.changes_lost() {
                return Err(NxfsError::Io);
            }
            if self.sv_read_only {
                return Err(NxfsError::ReadOnly);
            }
            let writable = !self.store.is_read_only();
            let (extra, n) = self.session_bytes();
            self.store.remount_rw(self.now, &extra[..n])?;
            if writable {
                return Ok(()); // nothing to do, perhaps with an open batch
            }
            if let Err(e) = self.remember_strangers() {
                // (Nothing else may be written before: it can be tried again.)
                self.store.remount_ro()?;
                return Err(e);
            }
            if self.store.needs_remount() {
                return Err(NxfsError::Io);
            }
            if !self.reclaim_on_request {
                self.mount_reclaim();
                if self.store.needs_remount() {
                    return Err(NxfsError::Io);
                }
            }
            Ok(())
        }
    }

    /// True when a batched transaction holds uncommitted calls.
    pub fn batch_pending(&self) -> bool {
        self.store.in_txn()
    }

    /// Pin a subvolume in memory so [`Self::delete_subvol`] refuses to delete
    /// it while a [`crate::engine::send::SendCursor`] is live.
    pub(crate) fn pin_subvol(&mut self, id: u64) {
        if let Some((_, count)) = self.send_pins.iter_mut().find(|(sid, _)| *sid == id) {
            *count = count.saturating_add(1);
        } else {
            self.send_pins.push((id, 1));
        }
    }

    /// Release one in-memory subvolume pin acquired by [`Self::pin_subvol`].
    pub(crate) fn unpin_subvol(&mut self, id: u64) {
        if let Some(pos) = self.send_pins.iter().position(|(sid, _)| *sid == id) {
            if self.send_pins[pos].1 <= 1 {
                self.send_pins.swap_remove(pos);
            } else {
                self.send_pins[pos].1 -= 1;
            }
        }
    }

    /// True while at least one live [`crate::engine::send::SendCursor`] pins
    /// subvolume `id` (as snapshot or parent).
    pub fn is_subvol_pinned(&self, id: u64) -> bool {
        self.send_pins
            .iter()
            .any(|&(sid, count)| sid == id && count > 0)
    }

    pub fn root(&mut self) -> Result<InodeRef> {
        if !self.is_any_selected() {
            return Err(NxfsError::NoDefaultSubvolume);
        }
        let i = self.inode(ROOT_INO)?;
        if !i.is_dir() {
            return Err(NxfsError::Corrupted);
        }
        Ok(InodeRef {
            ino: ROOT_INO,
            generation: i.generation,
        })
    }
}
