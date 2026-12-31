// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Making a volume (FORMAT 2, "Order when formatting", and 3.1, "Values after
//! formatting").

use super::groups::bitmap_blocks;
use super::*;
use crate::engine::pool::{Pool, PoolHooks, PoolShape};
use crate::format::registry::{
    GROUP_MIXED, GROUP_SYSTEM, LZ4_FEATURE, POOL_FEATURE, RAIDZ_FEATURE,
};
use crate::format::slot::{new_slot, subvol_uuid};

impl<D: BlockDevice> Store<D> {
    pub fn format(dev: D, uuid: [u8; 16], hash_key: [u8; 16], time: u64) -> Result<Self> {
        Self::format_features(dev, uuid, hash_key, time, DEFAULT_GROUP_BLOCKS, 0)
    }

    /// Format with an explicit block-group size.
    pub fn format_with(
        dev: D,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        time: u64,
        group_blocks: u32,
    ) -> Result<Self> {
        Self::format_features(dev, uuid, hash_key, time, group_blocks, 0)
    }

    /// Format with options (`WITH_LZ4`, `WITH_INLINE`, `WITH_BASIC`). `uuid` and
    /// `hash_key`, the key for the names in the first subvolume, are random numbers of the caller.
    pub fn format_features(
        mut dev: D,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        time: u64,
        group_blocks: u32,
        options: u64,
    ) -> Result<Self> {
        let total = dev.total_blocks();
        check_options(&uuid, group_blocks, options)?;
        if !(MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&total) {
            return Err(NxfsError::Invalid);
        }
        let half = |b: &[u8]| get_u64(b, 0);
        let label = Label {
            volume_uuid: uuid,
            // New each time a device is formatted, for both of these are.
            device_uuid: subvol_uuid(
                half(&uuid),
                half(&uuid[8..]),
                half(&hash_key),
                half(&hash_key[8..]),
            ),
            device_id: 0,
            format_blocks: total,
            format_time: time as i64,
            block_group_blocks: group_blocks,
        };
        Self::clear_device(&mut dev)?;
        let reserve = reserve_for(total - TAIL_BLOCKS - FIRST_DATA_BLOCK);
        let mut s = Self::new_volume(dev, label, total, reserve, options)?;
        s.start_session((time, 0), &[]);
        s.bootstrap(time, hash_key, options & WITH_BASIC != 0)?;
        // Labels last: before this nothing can be mounted.
        for b in label_blocks(total) {
            let r = s.dev.write_block(b, &s.label.encode(b));
            r.map_err(device_error)?;
        }
        s.dev.flush().map_err(device_error)?;
        Ok(s)
    }

    /// A store without trees yet.
    fn new_volume(dev: D, label: Label, total: u64, reserve: u64, options: u64) -> Result<Self> {
        let nc = NodeCache::new(CACHE_LIMIT, usize::MAX);
        let uuid = label.volume_uuid;
        let mut s = *Self::try_alloc_store(dev, label, nc)?;
        s.committed = CommitSlot {
            total_blocks: total,
            reserve_blocks: reserve,
            next_subvol_id: FIRST_SUBVOL + 1,
            public_uuid: uuid,
            ..CommitSlot::default()
        };
        if options & WITH_LZ4 != 0 {
            s.committed.incompat.insert(LZ4_FEATURE.bit);
        }
        s.slot_bytes = new_slot(uuid);
        Ok(s)
    }

    /// Destroy any older volume before a block of the data region is written, which
    /// it may still need. Blocks 0 to 15 are not ours.
    fn clear_device(dev: &mut D) -> Result<()> {
        let total = dev.total_blocks();
        let zero = try_boxed_zero_block()?;
        // First what makes it mountable, so that it never is with some of it gone.
        for blocks in [
            [
                LABEL_AREA..LABEL_AREA + 1,
                48..49,
                total - TAIL_BLOCKS..total - TAIL_BLOCKS + 1,
            ],
            [
                LABEL_AREA..FIRST_DATA_BLOCK,
                total - TAIL_BLOCKS..total,
                0..0,
            ],
        ] {
            for b in blocks.into_iter().flatten() {
                dev.write_block(b, &zero).map_err(device_error)?;
            }
            dev.flush().map_err(device_error)?;
        }
        Ok(())
    }

