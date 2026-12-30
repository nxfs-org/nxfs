// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::drop::{Rest, cut_before, is_whole, keep_readable};
use super::*;

impl<D: BlockDevice> Store<D> {
    /// What the items of the last commit are compared with.
    /// The volume has a feature that this version does not know.
    pub(crate) fn later(&self) -> bool {
        self.later
    }

    pub(crate) fn item_volume(&self) -> crate::format::items::Volume {
        crate::format::items::Volume {
            generation: self.committed.generation,
            end_block: self.data_end(),
            group_blocks: self.label.block_group_blocks,
            later: self.later,
        }
    }

    /// Walk `tree`, calling `f(block, &node, first_visit)` for every parent
    /// pointer; a node already visited (shared, possibly through another
    /// tree in `seen`) is reported again but not descended into.
    pub fn walk_shared(
        &mut self,
        tree: u64,
        seen: &mut dyn SeenBlocks,
        f: &mut dyn FnMut(u64, &Node, bool) -> Result<()>,
    ) -> Result<()> {
        let mut first_error = None;
        self.walk_shared_resilient(tree, seen, f, &mut |_, error| {
            first_error.get_or_insert(error);
        })?;
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    /// Best-effort shared-tree walk: unreadable/invalid nodes are reported
    /// with the parent's expected fence range and skipped, while sibling
    /// subtrees continue to be checked. Root lookup failures still return, and so
    /// does `NoMem`: it says nothing about the node.
    pub fn walk_shared_resilient(
        &mut self,
        tree: u64,
        seen: &mut dyn SeenBlocks,
        f: &mut dyn FnMut(u64, &Node, bool) -> Result<()>,
        bad: &mut dyn FnMut(Expect, NxfsError),
    ) -> Result<()> {
        let tree = self.map_tree(tree);
        let Rest::From(root, cursor) = self.rest_of(tree)? else {
            return Ok(());
        };
        // Of a tree that is being deleted, what is damaged is no finding: the
        // deletion passes it over, and then it is a leak.
        let deleted = cursor.is_some();
        // With the cursor: the nodes on the path to it.
        let mut stack = alloc::vec![(root, cursor)];
        let mut steps = 0u64;
        while let Some((exp, cursor)) = stack.pop() {
            steps += 1;
            if steps > 1 << 32 {
                bad(exp, NxfsError::Corrupted);
                return Ok(());
            }
            // (The deletion comes to this node only now: it is whole, and it can be one
            // that another tree has too.)
            let cursor = cursor.filter(|at| !is_whole(&exp, at));
            // (A node of which a part is left here can be whole in another tree. So that
            // one comes first, `fsck::tree_ids`, and must not miss it in any case.)
            let first = match cursor {
                Some(_) => !seen.has_block(exp.block),
                None => seen.insert_block(exp.block),
            };
            let mut n = match self.load_held(&exp) {
                Ok(n) => n,
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(NxfsError::Corrupted) if deleted => continue,
                Err(error) => {
                    bad(exp, error);
                    continue;
                }
            };
            if let Some(at) = &cursor {
                cut_before(&mut n, at)?;
            }
            if deleted {
                keep_readable(&mut n, self.later)?;
            }
            f(exp.block, &n, first)?;
            if first && !n.is_leaf() {
                for i in 0..n.len() {
                    let on_path = cursor.filter(|_| i == 0);
                    stack.push((Self::child_expect(&n, i)?, on_path));
                }
            }
        }
        Ok(())
    }

    /// Resilient, key-ordered leaf walk starting at `start`. Child subtrees
    /// whose exclusive upper fence is at most `start` are skipped. The
    /// callback returns false to stop after its current leaf. `NoMem` ends the walk.
    pub fn walk_leaves_resilient_from(
        &mut self,
        tree: u64,
        start: &Key,
        seen: &mut dyn SeenBlocks,
        f: &mut dyn FnMut(&Node) -> Result<bool>,
        bad: &mut dyn FnMut(Expect, NxfsError),
    ) -> Result<()> {
        let tree = self.map_tree(tree);
        let root = self.root_of(tree)?;
        let mut stack = alloc::vec![self.root_expect_for(tree, root)?];
        let mut steps = 0u64;
        while let Some(exp) = stack.pop() {
            if exp.high.is_some_and(|high| high <= *start) {
                continue;
            }
            steps += 1;
            if steps > 1 << 32 {
                bad(exp, NxfsError::Corrupted);
                return Ok(());
            }
            #[cfg(any(test, feature = "test-internals"))]
            TEST_SALVAGE_WALK_LOADS.with(|count| count.set(count.get() + 1));
            let first = seen.insert_block(exp.block);
            let n = match self.load_held(&exp) {
                Ok(n) => n,
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(error) => {
                    bad(exp, error);
                    continue;
                }
            };
            if n.is_leaf() {
                if first && !f(&n)? {
                    return Ok(());
                }
            } else if first {
                for i in (0..n.len()).rev() {
                    let child = Self::child_expect(&n, i)?;
                    if child.high.is_none_or(|high| high > *start) {
                        stack.push(child);
                    }
                }
            }
        }
        Ok(())
    }

    /// Walk every node of `tree`, calling `f(level, block, &node)`.
    pub fn walk(&mut self, tree: u64, f: &mut dyn FnMut(u64, &Node) -> Result<()>) -> Result<()> {
        let mut seen = BTreeSet::new();
        let mut bad = Ok(());
        self.walk_shared_resilient(
            tree,
            &mut seen,
            &mut |block, n, first| match first {
                true => f(block, n),
                false => Err(NxfsError::Corrupted),
            },
            &mut |_, e| {
                if bad.is_ok() {
                    bad = Err(e);
                }
            },
        )?;
        bad
    }
}
