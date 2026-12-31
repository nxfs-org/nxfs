// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The volume's own trees: root, extent, group, checksum and device tree
//! (FORMAT 7). Their nodes have no extent items; whoever has to know them all
//! finds them here, by a walk from the slot.

use super::*;

/// A node of a volume tree, as the pointer to it says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VolumeNode {
    pub(crate) block: u64,
    pub(crate) tree: u64,
    pub(crate) level: u8,
    pub(crate) generation: u64,
    pub(crate) crc: u32,
}

/// All of them, by block.
#[derive(Clone, Debug, Default)]
pub(crate) struct VolumeNodes {
    generation: u64,
    pub(crate) nodes: Vec<VolumeNode>,
    /// Every inner node could be read, so that these are all.
    pub(crate) complete: bool,
}

impl<D: BlockDevice> Store<D> {
    /// The volume trees that there are.
    pub(crate) fn volume_trees(&self) -> &'static [u64] {
        const ALL: [u64; 5] = [ROOT_TREE, EXTENT_TREE, GROUP_TREE, CSUM_TREE, DEVICE_TREE];
        if self.is_pool() { &ALL } else { &ALL[..4] }
    }

    /// Nodes of all volume trees as of the last commit. Reads their inner nodes
    /// only. What cannot be read hides what is below it (`complete`).
    #[inline(never)]
    pub(crate) fn volume_nodes(&mut self) -> Result<&VolumeNodes> {
        let generation = self.committed.generation;
        let known = self.volume_nodes.take();
        let known = match known.filter(|v| v.complete && v.generation == generation) {
            Some(v) => v,
            None => self.find_volume_nodes()?,
        };
        Ok(self.volume_nodes.insert(known))
    }

    #[cfg(test)]
    pub(crate) fn test_forget_volume_nodes(&mut self) {
        self.volume_nodes = None;
    }

    fn find_volume_nodes(&self) -> Result<VolumeNodes> {
        let mut out = VolumeNodes {
            generation: self.committed.generation,
            nodes: Vec::new(),
            complete: true,
        };
        for &tree in self.volume_trees() {
            let Some(root) = but_no_mem(self.committed_root(tree))? else {
                out.complete = false;
                continue;
            };
            if root.is_none() {
                continue;
            }
            let top = Self::root_expect(tree, root);
            let mut stack = alloc::vec![top];
            while let Some(e) = stack.pop() {
                let node = VolumeNode {
                    block: e.block,
                    tree,
                    level: e.level,
                    generation: e.generation,
                    crc: e.crc,
                };
                try_push(&mut out.nodes, node)?;
                if e.level == 0 {
                    continue;
                }
                // (A circle ends: each level is one below the last.)
                let read = self.with_node(&e, |n| {
                    for i in 0..n.len() {
                        try_push(&mut stack, Self::child_expect(n, i)?)?;
                    }
                    Ok(())
                });
                out.complete &= but_no_mem(read)?.is_some();
            }
        }
        sort::sort_by_key(&mut out.nodes, |n| n.block);
        // Damage: nothing has two parents here.
        if out.nodes.windows(2).any(|w| w[0].block == w[1].block) {
            out.nodes.dedup_by_key(|n| n.block);
            out.complete = false;
        }
        Ok(out)
    }

    /// Blocks in `[from, to)` that are not free by the bitmaps, or whose bitmap
    /// is lost, and that `known` does not have. (Of bitmaps: none.)
    pub(crate) fn unexplained(
        &mut self,
        from: u64,
        to: u64,
        mut known: RangeSet,
    ) -> Result<Vec<(u64, u64)>> {
        for (s, l) in self.fixed_runs()? {
            known.insert(s, l);
        }
        self.free_parts(from, to, &mut known)?;
        let mut out = Vec::new();
        for (s, l) in self.block_groups()? {
            let (s, e) = self.space_of(s, l);
            let (mut at, end) = (s.max(from), e.min(to));
            while at < end {
                let (a, b) = known.first_overlap(at, end).unwrap_or((end, end));
                if at < a {
                    try_push(&mut out, (at, a - at))?;
                }
                at = b;
            }
        }
        Ok(out)
    }

    /// Root of a volume tree as of the last commit; "none" for a checksum tree
    /// that does not exist.
    fn committed_root(&self, tree: u64) -> Result<TreePtr> {
        let slot = &self.committed;
        Ok(match tree {
            ROOT_TREE => slot.root_tree,
            EXTENT_TREE => slot.extent_tree,
            GROUP_TREE => slot.group_tree,
            DEVICE_TREE => slot.device_tree,
            _ => {
                let key = Key::new(tree, T_ROOT_ITEM, 0);
                let v = self.get_in(ROOT_TREE, slot.root_tree, &key)?;
                v.map_or(Ok(TreePtr::default()), |v| TreePtr::decode_tagged(&v))?
            }
        })
    }

    /// Largest height of a subvolume tree and of a tag tree that can be seen.
    pub(crate) fn known_heights(&mut self) -> Result<[u8; 2]> {
        let mut heights = [0u8; 2];
        for (k, v) in self.range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)? {
            if is_subvol_key(&k) || k == new_tree_key(k.objectid) {
                let Some(root) = but_no_mem(TreePtr::decode_tagged(&v))? else {
                    continue;
                };
                heights[0] = heights[0].max(root.level + 1);
                if self.is_root_unlocked(k.objectid)
                    && let Some(Some(tags)) = but_no_mem(self.tag_tree_root(k.objectid))?
                {
                    heights[1] = heights[1].max(tags.level + 1);
                }
            }
        }
        Ok(heights)
    }
}
