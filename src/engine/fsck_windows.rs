// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The windows of a check: parts of the volume that are compared one after the other,
//! so that memory does not depend on the size of the volume.
//!
//! All trees are read again for each window. Their number therefore follows what has to
//! be kept in memory, the extents, and not the size of the volume: a large volume with
//! few files is one window. Where the extents are, the inner nodes of the extent tree
//! tell: each leaf holds up to about 100 items.

use alloc::vec::Vec;

use super::fallible::try_push;
use super::format::*;
use super::fsck::{CheckOptions, DEFAULT_WINDOW_BLOCKS, Window};
use super::node::{Expect, Node};
use super::store::Store;
use crate::error::{NxfsError, Result};
use crate::storage::BlockDevice;

/// Leaves of the extent tree in one window: about 300,000 extents.
pub(super) const LEAVES: u64 = 4096;

/// The same for a check beside other work: what is compared at the end of a window
/// keeps a lock.
pub(super) const LEAVES_ONLINE: u64 = 1024;

/// Blocks in one window, for the bitmaps of the data check (32 MiB each).
const BLOCKS: u64 = 1 << 28;

/// Windows of a fixed size at most.
const MAX_FIXED: u64 = 4096;

#[cfg(test)]
std::thread_local! {
    /// Instead of `LEAVES` and `LEAVES_ONLINE`.
    pub(super) static TEST_LEAVES: core::cell::Cell<Option<u64>> =
        const { core::cell::Cell::new(None) };
}

/// Chooses the windows while the inner nodes of the extent tree are read, in the order
/// of the keys.
pub(super) struct WindowPlan {
    group: u64,
    end: u64,
    /// Leaves for one window. (Tests take fewer.)
    leaves: u64,
    /// What is still to be read, the next one last.
    stack: Vec<Expect>,
    /// Where windows begin, without the first one.
    starts: Vec<u64>,
    in_window: u64,
}

impl WindowPlan {
    /// `root` is that of the extent tree. `None`: the windows have a fixed size, or the
    /// tree cannot be read.
    pub(super) fn new(
        opts: &CheckOptions,
        group: u64,
        end: u64,
        root: Option<Expect>,
        leaves: u64,
    ) -> Result<Self> {
        let mut plan = Self {
            group: group.max(1),
            end: end.max(1),
            leaves,
            stack: Vec::new(),
            starts: Vec::new(),
            in_window: 0,
        };
        #[cfg(test)]
        if let Some(n) = TEST_LEAVES.get() {
            plan.leaves = n;
        }
        match root.filter(|_| opts.window_blocks == 0) {
            Some(root) if root.level > 0 => try_push(&mut plan.stack, root)?,
            // One leaf.
            Some(_) => {}
            None => plan.fixed(match opts.window_blocks {
                0 => DEFAULT_WINDOW_BLOCKS,
                n => n,
            })?,
        }
        Ok(plan)
    }

    /// Windows of `blocks`, rounded down to whole groups.
    fn fixed(&mut self, blocks: u64) -> Result<()> {
        self.stack = Vec::new();
        self.starts = Vec::new();
        let groups = |blocks: u64| (blocks / self.group).max(1).saturating_mul(self.group);
        let step = groups(blocks).max(groups(self.end.div_ceil(MAX_FIXED)));
        let mut at = step;
        while at < self.end {
            try_push(&mut self.starts, at)?;
            at = at.saturating_add(step);
        }
        Ok(())
    }

    /// Read the next inner node with `load`. `false`: there is none left.
    pub(super) fn step<D: BlockDevice>(
        &mut self,
        load: impl FnOnce(&Expect) -> Result<Node>,
    ) -> Result<bool> {
        let Some(exp) = self.stack.pop() else {
            return Ok(false);
        };
        let children = match load(&exp) {
            Ok(node) => self.children::<D>(&node),
            Err(e) => Err(e),
        };
        match children {
            Ok(()) => Ok(!self.stack.is_empty()),
            Err(NxfsError::NoMem) => Err(NxfsError::NoMem),
            // Damaged: what is below it is not known, but it may be found otherwise.
            Err(_) => self.fixed(DEFAULT_WINDOW_BLOCKS).map(|()| false),
        }
    }

    fn children<D: BlockDevice>(&mut self, node: &Node) -> Result<()> {
        let child = |i| Store::<D>::child_expect_pub(node, i);
        if node.level == 1 {
            for i in 0..node.len() {
                self.leaf(child(i)?.low.objectid)?;
            }
            return Ok(());
        }
        for i in (0..node.len()).rev() {
            try_push(&mut self.stack, child(i)?)?;
        }
        Ok(())
    }

    /// The next leaf, whose first item can be for block `first`.
    fn leaf(&mut self, first: u64) -> Result<()> {
        let from = self.starts.last().copied().unwrap_or(0);
        // The group with this block is the first one of the next window.
        let at = first / self.group * self.group;
        let full = self.in_window >= self.leaves || first.saturating_sub(from) >= BLOCKS;
        if full && at > from && at < self.end {
            try_push(&mut self.starts, at)?;
            self.in_window = 0;
        }
        self.in_window += 1;
        Ok(())
    }

    pub(super) fn windows(&self) -> Result<Vec<Window>> {
        let mut out = Vec::new();
        for i in 0..=self.starts.len() {
            let start = if i == 0 { 0 } else { self.starts[i - 1] };
            let end = self.starts.get(i).copied();
            try_push(
                &mut out,
                Window {
                    start,
                    end: end.unwrap_or(self.end),
                    lo: if i == 0 {
                        Key::MIN
                    } else {
                        Key::new(start, 0, 0)
                    },
                    hi: end.map_or(Key::MAX, |end| Key::new(end, 0, 0)),
                    first: i == 0,
                    last: end.is_none(),
                },
            )?;
        }
        Ok(out)
    }
}
