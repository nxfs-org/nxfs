// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Numbers in the pointers to nodes, and neighbours that should be one node
//! (REPAIR 3, step 2; SPACE 5).

use super::super::super::fsck::odd_nodes;
use super::*;

/// Paths that are written again in one commit.
const PATHS: usize = 8;

impl<D: BlockDevice> Volume<D> {
    /// Correct every wrong `fill`, and join the neighbours in the extent and device
    /// tree that fit together. The volume trees come first: they need no extent item
    /// for a node that is copied.
    #[inline(never)]
    pub(super) fn correct_fills(&mut self, off: &OffLimits, log: &mut RepairLog) -> Result<()> {
        for tree in self.repair_trees(off)? {
            // (What is being taken away is not written again.)
            let goes = is_new_tree_id(tree)
                || tree >= FIRST_SUBVOL
                    && self
                        .subvol_item(tree)
                        .is_ok_and(|s| s.flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0);
            if goes {
                continue;
            }
            let [wrong, apart] = odd_nodes(&mut self.store, tree)?;
            let (mut left, mut why) = (0, None);
            let passes_over = |e| matches!(e, NxfsError::Corrupted | NxfsError::NoSpace);
            for keys in wrong.chunks(PATHS).chain(apart.chunks(PATHS)) {
                match self.write_paths_again(tree, keys) {
                    Ok(()) => continue,
                    Err(e) if passes_over(e) => {}
                    Err(e) => return Err(e),
                }
                // One after the other: there can be room for one, or only one of them
                // is damaged (like a node whose extent item could not be made again).
                for key in keys.chunks(1) {
                    match self.write_paths_again(tree, key) {
                        Ok(()) => {}
                        Err(e) if passes_over(e) => (left, why) = (left + 1, Some(e)),
                        Err(e) => return Err(e),
                    }
                }
            }
            if let Some(why) = why {
                log.refused.push(format!(
                    "tree {tree}: {left} pointers with a wrong number of used bytes, or nodes that should be joined, not corrected ({why})"
                ));
            } else if !(wrong.is_empty() && apart.is_empty()) {
                log.actions.push(format!(
                    "tree {tree}: numbers of used bytes in pointers corrected ({}), neighbouring nodes joined ({})",
                    wrong.len(),
                    apart.len()
                ));
            }
        }
        Ok(())
    }
    fn write_paths_again(&mut self, tree: u64, keys: &[Key]) -> Result<()> {
        self.txn_now(Class::Freeing, |v| {
            keys.iter()
                .try_for_each(|k| v.store.write_path_again(tree, k))
        })
    }
}