    /// The first commit: the initial trees, with a bump allocator, and all groups.
    fn bootstrap(&mut self, time: u64, hash_key: [u8; 16], basic: bool) -> Result<()> {
        let tgen = 1u64;
        // Fixed initial nodes, each behind the bitmaps at the beginning of a group.
        let chunks = self.all_chunks();
        let groups: Vec<(u64, u64, u8)> = if self.is_pool() {
            let all = chunks.iter();
            all.map(|c| (c.logical, c.len, c.group_kind())).collect()
        } else {
            let all = self.expected_groups().into_iter();
            all.map(|(start, len)| (start, len, GROUP_MIXED)).collect()
        };
        let free_from = |system: bool| {
            let mut all = groups.iter();
            let g = all.find(|g| (g.2 == GROUP_SYSTEM) == system)?;
            Some(g.0.max(FIRST_DATA_BLOCK) + 2 * bitmap_blocks(self.group_size()))
        };
        let base = free_from(false).ok_or(NxfsError::Invalid)?;
        let mut places: Vec<(u64, u64)> = (base..).zip(FIRST_TREES).collect();
        let first_free = base + places.len() as u64;
        if let Some(b) = free_from(true) {
            places.push((b, DEVICE_TREE));
        }
        let mut dirty = BTreeMap::new();
        let mut roots = BTreeMap::new();
        let mut allocated = RangeSet::default();
        let mut kind_used: PerKind = [0; 5];
        for &(b, t) in &places {
            dirty.insert(b, DirtyNode::new(Node::new_leaf(t, Key::MIN, None)));
            roots.insert(t, TreePtr::open(b, tgen, 0, NODE_PLAIN));
            allocated.insert(b, 1);
            kind_used[self.zones.counts_as(b)] += 1;
        }
        // Nothing is "loaded": settle records every root item.
        let loaded_roots = BTreeMap::new();
        self.txn = Some(try_box(Txn {
            tgen,
            roots: roots.into(),
            loaded_roots: loaded_roots.into(),
            dirty: dirty.into(),
            work: false,
            pending_alloc: Vec::new(),
            pending_alloc_index: PendingAllocIndex::default(),
            pending_free: Vec::new(),
            cuts: 0,
            allocated: allocated.into(),
            pinned: Default::default(),
            used: places.len() as u64,
            kind_used,
            kind_pinned: [0; 5],
            counts: TreeCounts {
                nodes: [1, 1, 1, 1, 0, u64::from(self.is_pool())],
                extents: 1,
                ..TreeCounts::default()
            },
            poisoned: false,
            ref_delta: Default::default(),
            folded: Vec::new(),
            zone_mode: MODE_META,
            next_subvol: FIRST_SUBVOL + 1,
            meta_cursor: first_free,
            data_cursor: first_free,
            new_chunks: Vec::new(),
            known: Default::default(),
            undo: None,
        })?);
        // Contents written directly into the empty leaves (no allocation).
        let put_item = |s: &mut Self, tree: u64, k: Key, v: Vec<u8>| -> Result<()> {
            let place = places.iter().find(|p| p.1 == tree);
            let b = place.ok_or(NxfsError::Invalid)?.0;
            let mut dn = s.take_dirty(b)?;
            if let Body::Leaf(items) = &mut dn.node.body {
                let i = match items.binary_search_by(|(x, _)| x.cmp(&k)) {
                    Ok(i) | Err(i) => i,
                };
                items.insert(i, (k, v));
            }
            s.put_dirty(b, dn)
        };
        // (Only the last one can be shared later.)
        let node = ExtentItem {
            refcount: 1,
            flags: EXT_META,
            generation: tgen,
            backref: BackRef::Meta {
                owner: FIRST_SUBVOL,
                level: 0,
            },
            crc: 0,
        };
        let key = Key::new(first_free - 1, T_EXTENT, 1);
        put_item(self, EXTENT_TREE, key, node.encode())?;
        // Root directory inode of the first subvolume.
        let root_inode = super::super::fs::InodeItem::new_dir(tgen, 0o755, (time, 0));
        let key = Key::new(ROOT_INO, T_INODE, 0);
        put_item(self, FIRST_SUBVOL, key, root_inode.encode())?;
        // Subvolume item fields beyond the root pointer.
        let mut sv = super::super::fs::SubvolItem::first(FIRST_FREE_INO, time, hash_key);
        sv.uuid = subvol_uuid(self.session_id, 0, tgen, FIRST_SUBVOL);
        if basic {
            sv.flags |= super::super::fs::SUBVOL_BASIC;
        }
        let key = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
        put_item(self, ROOT_TREE, key, sv.encode())?;
        for c in &chunks {
            put_item(self, DEVICE_TREE, c.key(), c.encode())?;
        }
        for (start, len, kind) in groups {
            self.make_group(start, len, kind, None)?;
        }
        self.commit((time, 0))?;
        self.select_subvol(FIRST_SUBVOL)
    }
}

