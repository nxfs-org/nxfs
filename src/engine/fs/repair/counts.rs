// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Every extent item (`None`: it cannot be decoded) with the number of references
    /// all trees hold to it, counted as fsck counts them. Items that do not
    /// decode are not counted (`OffLimits::unread`).
    pub(super) fn count_references(
        &mut self,
        off: &OffLimits,
    ) -> Result<Vec<(Key, Option<ExtentItem>, u64)>> {
        // Live nodes and data references (per distinct leaf).
        let mut seen = BTreeSet::new();
        let mut parents: BTreeMap<u64, u64> = BTreeMap::new();
        let mut leaf_starts: Vec<u64> = Vec::new();
        // (No extent item belongs to a node of the volume's own trees.)
        for t in self.repair_trees(off)? {
            if is_volume_tree(t) {
                continue;
            }
            let mut bad = Vec::new();
            self.walk_users(t, off, &mut seen, &mut bad, &mut |b, n, first| {
                *parents.entry(b).or_default() += 1;
                if first
                    && n.owner >= FIRST_SUBVOL
                    && let super::super::super::node::Body::Leaf(items) = &n.body
                {
                    for (k, v) in items {
                        let refs = but_no_mem(leaf_data_refs(k, v))?;
                        leaf_starts.extend(refs.unwrap_or_default().iter().map(|m| m.start));
                    }
                }
                Ok(())
            })?;
            for b in bad {
                *parents.entry(b).or_default() += 1;
            }
        }
        // (The root node of one that cannot be decided or read can be a snapshot's too.)
        for (_, top) in self.locked_top_nodes(off)? {
            *parents.entry(top.block).or_default() += 1;
        }
        let extents: Vec<(Key, Vec<u8>)> = self
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)?
            .into_iter()
            .filter(|(k, _)| k.ty == T_EXTENT)
            .collect();
        let mut counts: BTreeMap<u64, u64> = BTreeMap::new();
        // (One with a key that cannot be right has no blocks.)
        let mut places: Vec<Key> = Vec::new();
        for (k, _) in &extents {
            if self.store.extent_end(k.objectid, k.offset)?.is_some() {
                try_push(&mut places, *k)?;
            }
        }
        for m in leaf_starts {
            // Extents are sorted by start: the candidate is the last one
            // starting at or before m (binary search, not a linear scan).
            let i = places.partition_point(|k| k.objectid <= m);
            if let Some(k) = i.checked_sub(1).map(|i| &places[i])
                && m < k.objectid.saturating_add(k.offset)
            {
                *counts.entry(k.objectid).or_default() += 1;
            }
        }
        Ok(extents
            .into_iter()
            .map(|(k, v)| {
                let item = ExtentItem::decode(&k, &v).ok();
                let of = |m: &BTreeMap<u64, u64>| m.get(&k.objectid).copied().unwrap_or(0);
                let found = match &item {
                    Some(i) if i.is_node() => of(&parents),
                    Some(_) => of(&counts),
                    None => of(&parents).max(of(&counts)),
                };
                (k, item, found)
            })
            .collect())
    }

    /// The number of extents whose reference count is too low; with `raise`
    /// they get the right one.
    #[inline(never)]
    pub(super) fn raise_low_refcounts(
        &mut self,
        raise: bool,
        off: &OffLimits,
        log: &mut RepairLog,
    ) -> Result<usize> {
        let low: Vec<(u64, u64, u64)> = self
            .count_references(off)?
            .into_iter()
            // (Also if the owner cannot be read: there are as many as were found at least.)
            .filter_map(|(k, item, found)| item.map(|i| (k.objectid, i.refcount, found)))
            .filter(|&(_, stored, found)| found > stored)
            .collect();
        if raise && !low.is_empty() {
            let cost = Cost {
                extents: 1,
                ..Cost::NONE
            };
            let left = self.in_steps(Class::Freeing, &cost, &low, |v, &(start, _, found)| {
                v.store.set_extent_refcount(start, found)
            })?;
            for (i, (start, stored, found)) in low.iter().enumerate() {
                if left.binary_search(&i).is_err() {
                    log.actions.push(format!(
                        "extent {start}: refcount {stored} -> {found} (raised by option)"
                    ));
                }
            }
            if !left.is_empty() {
                log.refused.push(format!(
                    "{} extents have more references than their count says, and there is no room to correct that: whatever frees something could free data in use, and so could a read-write mount",
                    left.len()
                ));
                return Err(NxfsError::NoSpace);
            }
        }
        Ok(low.len())
    }

    /// Extents with more references than their count says.
    #[cfg(test)]
    pub(crate) fn test_low_counts(&mut self) -> usize {
        let mut off = OffLimits::default();
        off.odd = self.find_odd_items(&off).unwrap();
        self.raise_low_refcounts(false, &off, &mut RepairLog::default())
            .unwrap()
    }
}
