// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The new tree of a salvage that is not finished (REPAIR 4). The item
//! `(subvol, SALVAGE, 0)` has the pointers to it and to the old tree, which the
//! subvolume itself still has.

use super::*;
use crate::format::items::root::{SalvageMut, SalvageRef};
use crate::format::ptr::Ptr40;
use crate::format::registry::SALVAGE;

/// Marks the number of the new tree of a subvolume, in memory only.
const NEW_TREE_BIT: u64 = 1 << 62;

pub(crate) const fn new_tree_id(subvol: u64) -> u64 {
    subvol | NEW_TREE_BIT
}

pub(crate) const fn is_new_tree_id(tree: u64) -> bool {
    tree & (TAG_TREE_BIT | NEW_TREE_BIT) == NEW_TREE_BIT
}

/// The subvolume of a new tree, or `tree` itself.
pub(crate) const fn new_tree_owner(tree: u64) -> u64 {
    match is_new_tree_id(tree) {
        true => tree & !NEW_TREE_BIT,
        false => tree,
    }
}

/// `tree` has a subvolume item with its root pointer.
pub(super) const fn has_subvol_item(tree: u64) -> bool {
    tree >= FIRST_SUBVOL && tree & (TAG_TREE_BIT | NEW_TREE_BIT) == 0
}

pub(crate) fn new_tree_key(subvol: u64) -> Key {
    Key::new(subvol, SALVAGE, 0)
}

/// An item SALVAGE.
#[derive(Clone, Copy)]
pub(crate) struct NewTree {
    pub(crate) root: TreePtr,
    /// Of the tree that it is made from. None while the new one is taken away.
    pub(crate) old: TreePtr,
    /// For the user only.
    pub(crate) copied: u64,
}

impl<D: BlockDevice> Store<D> {
    /// The new tree of subvolume `owner`. `Corrupted` if its item is.
    #[inline(never)]
    pub(crate) fn new_tree(&self, owner: u64) -> Result<Option<NewTree>> {
        let vol = self.item_volume();
        self.with_root_item(&new_tree_key(owner), |v| {
            let Some(v) = v else { return Ok(None) };
            let s = SalvageRef::parse(&vol, v).map_err(|_| NxfsError::Corrupted)?;
            Ok(Some(NewTree {
                root: s.new_tree().0,
                old: s.old_tree().0,
                copied: s.copied(),
            }))
        })
    }

    pub(crate) fn has_new_tree(&self, owner: u64) -> Result<bool> {
        self.get_with_shared(ROOT_TREE, &new_tree_key(owner), |v| Ok(v.is_some()))
    }

    /// The subvolumes with an item SALVAGE.
    pub(crate) fn new_trees(&mut self) -> Result<Vec<u64>> {
        let mut out = Vec::new();
        self.range_visit(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX, |k, _| {
            if (k.ty, k.offset) == (SALVAGE, 0) {
                out.try_reserve(1).map_err(|_| NxfsError::NoMem)?;
                out.push(k.objectid);
            }
            Ok(true)
        })?;
        Ok(out)
    }

    /// Begin a new, empty tree for subvolume `owner`, whose tree is `old`.
    pub(crate) fn begin_new_tree(&mut self, owner: u64, old: TreePtr) -> Result<()> {
        let tree = new_tree_id(owner);
        let block = self.alloc_meta(owner, 0)?;
        let node = Node::new_leaf(owner, Key::MIN, None);
        self.put_dirty(block, DirtyNode::new(node))?;
        self.set_root(tree, block, 0)?;
        let mut item = SalvageRef::blank();
        SalvageMut::over(&mut item)?
            .set_new_tree(Ptr40(TreePtr::open(block, self.txn_gen(), 0, NODE_PLAIN)))
            .set_old_tree(Ptr40(old));
        self.insert(ROOT_TREE, new_tree_key(owner), &item)
    }

    pub(crate) fn set_new_tree_count(&mut self, owner: u64, copied: u64) -> Result<()> {
        self.edit_new_tree(owner, |s| {
            s.set_copied(copied);
        })
    }

    /// From now on it is taken away, and nobody may go on with it.
    pub(crate) fn give_up_new_tree(&mut self, owner: u64) -> Result<()> {
        self.edit_new_tree(owner, |s| {
            s.set_old_tree(Ptr40(TreePtr::NONE));
        })
    }

    fn edit_new_tree(&mut self, owner: u64, f: impl FnOnce(&mut SalvageMut<'_>)) -> Result<()> {
        let key = new_tree_key(owner);
        let mut item = self.get(ROOT_TREE, &key)?.ok_or(NxfsError::Corrupted)?;
        f(&mut SalvageMut::over(&mut item)?);
        self.insert(ROOT_TREE, key, &item)
    }

    /// Remove the item SALVAGE of subvolume `owner`, not the tree.
    pub(crate) fn forget_new_tree(&mut self, owner: u64) -> Result<()> {
        self.delete(ROOT_TREE, &new_tree_key(owner))?;
        self.forget_root(new_tree_id(owner))
    }

    /// The transaction knows the root of `tree` no longer: it has gone, or its item
    /// has another one now.
    pub(crate) fn forget_root(&mut self, tree: u64) -> Result<()> {
        let t = self.txn()?;
        t.roots.remove(&mut t.undo, &tree);
        t.known.forget(tree);
        t.loaded_roots.remove(&mut t.undo, &tree);
        Ok(())
    }

    /// While this is set, the new tree of subvolume `of` stands for its tree in all
    /// that is read and written.
    pub(crate) fn work_in_new_tree(&mut self, of: Option<u64>) {
        self.in_new_tree = of;
    }

    pub(crate) fn is_in_new_tree(&self) -> bool {
        self.in_new_tree.is_some()
    }
}
