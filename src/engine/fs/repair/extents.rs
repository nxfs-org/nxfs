// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::off_limits::item_of_data;
use super::salvage::Told;
use super::*;

/// What becomes of an extent item (REPAIR 3, step 7).
enum Fix {
    /// No extent can be where its key says.
    Remove,
    /// Nothing uses the extent. (`None`: the item could not be decoded.)
    Free(Option<ExtentItem>),
    /// The number of references: what the item says, and what was found.
    Count(u64, u64),
}

type Fixes = Vec<(Key, Fix)>;

impl<D: BlockDevice> Volume<D> {
    /// Step 7: what each extent item needs, and what is not done, with the reasons.
    /// Changes nothing.
    #[inline(never)]
    fn plan_extents(
        &mut self,
        opts: RepairOptions,
        off: &OffLimits,
        leaked: &mut Vec<Leaked>,
    ) -> Result<(Fixes, Vec<String>)> {
        let in_use = self.in_use(off)?;
        let mut fixes = Vec::new();
        let mut refused = Vec::new();
        let mut kept = 0u64;
        let mut high = 0u64;
        for (k, item, found) in self.count_references(off)? {
            let Some(end) = self.store.extent_end(k.objectid, k.offset)? else {
                if off.view_complete() {
                    try_push(&mut fixes, (k, Fix::Remove))?;
                } else {
                    refused.push(format!("extent {k:?}: cannot be one (not removed yet)"));
                }
                continue;
            };
            let used = in_use.first_overlap(k.objectid, end).is_some();
            let Some(item) = item else {
                if found == 0 && off.view_complete() && !used {
                    try_push(&mut fixes, (k, Fix::Free(None)))?;
                } else {
                    refused.push(format!("extent {k:?}: undecodable item (not repaired)"));
                }
                continue;
            };
            if off.contains(item.backref.owner()) {
                continue; // its references cannot be counted
            }
            // What cannot be read can have a reference to anything.
            let hidden = !off.view_complete();
            if found == 0 && used {
                // Unreferenced as its kind, yet its blocks are in use (e.g.
                // a data extent whose item says metadata): never free it.
                refused.push(format!(
                    "extent ({}, {}): no references of its kind but its blocks are in use (not freed)",
                    k.objectid, k.offset
                ));
            } else if found == 0 && hidden {
                // Its back-reference may be wrong, and it an encrypted
                // root's that cannot be asked.
                kept += k.offset;
                leaked.extend(Leaked::of(&k, &item, false));
            } else if found == 0 && self.store.whole_rows(k.objectid, end) != (k.objectid, end) {
                refused.push(format!(
                    "extent ({}, {}): nothing refers to it, but it has a part of a row of RAID-Z: not freed",
                    k.objectid, k.offset
                ));
            } else if found == 0 {
                try_push(&mut fixes, (k, Fix::Free(Some(item))))?;
            } else if found < item.refcount && hidden {
                high += 1;
            } else if found < item.refcount || found > item.refcount && opts.raise_refcounts {
                try_push(&mut fixes, (k, Fix::Count(item.refcount, found)))?;
            } else if found > item.refcount {
                refused.push(format!(
                    "extent {}: refcount {} but {found} references (raise only with raise_refcounts)",
                    k.objectid, item.refcount
                ));
            }
        }
        if kept > 0 {
            refused.push(format!(
                "{kept} blocks look leaked: not freed, as they may belong to {}",
                off.hidden_user()
            ));
        }
        if high > 0 {
            refused.push(format!(
                "{high} extents have fewer references than their count says: not lowered, as {} may use them",
                off.hidden_user()
            ));
        }
        Ok((fixes, refused))
    }

