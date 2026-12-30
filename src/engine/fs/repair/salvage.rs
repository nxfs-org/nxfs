// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Salvage (REPAIR 4): a plain subvolume with a damaged node, or with an item that is
//! not right in itself, gets a new tree with all that is left.

use super::files::{CHUNK_FOR_STEPS, FilesLog, How};
use super::view::OddItems;
use super::*;

/// What the new tree is made from.
pub(super) struct Source<'a> {
    pub(super) id: u64,
    /// Items that are left out.
    pub(super) odd: &'a OddItems,
    /// Types of inodes that are corrected.
    pub(super) kinds: &'a BTreeMap<(u64, u64), u8>,
}

/// What the old tree says that is gone.
#[derive(Default)]
pub(super) struct Losses {
    pub(super) files: FilesLog,
    pub(super) no_root: bool,
}

/// What the lines on lost files and data have said. All runs of the steps have one: the
/// second run cannot see what the first one has changed.
#[derive(Default)]
pub(super) struct Told {
    /// Data that the lines of a salvage are about, by the subvolume and inode that made
    /// it.
    pub(super) data: BTreeSet<(u64, u64)>,
    /// Inodes that were deleted, and are not lost: subvolume, inode.
    pub(super) deleted: BTreeSet<(u64, u64)>,
    /// Inodes that are gone, with a line, and those that need one.
    pub(super) gone: BTreeMap<(u64, u64), GoneNames>,
    pub(super) to_tell: BTreeMap<(u64, u64), GoneInode>,
    /// Extents that are leaks, by their first blocks.
    pub(super) leaks: BTreeSet<u64>,
}

/// Give the inode item `v` the type `kind`.
pub(in super::super) fn set_kind(v: &mut [u8], kind: u8) -> Result<()> {
    let mut i = inode_item::InodeMut::over(v)?;
    let old = i.as_ref().mode();
    i.set_mode(old & !S_IFMT | u32::from(kind) << 12);
    Ok(())
}

