// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! A volume on several devices (`POOLS.md`).

use super::*;
use crate::engine::pool::{Member, Pool, PoolError, PoolOptions, PoolShape};
use crate::format::items::device::{GoneMut, GoneRef};
use crate::format::pool_choice::Known;
use crate::format::registry::GONE;

/// So many removed or replaced devices are remembered.
const MOST_GONE: usize = 64;

/// A device that is no member any more, or never was one.
pub(super) struct Gone {
    pub uuid: [u8; 16],
    pub number: u16,
    pub known: Known,
}

impl<M: BlockDevice> Volume<Pool<M>> {
    /// Format a pool; the members get their numbers in the order of `devs`. `options`
    /// as for `format_features`, but for `WITH_BASIC`: `BasicSubvolume`.
    pub fn format_pool(
        devs: Vec<M>,
        shape: &PoolShape,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        now: (u64, u32),
        options: u64,
    ) -> Result<Self> {
        if !valid_time(now) {
            return Err(NxfsError::Invalid);
        }
        let store = Store::format_pool(devs, shape, uuid, hash_key, now.0, options)?;
        let mut v = Self::wrap(store, now);
        v.inline = options & WITH_INLINE != 0;
        Ok(v)
    }

    /// Mount a pool from the devices that are here, in any order.
    pub fn mount_pool(
        devs: Vec<M>,
        read_only: bool,
        now: (u64, u32),
    ) -> core::result::Result<Self, PoolError> {
        let pool = PoolOptions {
            read_only,
            ..PoolOptions::default()
        };
        Self::mount_pool_with(devs, now, &MountOptions::default(), &pool)
    }

    pub fn mount_pool_with(
        devs: Vec<M>,
        now: (u64, u32),
        opts: &MountOptions,
        pool: &PoolOptions,
    ) -> core::result::Result<Self, PoolError> {
        if !valid_time(now) || opts.reclaim_items_per_txn < MIN_RECLAIM_ITEMS_PER_TXN {
            return Err(NxfsError::Invalid.into());
        }
        let dev = Pool::open(devs, pool)?;
        let store = Store::mount_boxed_with_lz4(
            dev,
            pool.read_only,
            opts.cache_limit,
            opts.cache_bytes.unwrap_or(usize::MAX),
            opts.compress,
        )?;
        let mut v = Self::try_wrap_boxed(store, now)?;
        v.store.discards = opts.discards; // (the next call can commit)
        v.remember_strangers()?;
        v.finish_mount(opts)?;
        Ok(v)
    }

    /// The members, in the order of their numbers.
    pub fn members(&self) -> &[Member<M>] {
        &self.store.dev.members
    }

    pub fn pool(&self) -> &Pool<M> {
        &self.store.dev
    }

    /// `told` is called with the number of each member that fails from now on, at that
    /// moment.
    pub fn on_member_failed(&mut self, told: fn(u16)) {
        self.store.dev.on_member_failed = Some(told);
    }

    /// All devices that were given, in no order.
    pub fn into_devices(self) -> Vec<M> {
        self.into_dev().into_devices()
    }
}

impl<D: BlockDevice> Volume<D> {
    /// Devices that are explained only for now get a `GONE` item, each in a commit of
    /// its own, before anything else (POOLS 5, "What is known only for now").
    pub(super) fn remember_strangers(&mut self) -> Result<()> {
        if self.is_read_only() || self.store.needs_remount() {
            return Ok(());
        }
        while let Some(s) = self.store.dev.pool().and_then(|p| p.stranger()) {
            let time = self.now.0 as i64;
            let known = Known {
                given_up: s.given_up,
                ..Known::default()
            };
            let gone = Gone {
                uuid: s.uuid,
                number: s.number,
                known,
            };
            let done = self
                .store
                .change_device_tree(self.now, &|store| remember(store, &gone, time));
            match done {
                Ok(()) => {}
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(_) => {
                    // They would be asked about again, after something was reported.
                    self.store.not_renewed();
                    return Ok(());
                }
            }
            if let Some(p) = self.store.dev.pool_mut() {
                p.stranger_known();
            }
        }
        Ok(())
    }
}

/// Write down that `s` is not a member, and what it can have.
pub(super) fn remember<D: BlockDevice>(store: &mut Store<D>, s: &Gone, time: i64) -> Result<()> {
    let first = GoneRef::key(&s.uuid, s.number.into());
    let (from, to) = (Key::new(0, GONE, 0), Key::new(u64::MAX, GONE, u64::MAX));
    let mut old = Vec::new();
    let mut known = None;
    for (k, v) in store.range(DEVICE_TREE, Key::MIN, to, usize::MAX)? {
        if k < from || k.ty != GONE {
            continue;
        }
        let g = GoneRef::over(&v)?;
        if g.device_uuid() == s.uuid {
            known = Some((k, v));
        } else {
            old.push((g.time(), k));
        }
    }
    // (One that is there keeps what it says otherwise.)
    let (key, mut item) = match known {
        Some(known) => known,
        None => {
            let mut v = GoneRef::blank();
            GoneMut::over(&mut v)?.set_device_uuid(s.uuid);
            (Key::new(first.objectid, first.ty, first.offset), v.to_vec())
        }
    };
    let mut g = GoneMut::over(&mut item)?;
    g.set_time(time).set_given_up(s.known.given_up);
    if s.known.base_id != 0 {
        g.set_base_id(s.known.base_id)
            .set_base_parent(s.known.base_parent)
            .set_base_trees(s.known.base_trees)
            .set_base_parent_trees(s.known.base_parent_trees);
    }
    if s.known.cursor_slot != 0 {
        g.set_cursor_slot(s.known.cursor_slot);
    }
    store.insert(DEVICE_TREE, key, &item)?;
    old.sort_unstable();
    let most = MOST_GONE - 1;
    for &(_, k) in old.iter().take(old.len().saturating_sub(most)) {
        store.delete(DEVICE_TREE, &k)?;
    }
    Ok(())
}
