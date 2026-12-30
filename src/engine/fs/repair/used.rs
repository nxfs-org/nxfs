// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::window::Checksums;

impl<D: BlockDevice> Volume<D> {
    /// Mark every block in use as used in the bitmaps, as far as the
    /// extent tree and the readable parts of all trees show them. Blocks that
    /// are neither free nor in use stay as they are. `false`: free space
    /// cannot be corrected, nothing was written, and repair must stop.
    #[inline(never)]
    pub(super) fn unlist_used_blocks(
        &mut self,
        off: &OffLimits,
        log: &mut RepairLog,
    ) -> Result<bool> {
        let mut used = RangeSet::default();
        let mut free = RangeSet::default();
        let places = self.item_places()?;
        if places.overlap {
            log.refused.push(
                "extent items overlap (double allocation); repair stopped, nothing written".into(),
            );
            return Ok(false);
        }
        let extents = places.items;
        let mut seen = BTreeSet::new();
        for t in self.repair_trees(off)? {
            let mut blocks: Vec<(u64, u64)> = Vec::new();
            let mut bad: Vec<u64> = Vec::new();
            self.walk_past_damage(
                t,
                &mut seen,
                &mut |b, n, first| {
                    blocks.push((b, 1));
                    if first
                        && t >= FIRST_SUBVOL
                        && let super::super::super::node::Body::Leaf(items) = &n.body
                    {
                        for (k, v) in items {
                            push_mapped_runs(k, v, &mut blocks)?;
                        }
                    }
                    Ok(())
                },
                &mut bad,
            )?;
            blocks.extend(bad.into_iter().map(|b| (b, 1)));
            for (s, l) in blocks {
                // fsck reports mappings outside the data region.
                if l > 0 && self.store.run_end(s, l).is_ok() {
                    used.insert(s, l);
                }
            }
        }
        for (_, top) in self.locked_top_nodes(off)? {
            used.insert(top.block, 1);
        }
        for (s, l) in extents.iter() {
            used.insert(s, l);
        }
        let incomplete = !off.view_complete();
        if incomplete {
            for (s, l) in self.checksummed()?.iter() {
                used.insert(s, l);
            }
        }
        for (s, l) in self.store.free_runs()? {
            free.insert(s, l);
        }
        let listed = free.blocks();
        for (s, l) in used.iter() {
            free.remove(s, l);
        }
        let wrong = listed - free.blocks();
        // Wrong counters stop an allocation as well.
        let miscounted = !self.store.counters_agree()?;
        if wrong == 0 && !miscounted && places.strays.is_empty() {
            return Ok(true);
        }
        // Everything else outside the extents keeps its present state.
        let protect: Vec<(u64, u64)> = if incomplete {
            used.iter().collect()
        } else {
            let mut known = extents;
            // A lost bitmap says nothing. All that uses a block can be seen, so what is
            // not in use there is free: else a salvage had no room at all if that is the
            // only group for nodes.
            for (s, l) in self.store.lost_runs()? {
                free.insert(s, l);
            }
            for (s, l) in used.iter() {
                free.remove(s, l);
            }
            for (s, l) in free.iter() {
                known.insert(s, l);
            }
            self.gaps_in_groups(&known)?
        };
        let strays = places.strays;
        match self.txn_now(Class::Freeing, |v| {
            v.store.rebuild_free_space(&protect, incomplete)?;
            v.remove_strays(&strays)
        }) {
            Ok(said) => log.actions.extend(said),
            Err(NxfsError::Corrupted) => {
                log.refused
                    .push("damaged block-group items; repair stopped, nothing written".into());
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        if wrong > 0 {
            log.actions
                .push(format!("bitmaps: {wrong} blocks in use were shown as free"));
        }
        if miscounted && self.store.counters_agree()? {
            log.actions
                .push("a bitmap or the numbers of used blocks were wrong: worked out again".into());
        }
        Ok(true)
    }

    /// The blocks in the block groups that have a checksum.
    pub(crate) fn checksummed(&mut self) -> Result<RangeSet> {
        let mut out = RangeSet::default();
        if !self.store.has_csum_tree()? {
            return Ok(out);
        }
        let mut groups = RangeSet::default();
        for (s, l) in self.store.block_groups()? {
            let (from, to) = self.store.space_of(s, l);
            groups.insert(from, to - from);
        }
        self.store
            .range_visit(CSUM_TREE, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                if k.ty == T_CSUM
                    && let Ok(item) = Checksums::parse(*k, v)
                {
                    let blocks = item.iter().map(|(b, _)| b);
                    for b in blocks.filter(|&b| groups.contains_any(b, b + 1)) {
                        out.insert(b, 1);
                    }
                }
                Ok(true)
            })?;
        Ok(out)
    }

    /// Remove extent items of blocks that have none (`ItemPlaces::strays`). The
    /// blocks stay in use.
    pub(super) fn remove_strays(&mut self, strays: &[Key]) -> Result<Option<String>> {
        for k in strays {
            self.store.delete(EXTENT_TREE, k)?;
        }
        Ok((!strays.is_empty()).then(|| {
            format!(
                "removed {} extent items of blocks that have none (nodes of the volume's own trees, bitmaps, old ends)",
                strays.len()
            )
        }))
    }

    /// The runs inside the block groups that neither `known`, a node of the
    /// volume's own trees nor a bitmap covers.
    pub(super) fn gaps_in_groups(&mut self, known: &RangeSet) -> Result<Vec<(u64, u64)>> {
        let mut gaps = Vec::new();
        let mut known = known.clone();
        for (s, l) in self.store.fixed_runs()? {
            known.insert(s, l);
        }
        for n in &self.store.volume_nodes()?.nodes {
            known.insert(n.block, 1);
        }
        // (Damaged group items stop the rebuild itself.)
        for (gs, gl) in self.store.block_groups()? {
            let (mut s, ge) = self.store.space_of(gs, gl);
            while s < ge {
                let next = match known.first_overlap(s, ge) {
                    Some((a, e)) if a <= s => {
                        s = e;
                        continue;
                    }
                    Some((a, _)) => a,
                    None => ge,
                };
                gaps.push((s, next - s));
                s = next;
            }
        }
        Ok(gaps)
    }
}
