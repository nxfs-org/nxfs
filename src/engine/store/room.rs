// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::commit::SLOT_TREES;
use super::limit::{Shape, levels, new_nodes, new_nodes_joined};
use super::*;

#[cfg(test)]
thread_local! {
    /// The running call can take more than it said first: it asks again.
    pub(crate) static TEST_COSTS_MORE: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// The n-th allocation from now on finds no space (0: all do).
    pub(crate) static TEST_NO_SPACE_IN: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// Space for data is there only in pieces of at most so many blocks. The second
    /// number is how many attempts may find none (0: not in use); one more is a loop
    /// that would not end.
    pub(crate) static TEST_DATA_PIECES: core::cell::Cell<(u64, usize)> =
        const { core::cell::Cell::new((0, 0)) };
    /// No leaf of a subvolume can be divided, and all are full: an item can change, but
    /// there is no space for another one.
    pub(crate) static TEST_NO_NEW_ITEMS: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

/// Nodes of the volume's own tree `tree`.
fn nodes_of(counts: &TreeCounts, tree: u64) -> u64 {
    let mut counts = *counts;
    counts.of(tree).map_or(0, |n| *n)
}

/// What the commit of the running transaction still changes, as far as it is
/// known: items of the extent tree and the root tree, and how many of them are
/// new.
#[derive(Clone, Copy, Default)]
struct Pending {
    extents: u64,
    new_extents: u64,
    roots: u64,
    new_roots: u64,
}

/// Blocks that must be free for a change, and what stays then.
struct Need {
    meta: u64,
    after: Shape,
}

impl<D: BlockDevice> Store<D> {
    /// Usable capacity per kind (single device: all mixed).
    pub(super) fn caps(&self) -> PerKind {
        self.zones
            .caps
            .unwrap_or_else(|| [self.capacity(), 0, 0, 0, 0])
    }

    /// Blocks that the running transaction can still have for allocation `mode`.
    /// What it has freed is not among them, but what is held back for older
    /// commits is: that is given up when space is short.
    pub(super) fn room(&self, mode: usize) -> u64 {
        let caps = self.caps();
        let (used, pinned) = match &self.txn {
            Some(t) => (t.kind_used, t.kind_pinned),
            None => (self.kind_used, [0; 5]),
        };
        let of = |blocks: &PerKind| -> u64 { mode_kinds(mode).iter().map(|&k| blocks[k]).sum() };
        of(&caps)
            .saturating_sub(of(&used))
            .saturating_sub(of(&pinned))
    }

    /// What an ordinary change leaves, and what one more group costs (SPACE 5.2).
    pub(super) fn floor_with_group(&self) -> u64 {
        let after = self.need(&Cost::NONE, false).after;
        self.floor(Class::Adding, &after)
            .saturating_add(self.cost_of_group())
    }

    /// The nodes of the group tree, one that splits, and the bitmaps.
    fn cost_of_group(&self) -> u64 {
        nodes_of(self.counts_now(), GROUP_TREE) + self.levels_of(GROUP_TREE) + 1 + 16
    }

    fn counts_now(&self) -> &TreeCounts {
        let t = self.txn.as_ref();
        t.map_or(&self.committed.counts, |t| &t.counts)
    }

    /// The levels of `tree` now, 0 if there is none yet. (A root with one child
    /// counts: that is one too many, never one too few.)
    fn levels_of(&self, tree: u64) -> u64 {
        if tree == CSUM_TREE && nodes_of(self.counts_now(), tree) == 0 {
            return 0;
        }
        match self.root_ptr(tree) {
            Ok((p, _)) => u64::from(p.level) + 1,
            Err(NxfsError::NotFound) => 0,
            // The call will say what is wrong.
            Err(_) => 1,
        }
    }

    fn pending(&self) -> Pending {
        let Some(t) = &self.txn else {
            return Pending::default();
        };
        let new = t.pending_alloc.len() as u64 + t.cuts;
        let mut p = Pending {
            extents: new + (t.pending_free.len() + t.ref_delta.len()) as u64,
            new_extents: new,
            ..Pending::default()
        };
        for (tree, root) in &t.roots {
            // (That of a tag tree is in a node that is copied already.)
            if SLOT_TREES.contains(tree) || is_tag_tree_id(*tree) {
                continue;
            }
            let old = t.loaded_roots.get(tree);
            p.roots += u64::from(old != Some(root));
            p.new_roots += u64::from(old.is_none());
        }
        p
    }

    /// The most blocks that a commit with the changes `p` allocates for the
    /// extent tree, the pointers to roots and the bitmaps (SPACE 3).
    fn limit_of(&self, p: Pending) -> u64 {
        let counts = self.counts_now();
        let nodes = |tree| nodes_of(counts, tree);
        let extent = new_nodes_joined(
            self.levels_of(EXTENT_TREE),
            nodes(EXTENT_TREE),
            p.extents,
            p.new_extents,
        );
        let root = new_nodes(
            self.levels_of(ROOT_TREE),
            Some(nodes(ROOT_TREE)),
            p.roots,
            p.new_roots,
        );
        extent
            .saturating_add(root)
            .saturating_add(nodes(GROUP_TREE))
    }

    /// The most blocks that the commit of the running transaction still allocates.
    /// Everything else is changed in the calls.
    pub(super) fn settle_limit(&self) -> u64 {
        self.limit_of(self.pending())
    }

    /// Whether the selected subvolume can share nodes with another one.
    fn may_share(&self) -> bool {
        let key = Key::new(self.selected, T_SUBVOL, 0);
        self.get_with_shared(ROOT_TREE, &key, |v| {
            let v = v.ok_or(NxfsError::Corrupted)?;
            Ok(crate::format::items::subvol::SubvolRef::parse(v)?.last_snapshot())
        }) != Ok(0)
    }

    /// Whether a node on the path to `key` in the selected subvolume is shared.
    pub(crate) fn path_is_shared(&mut self, key: &Key) -> Result<bool> {
        if !self.may_share() {
            return Ok(false);
        }
        let tree = self.selected;
        let root = self.root_of(tree)?;
        let mut exp = self.root_expect_for(tree, root)?;
        loop {
            let new = self
                .txn
                .as_ref()
                .is_some_and(|t| t.dirty.contains_key(&exp.block));
            if !new && self.refcount(exp.block)? > 1 {
                return Ok(true);
            }
            let child = self.with_node(&exp, |n| {
                if n.is_leaf() {
                    return Ok(None);
                }
                Self::child_expect(n, Self::child_index(n, key)).map(Some)
            })?;
            match child {
                Some(e) => exp = e,
                None => return Ok(false),
            }
        }
    }

    /// `cost` with `unshared` if no snapshot of the selected subvolume was taken.
    fn known(&self, cost: &Cost) -> Cost {
        Cost {
            unshared: cost.unshared || !self.may_share(),
            ..*cost
        }
    }

    /// What must be free for a change that costs `cost`, together with what the
    /// running transaction has changed already (SPACE 3 and 4). `joins`: also if
    /// it joins each node it copies with old neighbours. The paths count as shared
    /// if `cost` does not say that they are not (`known`).
    fn need(&self, cost: &Cost, joins: bool) -> Need {
        let encrypted = self.is_encrypted_tree(self.selected);
        let subvol = self.levels_of(self.selected);
        let (tags, new_tags) = if encrypted {
            (cost.tags, cost.new_tags)
        } else {
            (0, 0)
        };
        let tag_levels = if encrypted {
            self.levels_of(tag_tree_id(self.selected))
        } else {
            0
        };
        let changes_subvol = cost.items + tags > 0;
        // (An encrypted one has an item for the pointer to its tags.)
        let items = cost.items + u64::from(encrypted && changes_subvol);
        let nodes = new_nodes(subvol, None, items, cost.new_items);
        let tag_nodes = new_nodes(tag_levels, None, tags, new_tags);
        let counts = self.counts_now();
        let csum = self.levels_of(CSUM_TREE);
        let csum_nodes = new_nodes(
            csum,
            Some(nodes_of(counts, CSUM_TREE)),
            cost.csums,
            cost.new_csums,
        );
        let mut p = self.pending();
        let mut extents = cost
            .extents
            .saturating_add(nodes)
            .saturating_add(items.saturating_mul(subvol))
            .saturating_add(tag_nodes.saturating_mul(2));
        if joins {
            let near = |changes: u64, levels: u64| {
                changes
                    .saturating_mul(levels.saturating_sub(1))
                    .saturating_mul(2)
            };
            extents = extents
                .saturating_add(near(items, subvol))
                .saturating_add(near(tags, tag_levels));
        }
        if items > 0 && !cost.unshared {
            // Each copy of a shared node adds a reference to all its children.
            let path = subvol.saturating_sub(1) * 97 + 250;
            extents = extents.saturating_add(items.saturating_mul(path));
        }
        p.extents = p.extents.saturating_add(extents);
        p.new_extents = p
            .new_extents
            .saturating_add(nodes)
            .saturating_add(tag_nodes)
            .saturating_add(cost.new_extents);
        p.roots += cost.roots + u64::from(changes_subvol) + u64::from(cost.csums > 0);
        // (The first checksum tree brings its root item.)
        p.new_roots += cost.new_roots + u64::from(cost.csums > 0 && csum == 0);
        let data = if self.zones.typed { 0 } else { cost.data };
        let meta = self
            .limit_of(p)
            .saturating_add(nodes)
            .saturating_add(tag_nodes)
            .saturating_add(csum_nodes)
            .saturating_add(data)
            .saturating_add(cost.extra);
        // The levels that a tree has after `new` insertions.
        let higher = |now: u64, new: u64, encrypted: bool| match new {
            0 => now,
            _ => now.max(1) + levels(new, encrypted),
        };
        let heights = counts.heights.map(u64::from);
        let after = Shape {
            items: counts.extents.saturating_add(p.new_extents),
            extent_nodes: nodes_of(counts, EXTENT_TREE),
            group_nodes: nodes_of(counts, GROUP_TREE),
            csum: higher(csum, cost.new_csums, false),
            root: higher(self.levels_of(ROOT_TREE), p.new_roots, false),
            subvol: heights[0].max(higher(subvol, cost.new_items, encrypted)),
            tags: heights[1].max(higher(tag_levels, new_tags, true)),
        };
        Need { meta, after }
    }

    /// What a change of `class` has to leave (SPACE 5).
    fn floor(&self, class: Class, after: &Shape) -> u64 {
        match class {
            Class::Adding => after.high(self.committed.reserve_blocks),
            Class::Giving => after.low(),
            Class::Freeing => 0,
        }
    }

    /// The allocation mode without enough room for a change of `class`, if any:
    /// `MODE_META`, or `MODE_DATA` where data has space of its own.
    pub(super) fn short_mode(&self, class: Class, cost: &Cost, joins: bool) -> Option<usize> {
        let short = self.short_for(class, cost, joins)?;
        // (There is nearly always room, so this is not looked up before.)
        let known = self.known(cost);
        if known == *cost {
            return Some(short);
        }
        self.short_for(class, &known, joins)
    }

    fn short_for(&self, class: Class, cost: &Cost, joins: bool) -> Option<usize> {
        let need = self.need(cost, joins);
        let all = need.meta.saturating_add(self.floor(class, &need.after));
        if self.room(MODE_META) < all {
            return Some(MODE_META);
        }
        (self.zones.typed && self.room(MODE_DATA) < self.data_of(cost)).then_some(MODE_DATA)
    }

    /// Blocks for the data of a change where data has space of its own: each run ends
    /// with a whole row.
    fn data_of(&self, cost: &Cost) -> u64 {
        let row = self.zones.raidz.values().map(|r| r.1).max().unwrap_or(1);
        let runs = cost.new_extents.min(cost.data);
        cost.data
            .saturating_add(runs.saturating_mul(row.saturating_sub(1)))
    }

    /// Whether a change that costs `cost` can be made, beside what the running
    /// transaction has changed already, so that the commit has the blocks it needs
    /// and `class` leaves what it has to (SPACE 3 to 5).
    pub(crate) fn has_room(&self, class: Class, cost: &Cost) -> bool {
        self.short_mode(class, cost, false).is_none()
    }

    /// `has_room`, and in a dynamic pool there would still be room for a new chunk
    /// after it: one is made before it is too late (SPACE 5.2).
    pub(crate) fn has_room_with_chunk(&self, class: Class, cost: &Cost) -> bool {
        if class != Class::Adding || !self.is_dynamic() {
            return self.has_room(class, cost);
        }
        self.short_for_chunk(cost).is_none()
    }

    /// The allocation mode for which a chunk is to be made before an ordinary
    /// change that costs `cost`.
    pub(super) fn short_for_chunk(&self, cost: &Cost) -> Option<usize> {
        let with = match self.growable() {
            0 => *cost,
            _ => self.with_group(cost),
        };
        self.short_mode(Class::Adding, &with, false)
    }

    /// `cost`, and one more group.
    pub(crate) fn with_group(&self, cost: &Cost) -> Cost {
        Cost {
            extra: cost.extra.saturating_add(self.cost_of_group()),
            ..*cost
        }
    }

    /// Nodes of the device tree for one more chunk.
    pub(super) fn cost_of_chunk(&self) -> u64 {
        let nodes = nodes_of(self.counts_now(), DEVICE_TREE);
        new_nodes_joined(self.levels_of(DEVICE_TREE), nodes, 1, 1)
    }

    /// A call of `class` begins that costs `cost`.
    pub(crate) fn enter(&mut self, class: Class, cost: &Cost) {
        #[cfg(test)]
        TEST_COSTS_MORE.with(|c| c.set(cost.guess));
        self.class = class;
        self.use_leaving(false);
        // (The estimates and the call use these: they are looked up once.)
        let _ = self.root_of(self.selected);
        if nodes_of(self.counts_now(), CSUM_TREE) > 0 {
            let _ = self.root_of(CSUM_TREE);
        }
        self.look_ahead(class, cost);
    }

    pub(crate) fn class(&self) -> Class {
        self.class
    }

    /// `has_room` right before that change.
    pub(crate) fn may(&mut self, class: Class, cost: &Cost) -> bool {
        #[cfg(test)]
        TEST_COSTS_MORE.with(|c| c.set(true));
        self.look_ahead(class, cost)
    }

    fn look_ahead(&mut self, class: Class, cost: &Cost) -> bool {
        if class != Class::Freeing {
            // (A step of a deletion that is judged like other work.)
            self.use_leaving(false);
        } else if self.short_mode(class, cost, false).is_some() {
            self.use_leaving(true);
        }
        // Neighbours are joined only if that fits as well.
        self.join_old = self.short_mode(class, cost, true).is_none();
        self.join_old || self.has_room(class, cost)
    }

    /// Whether what any step of a deletion needs is free after the running transaction,
    /// which has only changed trees of the volume. (`has_room` says whether it can be
    /// committed. The nodes that this copies are given back by it, like those that
    /// were copied already; but nobody can have what a closed group gets back.)
    pub(crate) fn has_room_to_delete(&self) -> bool {
        let after = self.need(&Cost::NONE, false).after;
        let step = after.low() - after.growth();
        let back = self.txn.as_ref().map_or([0; 5], |t| t.kind_pinned);
        let back: u64 = mode_kinds(MODE_META).iter().map(|&k| back[k]).sum();
        let closed = self.groups.iter().flat_map(|g| g.values());
        let kept = match closed.clone().any(super::groups::Group::is_closed) {
            true => after.group_nodes,
            false => 0,
        };
        self.room(MODE_META).saturating_add(back) >= step.saturating_add(kept)
    }

    /// The blocks that all nodes and bitmaps have now.
    pub(crate) fn blocks_of_nodes(&self) -> u64 {
        let used = mode_kinds(MODE_META).iter().map(|&k| self.kind_used[k]);
        used.sum()
    }

    /// Blocks that a repair can still use for a copy.
    pub(crate) fn room_for_repair(&self) -> u64 {
        let need = self.need(&self.known(&Cost::items(1, 1)), false);
        self.room(MODE_META)
            .saturating_sub(need.meta)
            .saturating_sub(self.floor(Class::Giving, &need.after))
    }

    #[cfg(test)]
    pub(crate) fn test_room(&self) -> u64 {
        self.room(MODE_META)
    }

    #[cfg(test)]
    pub(crate) fn test_data_room(&self) -> u64 {
        self.room(MODE_DATA)
    }

    /// What `class` has to leave now; `Freeing`: what one step of it takes at most.
    #[cfg(test)]
    pub(crate) fn test_floor(&self, class: Class) -> u64 {
        let after = self.need(&Cost::NONE, false).after;
        match class {
            Class::Freeing => after.low() - after.growth(),
            _ => self.floor(class, &after),
        }
    }

    /// The most blocks that the running transaction has allocated once it is
    /// committed, if a call costs no more than `cost`.
    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn test_limit(&self, cost: &Cost) -> u64 {
        // (This is not to be counted.)
        let ops = TEST_TREE_OPS.with(|ops| *ops.borrow());
        let taken = self.txn.as_ref().map_or(0, |t| t.allocated.blocks());
        let data = if self.zones.typed {
            self.data_of(cost)
        } else {
            0
        };
        let meta = self.need(&self.known(cost), self.join_old).meta;
        TEST_TREE_OPS.with(|o| *o.borrow_mut() = ops);
        taken + data + meta
    }

    /// The call took no more than `limit`.
    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn test_check_limit(&self, limit: u64, cost: &Cost) {
        if TEST_COSTS_MORE.with(core::cell::Cell::get) {
            return;
        }
        if let Some(t) = &self.txn {
            let now = t.allocated.blocks() + self.settle_limit();
            assert!(now <= limit, "{now} blocks, limit {limit}: {cost:?}");
        }
    }

    /// Allocations and frees that the running transaction keeps in lists until its
    /// commit (see `Volume::batch_events`).
    pub(crate) fn batch_events(&self) -> usize {
        self.txn
            .as_ref()
            .map_or(0, |t| t.pending_alloc.len() + t.pending_free.len())
    }

    /// Every change of a block is an event, also of one that was written a moment
    /// ago: small appends or rewrites of a few blocks make many events and few
    /// dirty nodes. Without a limit, the commit takes seconds and the replaced
    /// blocks hold hundreds of MiB until then.
    pub(crate) fn batch_is_long(&self) -> bool {
        self.batch_events() > MAX_BATCH_EVENTS
    }

    /// Blocks of file data that ordinary writes can still use (`df`'s "available"):
    /// without what they have to leave and the tree nodes they need. A dynamic pool
    /// counts the chunks it can still make.
    pub fn data_available(&self) -> u64 {
        self.available_for(&(Cost::items(4, 3) + Cost::written(1, 1)), false)
    }

    /// `data_available` for blocks that are written one by one and are promised
    /// before that: each of them can be as dear as any (`Cost::page`), and what has
    /// to stay free must not rise by a level of the extent tree on the way.
    pub(crate) fn room_for_pages(&self) -> u64 {
        self.available_for(&Cost::page(), true)
    }

    /// What is left for data before a write that costs `one` is refused.
    fn available_for(&self, one: &Cost, promised: bool) -> u64 {
        /// Blocks of data for which one more block goes to the trees: a leaf holds
        /// the checksums of 512 blocks or more, and is copied when it is changed.
        const PER_NODE: u64 = 128;
        let need = self.need(&self.known(one), false);
        let room = self.room(MODE_META).saturating_sub(need.meta);
        let mut meta = room.saturating_sub(self.floor(Class::Adding, &need.after));
        if promised {
            // (A page makes less than one item for each block that it is charged for.)
            let then = need.after.with_items(meta);
            meta = meta.min(room.saturating_sub(self.floor(Class::Adding, &then)));
        }
        let now = if self.zones.typed {
            let nodes = meta.saturating_mul(PER_NODE);
            self.room(MODE_DATA).min(nodes)
        } else {
            meta - meta.div_ceil(PER_NODE)
        };
        now.saturating_add(self.growable())
    }

    /// Blocks of file data that new chunks can still add (dynamic pools), also while the
    /// volume is only read: free space is free space.
    pub fn growable(&self) -> u64 {
        self.dev.pool().map_or(0, |p| p.growable())
    }
}