impl<D: BlockDevice> Volume<D> {
    /// Salvage every plain subvolume that has a damaged node, or an item that is not
    /// right in itself (REPAIR 4). `false`: there was none.
    pub(super) fn salvage_subvolumes(
        &mut self,
        off: &OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<bool> {
        let mut any = false;
        for (tree, flags) in self.subvol_entries()? {
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 {
                continue;
            }
            let needs = off.odd.needs_salvage(tree);
            if off.contains(tree) || needs && flags & SUBVOL_F_ENCRYPTED != 0 {
                log.refused
                    .push(format!("subvolume {tree}: encrypted, not salvaged"));
            } else if needs {
                any = true;
                self.salvage_one_subvolume(tree, off, told, log)?;
            }
        }
        Ok(any)
    }

    /// The items SALVAGE of an earlier run (REPAIR 4). A new tree that nobody needs any
    /// more is taken away. With `salvage` one that fits its subvolume no longer, too:
    /// the volume was used since, and the new tree may be the last one that refers to
    /// what the user has deleted to make room.
    pub(super) fn settle_new_trees(
        &mut self,
        off: &OffLimits,
        salvage: bool,
        log: &mut RepairLog,
    ) -> Result<()> {
        let live: BTreeMap<u64, u32> = self.subvol_entries()?.into_iter().collect();
        for id in self.store.new_trees()? {
            let not = SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_F_ENCRYPTED;
            // (The deletion of a subvolume takes it away.)
            if off.contains(id) || live.get(&id).is_none_or(|f| f & not != 0) {
                continue;
            }
            let needed = off.odd.needs_salvage(id);
            let why = match unless_damaged(self.store.new_tree(id))?.flatten() {
                // (Step 7 removes it, or the salvage begins again.)
                None => continue,
                Some(_) if !needed => "nothing is wrong with the subvolume any more",
                Some(_) if !salvage => continue,
                Some(new) if new.old.same_node(&self.subvol_item(id)?.root) => continue,
                Some(_) => "it is out of date",
            };
            while !self.new_tree_step(id)? {}
            log.actions.push(format!(
                "discarded the partial copy of subvolume {id} from an interrupted salvage: {why}"
            ));
        }
        Ok(())
    }

    /// One step that adds to the copy of a damaged tree: at most `nodes` tree
    /// nodes and `data` blocks. It may use more than ordinary work, as the old tree is
    /// freed at the end, but only up to what deletions need: a repair can end
    /// before that, and the user must be able to make room.
    pub(in super::super) fn salvage_step<T>(
        &mut self,
        nodes: u64,
        data: u64,
        f: &mut dyn FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let want = nodes.saturating_add(data);
        let mut grown = false;
        loop {
            let r = if self.store.room_for_repair() >= want {
                self.txn_now(Class::Giving, &mut *f)
            } else {
                Err(NxfsError::NoSpace)
            };
            if grown || !matches!(r, Err(NxfsError::NoSpace)) || !self.store.is_dynamic() {
                return r;
            }
            grown = true;
            if !self.grow_for_repair(want, data)? {
                return r;
            }
        }
    }

    /// Dynamic pool: make chunks until a repair has room for `want` blocks more, `data` of
    /// them for data (`room_for_repair`). Whether it has it now.
    pub(super) fn grow_for_repair(&mut self, want: u64, data: u64) -> Result<bool> {
        let cost = Cost {
            data,
            extents: want,
            new_extents: want,
            extra: want,
            // (As in `room_for_repair`: if this has room, that has it as well.)
            ..Cost::items(1, 1)
        };
        self.txn_now(Class::Freeing, |v| v.store.grow_for(Class::Giving, &cost))
    }

    /// One transaction of a repair. In a dynamic pool it is tried again with more chunks:
    /// nobody knows before what it needs. (Chunks stay, so there is an end: it cannot
    /// need much more than a copy of each node that there is.)
    pub(in crate::engine) fn txn_with_chunks<T>(
        &mut self,
        f: &mut dyn FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let most = 2 * self.store.blocks_of_nodes() + CHUNK_FOR_STEPS;
        let mut more = self.store.is_dynamic();
        loop {
            let r = self.txn_now(Class::Giving, &mut *f);
            if !more || !matches!(r, Err(NxfsError::NoSpace)) {
                return r;
            }
            let room = self.store.room_for_repair();
            if room >= most {
                return r;
            }
            more = match self.grow_for_repair((2 * room + CHUNK_FOR_STEPS).min(most), 0) {
                Err(NxfsError::NoSpace) => return r,
                more => more?,
            };
        }
    }

    /// Salvage subvolume `tree`. Without enough space or memory for the new tree
    /// the volume is as it was before.
    pub(super) fn salvage_one_subvolume(
        &mut self,
        tree: u64,
        off: &OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<()> {
        let selected = self.store.selected();
        self.store.select_subvol(tree)?;
        let r = self.build_new_tree(tree, off, told, log);
        self.store.work_in_new_tree(None);
        if self.store.in_txn() {
            self.store.abort();
        }
        self.store.select_subvol(selected)?;
        if matches!(r, Err(NxfsError::NoSpace | NxfsError::NoMem)) && !self.store.needs_remount() {
            // (Nothing that was judged before is of use to this.)
            self.store.restart_memory_watch();
            // If that fails as well, the next salvage goes on with it.
            while let Ok(false) = self.new_tree_step(tree) {}
            if self.store.needs_remount() {
                return Err(NxfsError::Io);
            }
        }
        r
    }

    /// One transaction of taking away the new tree of subvolume `id`, from its end,
    /// with the references that it has. `true`: it has gone, and its item too.
    pub(in super::super) fn new_tree_step(&mut self, id: u64) -> Result<bool> {
        match self.txn_now(Class::Freeing, |v| v.take_from_new_tree(id)) {
            // The item, or a node: then what the tree has is a leak.
            Err(NxfsError::Corrupted) if !self.store.needs_remount() => {
                self.txn_now(Class::Freeing, |v| v.store.forget_new_tree(id))?;
                Ok(true)
            }
            r => r,
        }
    }

    #[inline(never)]
    fn take_from_new_tree(&mut self, id: u64) -> Result<bool> {
        let Some(new) = self.store.new_tree(id)? else {
            return Ok(true);
        };
        // (Its last item can have lost a part from now on.)
        if !new.old.is_none() {
            self.store.give_up_new_tree(id)?;
        }
        let tree = new_tree_id(id);
        let mut budget = self.store.commit_budget();
        for n in 0..self.reclaim_items_per_txn {
            if n >= COMMIT_MIN_FREES && self.store.commit_is_full(&mut budget)? {
                break;
            }
            let last = self.store.seek_le(tree, &Key::MAX)?;
            let refs = match &last {
                Some((k, value)) => but_no_mem(leaf_data_refs(k, value))?.unwrap_or_default(),
                None => Vec::new(),
            };
            // (The path in the new tree, its item, and its number in the root tree.)
            let step = Cost {
                extents: 32,
                new_extents: 16,
                roots: 2,
                extra: 16,
                ..Cost::freed(refs.iter().map(|m| m.len).sum(), refs.len() as u64)
            };
            if n > 0 && !self.store.may(Class::Freeing, &step) {
                break;
            }
            let Some((k, value)) = last else {
                self.store.free_empty_subvol_root(tree)?;
                self.store.forget_new_tree(id)?;
                return Ok(true);
            };
            self.store.delete(tree, &k)?;
            self.drop_item_data(&k, &value)?;
        }
        Ok(false)
    }

    /// Give back the references to data that item `k` of a plain tree had.
    pub(super) fn drop_item_data(&mut self, k: &Key, value: &[u8]) -> Result<()> {
        for m in but_no_mem(leaf_data_refs(k, value))?.unwrap_or_default() {
            // (A mapping that does not fit its extent item has none.)
            self.store.drop_mapping(&m)?;
        }
        Ok(())
    }

    /// Copy what can be read, put it in order, tell what is lost, and only then let
    /// it take the place of the old tree.
    #[inline(never)]
    fn build_new_tree(
        &mut self,
        id: u64,
        off: &OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<()> {
        let none = OddItems::default();
        let from = Source {
            id,
            odd: off.odd.in_subvols.get(&id).unwrap_or(&none),
            kinds: &off.odd.kinds,
        };
        let kept = self.copy_readable(&from)?;
        let new = new_tree_id(id);
        let (damaged, mut keys) = (self.lost_keys(id)?, Vec::new());
        let left_out = self.left_out(&from)?;
        // Of each item that was left out: what a file had there, to the next extent.
        for k in left_out
            .iter()
            .filter(|k| **k != Key::new(k.objectid, T_INODE, 0))
        {
            let at = Key::new(
                k.objectid,
                T_EXTENT_DATA,
                k.offset - k.offset % BLOCK as u64,
            );
            let (_, end) = Key::all_of(k.objectid, T_EXTENT_DATA);
            let next = self.store.first_in(new, &at, &end)?;
            try_push(&mut keys, (at, Some(next.map_or(end, |(k, _)| k))))?;
        }
        keys.extend(damaged.iter().copied());
        keys.sort_unstable();
        let ranges = self.mark_lost_ranges(id, new, &keys, self.salvage_batch_items())?;
        // What is lost is judged by the old tree: an earlier run can have put the new
        // one in order already.
        let lost = self.losses_of(&from)?;
        self.store.work_in_new_tree(Some(id));
        let mut done = FilesLog::default();
        self.repair_files(id, How::NewTree, &BTreeMap::new(), &mut done)?;
        self.store.work_in_new_tree(None);
        if done.left_out > 0 {
            return Err(NxfsError::NoSpace);
        }
        log.actions.push(format!(
            "rebuilt subvolume {id}: dropped {} damaged blocks; kept {kept} items",
            damaged.len()
        ));
        for (&(_, ino), kind) in from.kinds.range((id, 0)..=(id, u64::MAX)) {
            log.actions.push(format!(
                "subvolume {id}: the type of inode {ino} was wrong, its names and items say {kind}: corrected"
            ));
        }
        log.actions.extend(done.acts);
        log.refused.extend(done.refused);
        log.lost.extend(done.lost);
        if kept == 0 {
            log.lost.push(format!(
                "subvolume {id}: nothing of it could be read, it is empty now, and for root only (mode 0700)"
            ));
        } else if lost.no_root {
            log.lost.push(format!(
                "subvolume {id}: the inode of the root directory could not be read: its owner and permissions are lost, and maybe extended attributes and ACLs; it was made anew for root only (mode 0700)"
            ));
        }
        if let Some((k, why)) = from.odd.first {
            log.lost.push(format!(
                "subvolume {id}: {} items that cannot be used were left out (the first: {k:?}: {why})",
                left_out.len()
            ));
        }
        let mut places = damaged;
        places.extend(left_out.into_iter().map(|k| (k, next_key(k))));
        let leaked = self.unreferenced_data(off)?;
        self.store.work_in_new_tree(Some(id));
        let part = self.lost_part(id, places, kept == 0)?;
        let mut gone = BTreeMap::new();
        self.tell_files(
            id,
            false,
            lost.files,
            &told.deleted,
            &ranges,
            &mut gone,
            log,
        )?;
        for r in &ranges {
            self.tell_range(r, log)?;
        }
        for l in &leaked {
            let made = l.made();
            if gone.contains_key(&(id, made.1)) || part.held(made.1) {
                told.data.insert(made);
            }
        }
        let lines = self.tell_unnamed(&[part], gone, &leaked, &told.deleted)?;
        self.store.work_in_new_tree(None);
        log.lost.extend(lines);
        self.tell_now(log);
        if self.txn_with_chunks(&mut |v| v.put_new_tree(id))? {
            self.say_renewed(id, log);
        }
        Ok(())
    }

    /// The new tree takes the place of the old one, which becomes a subvolume that is
    /// being deleted: so it is given back like every other, also after a power cut.
    /// `true`: the subvolume got a new identity.
    fn put_new_tree(&mut self, id: u64) -> Result<bool> {
        let new = self.store.new_tree(id)?.ok_or(NxfsError::Corrupted)?;
        let (lo, hi) = Key::all_of(0, T_PENDING);
        let marks = self.store.first_in(new_tree_id(id), &lo, &hi)?.is_some();
        let key = Key::new(id, T_SUBVOL, 0);
        let raw = self.store.get(ROOT_TREE, &key)?;
        let raw = raw.ok_or(NxfsError::Corrupted)?;
        let mut sv = self.decode_subvol(id, &raw)?;
        let gone = self.store.next_subvol_id()?;
        let old = SubvolItem {
            root: sv.root,
            uuid: self.new_subvol_uuid(gone),
            parent_generation: self.store.txn_gen(),
            created: self.now,
            flags: SUBVOL_DELETING,
            next_ino: sv.next_ino,
            // (It cannot be smaller than the number of birth.)
            last_snapshot: self.store.txn_gen(),
            dir_hash_key: sv.dir_hash_key,
            name: self.free_subvol_name(&format!("salvaged-{id}"))?,
            ..SubvolItem::default()
        };
        self.store
            .insert_new(ROOT_TREE, Key::new(gone, T_SUBVOL, 0), &old.encode())?;
        sv.root = new.root;
        if sv.pending_ino != 0 && !self.has_inode(new_tree_id(id), sv.pending_ino)? {
            sv.pending_ino = 0;
        }
        sv.flags &= !SUBVOL_WORK;
        if marks || sv.pending_ino != 0 {
            sv.flags |= SUBVOL_WORK;
        }
        self.store
            .insert(ROOT_TREE, key, &sv.encode_with_root(&raw)?)?;
        self.store.forget_root(id)?;
        self.store.forget_new_tree(id)?;
        self.renew_identity(id)
    }

    /// `name`, or with something behind it if a subvolume has it already.
    pub(super) fn free_subvol_name(&mut self, name: &str) -> Result<Vec<u8>> {
        let mut taken: BTreeSet<Vec<u8>> = BTreeSet::new();
        for (k, v) in self
            .store
            .range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)?
        {
            if is_subvol_key(&k)
                && let Ok(sv) = SubvolRef::parse(&v)
            {
                taken.insert(sv.name().to_vec());
            }
        }
        let more = (1..).map(|n: u64| format!("{name}.{n}").into_bytes());
        let mut names = core::iter::once(name.as_bytes().to_vec()).chain(more);
        names.find(|n| !taken.contains(n)).ok_or(NxfsError::Invalid)
    }

    /// Copy all items that can be used into the new tree, in the order of keys. Each
    /// commit adds the references to the data as well, so no count is too low for
    /// both trees. Returns the number of items, those of an earlier run too.
    fn copy_readable(&mut self, from: &Source<'_>) -> Result<u64> {
        let (id, new) = (from.id, new_tree_id(from.id));
        let last = match unless_damaged(self.store.new_tree(id))? {
            // (It is all read again later, and then it would be too late.)
            Some(Some(n)) if !n.old.is_none() && self.is_whole(new)? => {
                unless_damaged(self.store.seek_le(new, &Key::MAX))?.map(|k| (k, n.copied))
            }
            _ => None,
        };
        let (mut start, mut kept) = match last {
            Some((last, copied)) => (last.map_or(Some(Key::MIN), |(k, _)| next_key(k)), copied),
            None => {
                while !self.new_tree_step(id)? {}
                self.salvage_step(8, 0, &mut |v| {
                    let old = v.subvol_item(id)?.root;
                    v.store.begin_new_tree(id, old)?;
                    // From now on both trees map the same preallocated blocks: nobody may
                    // write into them in place.
                    let now = v.store.txn_gen();
                    v.edit_subvol(id, |sv| sv.last_snapshot = now)
                })?;
                (Some(Key::MIN), 0)
            }
        };
        while let Some(at) = start {
            let batch = self.salvage_batch(from, &at, self.salvage_batch_items())?;
            let Some((last, _)) = batch.last() else {
                break;
            };
            start = next_key(*last);
            kept += batch.len() as u64;
            // (A leaf is at least a quarter full, and its parents are few.)
            let bytes: usize = batch.iter().map(|(_, value)| value.len() + 32).sum();
            let nodes = (bytes / (BLOCK / 4)) as u64 + 8;
            self.salvage_step(nodes, 0, &mut |v| {
                for (key, value) in &batch {
                    v.store.insert(new, *key, value)?;
                    for m in but_no_mem(leaf_data_refs(key, value))?.unwrap_or_default() {
                        if unless_damaged(v.store.mapped_extent(&m, None))?.is_some() {
                            v.store.add_ref(m.start, 1)?;
                        }
                    }
                }
                v.store.set_new_tree_count(id, kept)
            })?;
            #[cfg(test)]
            if TEST_STOP_SALVAGE_AFTER_BATCH.with(core::cell::Cell::get) {
                return Err(NxfsError::Io);
            }
        }
        Ok(kept)
    }

    /// Whether every node of `tree` can be read.
    fn is_whole(&mut self, tree: u64) -> Result<bool> {
        match self.store.walk(tree, &mut |_, _| Ok(())) {
            Err(NxfsError::Corrupted) => Ok(false),
            r => r.map(|()| true),
        }
    }

    /// The items of the readable leaves that a salvage does not copy.
    fn left_out(&mut self, from: &Source<'_>) -> Result<Vec<Key>> {
        let mut out = Vec::new();
        if from.odd.n == 0 {
            return Ok(out);
        }
        self.walk_past_damage(
            from.id,
            &mut BTreeSet::new(),
            &mut |_, n, _| {
                if let super::super::super::node::Body::Leaf(items) = &n.body {
                    for (k, _) in items.iter().filter(|(k, _)| from.odd.contains(k)) {
                        try_push(&mut out, *k)?;
                    }
                }
                Ok(())
            },
            &mut Vec::new(),
        )?;
        out.sort_unstable();
        Ok(out)
    }

    /// At most `limit` items from `start` on, as they go into the new tree.
    pub(super) fn salvage_batch(
        &mut self,
        from: &Source<'_>,
        start: &Key,
        limit: usize,
    ) -> Result<SalvageBatch> {
        let mut batch = Vec::new();
        let mut seen = BTreeSet::new();
        // What is only unread may not be missing from the copy.
        let stop = Cell::new(None);
        self.store.walk_leaves_resilient_from(
            from.id,
            start,
            &mut seen,
            &mut |node| {
                if let Some(e) = stop.get() {
                    return Err(e);
                }
                let super::super::super::node::Body::Leaf(items) = &node.body else {
                    return Err(NxfsError::Corrupted);
                };
                for (k, v) in items {
                    if k < start || from.odd.contains(k) {
                        continue;
                    }
                    if batch.len() == limit {
                        return Ok(false);
                    }
                    let mut v = try_vec_from_slice(v)?;
                    if k.ty == T_INODE
                        && let Some(&kind) = from.kinds.get(&(from.id, k.objectid))
                    {
                        set_kind(&mut v, kind)?;
                    }
                    try_push(&mut batch, (*k, v))?;
                }
                Ok(batch.len() < limit)
            },
            &mut |_, e| {
                if e != NxfsError::Corrupted {
                    stop.set(Some(e));
                }
            },
        )?;
        stop.get().map_or(Ok(batch), Err)
    }

    /// Walk a tree past damaged nodes, which go to `bad`. A node that cannot
    /// be read for another reason (the device, or memory) may be intact: the
    /// walk fails.
    pub(super) fn walk_past_damage(
        &mut self,
        tree: u64,
        seen: &mut BTreeSet<u64>,
        f: &mut dyn FnMut(u64, &super::super::super::node::Node, bool) -> Result<()>,
        bad: &mut Vec<u64>,
    ) -> Result<()> {
        let stop = Cell::new(None);
        self.store.walk_shared_resilient(
            tree,
            seen,
            &mut |b, n, first| match stop.get() {
                Some(e) => Err(e),
                None => f(b, n, first),
            },
            &mut |expect, e| match e {
                NxfsError::Corrupted => bad.push(expect.block),
                e => stop.set(Some(e)),
            },
        )?;
        stop.get().map_or(Ok(()), Err)
    }

    fn salvage_batch_items(&self) -> usize {
        #[cfg(test)]
        if let Some(limit) = TEST_SALVAGE_BATCH_ITEMS.with(|value| {
            let limit = value.get();
            (limit != 0).then_some(limit)
        }) {
            return limit;
        }
        // One 4 KiB item was the largest encoded leaf item. Reserve at most
        // what fits in the existing 2 MiB embedded heap target; a volume with
        // little space only gets fewer items per commit (`salvage_step`).
        const EMBEDDED_ITEMS: usize = (2 * 1024 * 1024) / super::super::super::node::MAX_ITEM;
        usize::try_from(self.store.room_for_repair() / 8)
            .unwrap_or(usize::MAX)
            .clamp(1, EMBEDDED_ITEMS)
    }
}