impl<D: BlockDevice> Store<Pool<D>> {
    /// Format a pool; the members get their numbers in the order of `devs`.
    pub fn format_pool(
        devs: Vec<D>,
        shape: &PoolShape,
        uuid: [u8; 16],
        hash_key: [u8; 16],
        time: u64,
        options: u64,
    ) -> Result<Self> {
        check_options(&uuid, shape.group_blocks, options)?;
        if options & WITH_BASIC != 0 {
            return Err(NxfsError::BasicSubvolume);
        }
        let mut pool = Pool::new(devs, shape, uuid, hash_key, time)?;
        let members = pool.members.len();
        for m in 0..members {
            pool.clear_member(m)?;
        }
        let (label, chunks) = (pool.label(), pool.chunk_list());
        // (The first chunk that is not for the device tree is not a big one.)
        let first = chunks.iter().filter(|c| c.group_kind() != GROUP_SYSTEM);
        let first = first.map(|c| c.len).sum::<u64>();
        let reserve = reserve_for(first + pool.growable()).min(first / 8);
        let mut s = Self::new_volume(pool, label, POOL_TOTAL_BLOCKS, reserve, options)?;
        s.committed.incompat.insert(POOL_FEATURE.bit);
        if profile_parity(shape.data).is_some() {
            s.committed.incompat.insert(RAIDZ_FEATURE.bit);
        }
        s.zones = Zones::new(&chunks, &RangeSet::default(), s.data_end());
        s.pool_chunks = chunks;
        s.start_session((time, 0), &[]);
        s.bootstrap(time, hash_key, false)?;
        // Labels last: before this nothing can be mounted.
        for m in 0..members {
            s.dev.label_member(m, time)?;
        }
        Ok(s)
    }
}

/// The trees of a new volume, apart from the device tree.
const FIRST_TREES: [u64; 5] = [ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE, FIRST_SUBVOL];

fn check_options(uuid: &[u8; 16], group_blocks: u32, options: u64) -> Result<()> {
    if options & !(WITH_LZ4 | WITH_INLINE | WITH_BASIC) != 0
        || *uuid == [0; 16]
        || !(MIN_GROUP_BLOCKS..=DEFAULT_GROUP_BLOCKS).contains(&group_blocks)
        || !group_blocks.is_power_of_two()
    {
        return Err(NxfsError::Invalid);
    }
    Ok(())
}

/// Where the blocks that belong to the volume begin.
const LABEL_AREA: u64 = 16;