    /// Do that. Returns how many extents were given back. `leaked`: what else nothing
    /// refers to. What files had there is told before it is freed: afterwards nobody can
    /// find it out again.
    #[inline(never)]
    fn fix_extents(
        &mut self,
        opts: RepairOptions,
        fixes: &[(Key, Fix)],
        mut leaked: Vec<Leaked>,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<u64> {
        for (k, fix) in fixes {
            if let Fix::Free(Some(item)) = fix {
                leaked.extend(Leaked::of(k, item, true));
            }
        }
        self.tell_leaked(leaked, told, log)?;
        // What needs the least room goes first, and gives room to the others.
        let mut order: Vec<usize> = (0..fixes.len()).collect();
        order.sort_by_cached_key(|&i| self.price(&fixes[i]));
        for _ in 0..8 {
            let n = order.len();
            let left = self.in_steps(Class::Freeing, &Cost::DROP, &order, |v, &i| {
                let (k, fix) = &fixes[i];
                match fix {
                    Fix::Remove => v.store.delete(EXTENT_TREE, k).map(|_| ()),
                    Fix::Free(_) => v.store.free_leaked_extent(k.objectid).map(|_| ()),
                    Fix::Count(_, found) => v.store.set_extent_refcount(k.objectid, *found),
                }
            })?;
            order = left.into_iter().map(|at| order[at]).collect();
            // (What was freed can be the room for more.)
            if order.is_empty() || order.len() == n {
                break;
            }
        }
        order.sort_unstable();
        let left = order;
        let (mut freed, mut lowered) = (0, 0);
        for (i, (k, fix)) in fixes.iter().enumerate() {
            let (start, len) = (k.objectid, k.offset);
            if left.binary_search(&i).is_ok() {
                continue;
            }
            freed += u64::from(matches!(fix, Fix::Free(_)));
            log.actions.push(match fix {
                Fix::Remove => {
                    format!("removed the extent item ({start}, {len}), which cannot be one")
                }
                Fix::Free(Some(_)) => format!("freed leaked extent ({start}, {len})"),
                Fix::Free(None) => {
                    format!("freed leaked extent ({start}, {len}), whose item could not be read")
                }
                Fix::Count(old, found) if found > old => {
                    format!("extent {start}: refcount {old} -> {found} (raised by option)")
                }
                // (All that a damaged node named.)
                Fix::Count(..) if opts.salvage => {
                    lowered += 1;
                    continue;
                }
                Fix::Count(old, found) => format!("extent {start}: refcount {old} -> {found}"),
            });
        }
        if lowered > 0 {
            log.actions
                .push(format!("lowered the refcounts of {lowered} extents"));
        }
        if !left.is_empty() {
            log.refused.push(format!(
                "{} extent items were not put right, as the volume is full: {NO_ROOM}",
                left.len()
            ));
        }
        Ok(freed)
    }

    /// How much room it needs, compared with others.
    fn price(&self, (k, fix): &(Key, Fix)) -> u64 {
        const OF_ANOTHER_TREE: u64 = 1 << 40;
        match fix {
            Fix::Free(Some(item)) if item.is_node() => 0,
            Fix::Free(Some(item)) if self.changes_tags(item) => k.offset | OF_ANOTHER_TREE,
            Fix::Free(_) => k.offset,
            Fix::Remove | Fix::Count(..) => 0,
        }
    }

    /// Whether the tags of an encrypted subvolume go with this extent.
    fn changes_tags(&self, item: &ExtentItem) -> bool {
        let of = item.backref.data_subvol();
        of.is_some_and(|id| self.store.is_root_unlocked(id))
    }

    /// Step 7: extents that nothing uses, and counts of references.
    pub(super) fn repair_extents(
        &mut self,
        opts: RepairOptions,
        off: &OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<()> {
        let mut leaked = Vec::new();
        let (fixes, refused) = self.plan_extents(opts, off, &mut leaked)?;
        self.fix_extents(opts, &fixes, leaked, told, log)?;
        for line in refused {
            if !log.refused.contains(&line) {
                log.refused.push(line);
            }
        }
        Ok(())
    }

    /// Lines on inodes that are gone, and on data that nothing refers to, once for all
    /// runs of the steps.
    pub(super) fn tell_leaked(
        &mut self,
        mut leaked: Vec<Leaked>,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<()> {
        leaked.retain(|l| {
            let known = told.data.contains(&l.made()) || told.gone.contains_key(&l.made());
            !known && l.freed_at().is_none_or(|at| told.leaks.insert(at))
        });
        let gone = core::mem::take(&mut told.to_tell);
        for (&at, g) in &gone {
            let names = told.gone.entry(at).or_default();
            names.extend(g.told_names.iter().cloned());
        }
        let lines = self.tell_unnamed(&[], gone, &leaked, &told.deleted)?;
        log.lost.extend(lines);
        self.tell_now(log);
        Ok(())
    }

    /// Lines that the user can read before the next commit (`set_tell_lost`).
    pub(super) fn tell_now(&mut self, log: &mut RepairLog) {
        if let Some(tell) = self.tell_lost {
            log.lost[log.lost_told..].iter().for_each(|line| tell(line));
            log.lost_told = log.lost.len();
        }
    }

    /// The leaks alone, for a step that found no room. Returns how many there were.
    /// (For those of an encrypted subvolume a tree of its own changes, and what that
    /// needs may not be right yet.)
    pub(super) fn free_leaks(
        &mut self,
        opts: RepairOptions,
        off: &OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<u64> {
        if !off.space_is_right || !off.view_complete() {
            return Ok(0);
        }
        let (mut fixes, _) = self.plan_extents(opts, off, &mut Vec::new())?;
        fixes.retain(|(_, fix)| match fix {
            Fix::Free(Some(item)) => {
                !matches!(item.backref, BackRef::Encrypted { .. }) && !self.changes_tags(item)
            }
            _ => false,
        });
        self.fix_extents(opts, &fixes, Vec::new(), told, log)
    }

    /// How many extents a step that found no room would give back.
    #[cfg(test)]
    pub(crate) fn test_free_leaks(&mut self) -> Result<u64> {
        let mut off = OffLimits::default();
        off.odd = self.find_odd_items(&off)?;
        off.space_is_right = true;
        let (mut told, mut log) = (Told::default(), RepairLog::default());
        self.free_leaks(RepairOptions::default(), &off, &mut told, &mut log)
    }

    /// Data that no tree refers to, as far as can be seen.
    pub(super) fn unreferenced_data(&mut self, off: &OffLimits) -> Result<Vec<Leaked>> {
        let all = self.count_references(off)?.into_iter();
        let none = all.filter(|(_, _, found)| *found == 0);
        Ok(none
            .filter_map(|(k, item, _)| Leaked::of(&k, &item?, false))
            .collect())
    }

    /// Every block in use: live nodes (owner, level, parent pointers) and
    /// file/xattr mappings, each leaf's items once (per distinct leaf, as
    /// refcounts count them). Read-only; runs outside a transaction.
    pub(super) fn gather_users(&mut self, off: &OffLimits) -> Result<Users> {
        // Live nodes (with parent-pointer counts) and data mappings, each
        // leaf's items counted once (per distinct leaf, as refcounts are).
        let mut nodes: BTreeMap<u64, (u64, u8)> = BTreeMap::new();
        let mut pointers: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
        let mut parents: BTreeMap<u64, u64> = BTreeMap::new();
        let mut maps: Vec<Mapped> = Vec::new();
        let mut unread = false;
        let mut bad: Vec<u64> = Vec::new();
        // Every tree, including a pool's device tree (found from the
        // commit slot, not the root tree).
        let mut seen = BTreeSet::new();
        for t in self.repair_trees(off)? {
            let subvol = new_tree_owner(t);
            let root = self.store.root_ptr_shared(t)?;
            pointers.insert(root.block, (root.generation, root.crc));
            let from = bad.len();
            self.walk_users(t, off, &mut seen, &mut bad, &mut |b, n, first| {
                *parents.entry(b).or_default() += 1;
                if !first {
                    return Ok(());
                }
                nodes.insert(b, (n.owner, n.level));
                if let super::super::super::node::Body::Internal(children) = &n.body {
                    let say = |p: &TreePtr| (p.block, (p.generation, p.crc));
                    pointers.extend(children.iter().map(|(_, p)| say(p)));
                }
                if t < FIRST_SUBVOL {
                    return Ok(());
                }
                if let super::super::super::node::Body::Leaf(items) = &n.body {
                    for (k, v) in items {
                        if k.ty == T_EXTENT_DATA
                            && let Some(e) = but_no_mem(FileExtent::decode(v))?
                            && e.is_mapped()
                        {
                            let off = if e.compression != 0 {
                                k.offset.saturating_sub(e.extent_offset)
                            } else {
                                k.offset
                            };
                            maps.push(Mapped {
                                start: e.disk_start,
                                len: e.disk_len,
                                subvol,
                                ino: k.objectid,
                                offset: off - off % BLOCK as u64,
                                generation: e.generation,
                                lz4: e.compression != 0,
                            });
                        } else if k.ty == T_XATTR
                            && let Some((_, list)) = but_no_mem(decode_xattrs(v))?
                        {
                            for m in list.iter().flat_map(|x| x.value.mappings()) {
                                maps.push(Mapped {
                                    start: m.start,
                                    len: m.len,
                                    subvol,
                                    ino: k.objectid,
                                    offset: XATTR_BACKREF,
                                    generation: m.generation,
                                    lz4: false,
                                });
                            }
                        } else {
                            unread |= is_damaged(leaf_data_refs(k, v))?;
                        }
                    }
                }
                Ok(())
            })?;
            for &b in &bad[from..] {
                *parents.entry(b).or_default() += 1;
            }
        }
        for (owner, top) in self.locked_top_nodes(off)? {
            nodes.insert(top.block, (owner, top.level));
            pointers.insert(top.block, (top.generation, top.crc));
            *parents.entry(top.block).or_default() += 1;
        }
        Ok(Users {
            nodes,
            pointers,
            parents,
            maps,
            bad,
            unread,
        })
    }

    /// Walk tree `t` for what it uses. Its damaged nodes go to `bad`, once for each
    /// pointer, if it is one that a salvage builds again; otherwise they are an
    /// error.
    pub(super) fn walk_users(
        &mut self,
        t: u64,
        off: &OffLimits,
        seen: &mut BTreeSet<u64>,
        bad: &mut Vec<u64>,
        f: &mut dyn FnMut(u64, &super::super::super::node::Node, bool) -> Result<()>,
    ) -> Result<()> {
        if off.odd.damaged.contains(&t) || is_new_tree_id(t) {
            self.walk_past_damage(t, seen, f, bad)
        } else {
            self.store.walk_shared(t, seen, f)
        }
    }

    /// The top node of each root that cannot be read, and its owner: its address is in
    /// plain sight.
    pub(super) fn locked_top_nodes(&mut self, off: &OffLimits) -> Result<Vec<(u64, TreePtr)>> {
        let mut out = Vec::new();
        for &id in &off.kept {
            // (As it stands there: of one whose fields contradict each other too.)
            let Some(item) = self.store.get(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))? else {
                continue;
            };
            out.extend(unless_damaged(self.store.top_node(id, &item))?.flatten());
        }
        Ok(out)
    }

    /// Blocks in use as one range set.
    pub(super) fn in_use(&mut self, off: &OffLimits) -> Result<RangeSet> {
        let u = self.gather_users(off)?;
        let mut set = RangeSet::default();
        for &b in u.nodes.keys().chain(&u.bad) {
            set.insert(b, 1);
        }
        for (s, l) in u.maps.iter().map(|m| (m.start, m.len)) {
            set.insert(s, l);
        }
        Ok(set)
    }

    /// Test oracle: blocks both a live node and a file or
    /// xattr mapping use (a data/metadata cross-link). Repair reports such
    /// a mapping but cannot make it valid; the node block follows its tree.
    #[cfg(test)]
    pub(crate) fn cross_linked(&mut self) -> Result<Vec<(u64, u64)>> {
        let u = self.gather_users(&OffLimits::default())?;
        let mut out = Vec::new();
        for (s, l) in u.maps.iter().map(|m| (m.start, m.len)) {
            let e = s.saturating_add(l);
            for (&b, _) in u.nodes.range(s..e) {
                out.push((b, 1));
            }
        }
        Ok(out)
    }

    /// Test oracle: blocks in use that the bitmaps show as free.
    /// Repair must never produce one.
    #[cfg(test)]
    pub(crate) fn in_use_but_free(&mut self) -> Result<Vec<(u64, u64)>> {
        let mut off = OffLimits::default();
        off.odd = self.find_odd_items(&off)?;
        let used = self.in_use(&off)?;
        let mut out = Vec::new();
        for (start, len) in self.store.free_runs()? {
            let (mut s, e) = (start, start + len);
            while let Some((a, b)) = used.first_overlap(s, e) {
                let (lo, hi) = (a.max(s), b.min(e));
                out.push((lo, hi - lo));
                s = hi;
            }
        }
        Ok(out)
    }

    /// Where the extent items are, beside what has none (REPAIR 3, step 2).
    pub(super) fn item_places(&mut self) -> Result<ItemPlaces> {
        let mut out = ItemPlaces::default();
        let nodes = self.store.volume_nodes()?;
        if !nodes.complete {
            return Err(NxfsError::Corrupted);
        }
        for n in &nodes.nodes {
            out.own.insert(n.block, 1);
        }
        for (s, l) in self.store.fixed_runs()? {
            out.own.insert(s, l);
        }
        for (k, _) in self
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)?
        {
            if k.ty != T_EXTENT {
                continue;
            }
            // (A key that cannot be right says nothing.)
            let Some(end) = self.store.extent_end(k.objectid, k.offset)? else {
                try_push(&mut out.wrong, k)?;
                continue;
            };
            match out.own.first_overlap(k.objectid, end) {
                Some((a, b)) if a <= k.objectid && b >= end => {
                    out.strays.push(k);
                    continue;
                }
                Some(_) => out.overlap = true,
                None => {}
            }
            out.overlap |= out.items.first_overlap(k.objectid, end).is_some();
            out.items.insert(k.objectid, k.offset);
        }
        Ok(out)
    }

    /// Blocks in use (live nodes, file and xattr mappings) that no extent
    /// item covers: the items to recreate, and what must stay allocated
    /// without one. Read-only; runs outside a transaction.
    pub(super) fn plan_missing_extents(&mut self, off: &OffLimits) -> Result<ExtentPlan> {
        let mut plan = ExtentPlan::default();
        let mut covered = RangeSet::default();
        // (There is space only in groups: a pool may have made few chunks.)
        let mut groups = RangeSet::default();
        for (s, l) in self.store.block_groups()? {
            let (from, to) = self.store.space_of(s, l);
            groups.insert(from, to - from);
        }
        let ItemPlaces {
            items,
            own,
            strays,
            wrong,
            overlap,
        } = self.item_places()?;
        (plan.strays, plan.overlap) = (strays, overlap);
        // Nothing gets an item where the bitmaps and the nodes of the volume's own
        // trees are.
        for (s, l) in items.iter().chain(own.iter()) {
            covered.insert(s, l);
        }
        let Users {
            nodes,
            pointers,
            parents,
            maps,
            bad,
            unread,
        } = self.gather_users(off)?;
        plan.unread = unread;
        plan.incomplete = unread || !off.view_complete();
        let in_region = |st: &mut super::super::super::store::Store<D>, s: u64, l: u64| {
            l > 0
                && st.run_end(s, l).is_ok_and(|end| {
                    let there = groups.first_overlap(s, end);
                    there.is_some_and(|(a, b)| a <= s && b >= end)
                })
        };
        let mut used_by_nodes = RangeSet::default();
        for (&b, &(owner, level)) in &nodes {
            used_by_nodes.insert(b, 1);
            if covered.first_overlap(b, b + 1).is_some() {
                continue;
            }
            if !in_region(&mut self.store, b, 1) {
                plan.refused
                    .push(format!("node {b}: outside the data region (not repaired)"));
                continue;
            }
            plan.extra.push((
                b,
                1,
                ExtentItem {
                    refcount: parents.get(&b).copied().unwrap_or(1),
                    flags: EXT_META,
                    // Scrub and the locked check compare it with the header.
                    generation: pointers.get(&b).map_or(0, |p| p.0),
                    backref: BackRef::Meta { owner, level },
                    crc: pointers.get(&b).map_or(0, |p| p.1),
                },
            ));
        }
        // (What a damaged node was is not certain.)
        for b in bad {
            used_by_nodes.insert(b, 1);
            if covered.first_overlap(b, b + 1).is_none() && in_region(&mut self.store, b, 1) {
                plan.protect.push((b, 1));
            }
        }
        // Data: mappings with no covering extent, grouped into clusters of
        // overlapping mappings (the pieces and snapshot copies of one
        // extent). A mapping partly covered by an extent, or a cluster that
        // crosses a node or a block group, is protected but not recreated.
        // On RAID-Z an extent is whole rows (POOLS 3): so is each mapping
        // here, and those that share a row are of one extent.
        let mut inside = Vec::new();
        let mut maps: Vec<Mapped> = maps
            .into_iter()
            .filter_map(|m| {
                let (s, l) = (m.start, m.len);
                let end = s.checked_add(l)?;
                let whole = covered.first_overlap(s, end);
                // fsck reports mappings outside the region.
                if !in_region(&mut self.store, s, l) {
                    return None;
                }
                if whole.is_some_and(|(a, b)| a <= s && b >= end) {
                    inside.push(m);
                    return None;
                }
                let (s, end) = self.store.whole_rows(s, end);
                Some(Mapped {
                    start: s,
                    len: end - s,
                    ..m
                })
            })
            .collect();
        maps.sort_unstable();
        let g = u64::from(self.store.label.block_group_blocks);
        let gid = |b: u64| b / g.max(1);
        let encrypted: BTreeSet<u64> = self
            .subvol_entries()?
            .into_iter()
            .filter(|(_, flags)| flags & SUBVOL_F_ENCRYPTED != 0)
            .map(|(id, _)| id)
            .collect();
        let mut i = 0;
        while i < maps.len() {
            let Mapped {
                start: cs,
                len,
                ino,
                ..
            } = maps[i];
            let mut ce = cs + len;
            let mut j = i + 1;
            while j < maps.len() && maps[j].start < ce {
                ce = ce.max(maps[j].start + maps[j].len);
                j += 1;
            }
            if !plan.incomplete
                && let Some((k, item)) = self.short_item(cs, ce)?
            {
                // All that is mapped here and all that it has are one extent.
                let (mut from, mut to) = (cs.min(k.objectid), ce.max(k.objectid + k.offset));
                while j < maps.len() && maps[j].start < to {
                    to = to.max(maps[j].start + maps[j].len);
                    j += 1;
                }
                (from, to) = self.store.whole_rows(from, to);
                let here = |m: &&Mapped| m.start < to && m.start + m.len > from;
                let mut users = maps[i..j].to_vec();
                users.extend(inside.iter().filter(here).cloned());
                let longer = item_of_data(&users, &encrypted, Some(&item));
                // (If the file that the item names has just what it says, it is right, and
                // the other one a file that maps blocks which are not its own.)
                let named = |m: &Mapped| {
                    matches!(item.backref, BackRef::Data { subvol, ino, .. }
                        if (subvol, ino) == (m.subvol, m.ino))
                };
                let whole =
                    |m: &Mapped| m.start <= k.objectid && m.start + m.len >= k.objectid + k.offset;
                let right =
                    inside.iter().any(|m| named(m) && whole(m)) && !maps[i..j].iter().any(named);
                if let Some(longer) = longer
                    && !right
                    && self.short_item(from, to)?.is_some()
                    && own.first_overlap(from, to).is_none()
                    && used_by_nodes.first_overlap(from, to).is_none()
                    && in_region(&mut self.store, from, to - from)
                    && gid(from) == gid(to - 1)
                    && to - from <= MAX_EXTENT_BLOCKS
                {
                    plan.wrong.push(k);
                    plan.extra.push((from, to - from, longer));
                    i = j;
                    continue;
                }
                // (As below, for the first of them.)
                j = i + 1;
                while j < maps.len() && maps[j].start < ce {
                    j += 1;
                }
            }
            let cl = ce - cs;
            let item = item_of_data(&maps[i..j], &encrypted, None);
            i = j;
            if covered.first_overlap(cs, ce).is_some()
                || used_by_nodes.first_overlap(cs, ce).is_some()
                || gid(cs) != gid(ce - 1)
                || cl > MAX_EXTENT_BLOCKS
                || item.is_none()
            {
                // Keep the uncovered blocks allocated; do not guess an item.
                let mut b = cs;
                while b < ce {
                    match covered.first_overlap(b, ce) {
                        Some((a, e)) if a <= b => b = e,
                        Some((a, _)) => {
                            plan.protect.push((b, a - b));
                            b = a;
                        }
                        None => {
                            plan.protect.push((b, ce - b));
                            b = ce;
                        }
                    }
                }
                plan.refused.push(if used_by_nodes.first_overlap(cs, ce).is_some() {
                    // A data mapping over live metadata nodes: the node
                    // blocks follow their tree (CoW may free them); the
                    // mapping is corrupt either way and is only reported.
                    format!(
                        "blocks ({cs}, {cl}) mapped by inode {ino} overlap live metadata nodes (cross-link; uncovered blocks kept allocated; not repaired)"
                    )
                } else {
                    format!(
                        "blocks ({cs}, {cl}) mapped by inode {ino} lack a clean extent item (kept allocated, not repaired)"
                    )
                });
                continue;
            }
            plan.extra.extend(item.map(|item| (cs, cl, item)));
        }
        // Whoever looks for an extent would find a wrong item that begins in it. What
        // could still be that of a tree that cannot be read stays, and so does its block.
        let mut known = covered.clone();
        for &(s, l, _) in &plan.extra {
            known.insert(s, l);
        }
        for k in wrong {
            let b = k.objectid;
            if !plan.incomplete || known.contains_any(b, b.saturating_add(1)) {
                try_push(&mut plan.wrong, k)?;
            } else if in_region(&mut self.store, b, 1) {
                try_push(&mut plan.protect, (b, 1))?;
            }
        }
        if plan.incomplete && !plan.overlap {
            self.protect_unexplained(&mut plan, covered, off)?;
        }
        Ok(plan)
    }

    /// The one data extent item that has some of these blocks, if there are not several.
    fn short_item(&mut self, from: u64, to: u64) -> Result<Option<(Key, ExtentItem)>> {
        let lo = Key::new(from.saturating_sub(MAX_EXTENT_BLOCKS), 0, 0);
        let hi = Key::new(to - 1, u8::MAX, u64::MAX);
        let mut items = self.store.range(EXTENT_TREE, lo, hi, usize::MAX)?;
        items.retain(|(k, _)| k.ty == T_EXTENT && k.objectid.saturating_add(k.offset) > from);
        let [(k, v)] = &items[..] else {
            return Ok(None);
        };
        let item = but_no_mem(ExtentItem::decode(k, v))?;
        Ok(item.filter(|i| !i.is_node()).map(|i| (*k, i)))
    }

    /// While the view is incomplete, a block without an extent item is in use too
    /// if it has a checksum or is not free: its item may be lost. `covered` holds
    /// the existing extents.
    #[inline(never)]
    fn protect_unexplained(
        &mut self,
        plan: &mut ExtentPlan,
        covered: RangeSet,
        off: &OffLimits,
    ) -> Result<()> {
        let mut known = covered;
        for &(s, l, _) in &plan.extra {
            known.insert(s, l);
        }
        for &(s, l) in &plan.protect {
            known.insert(s, l);
        }
        let mut data = self.checksummed()?;
        for (s, l) in known.iter() {
            data.remove(s, l);
        }
        for (s, l) in data.iter() {
            known.insert(s, l);
            plan.protect.push((s, l));
        }
        // (Whoever computes the bitmaps leaves the others as they are.)
        for (s, l) in self
            .store
            .free_runs()?
            .into_iter()
            .chain(self.store.lost_runs()?)
        {
            known.insert(s, l);
        }
        let gaps = self.gaps_in_groups(&known)?;
        let kept = data.blocks() + gaps.iter().map(|g| g.1).sum::<u64>();
        if kept > 0 {
            plan.refused.push(format!(
                "{kept} blocks are neither free nor in an extent: kept allocated, as they may belong to {}",
                off.hidden_user()
            ));
        }
        Ok(())
    }
}
