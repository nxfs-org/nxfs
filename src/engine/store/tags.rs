// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    /// Pointer to the tag tree of the unlocked subvolume `subvol`; `None` if
    /// there is none yet (no data block was ever written).
    #[inline(never)]
    pub(crate) fn tag_tree_root(&self, subvol: u64) -> Result<Option<TreePtr>> {
        if !self.is_root_unlocked(subvol) {
            return Err(NxfsError::Locked);
        }
        if let Some(t) = &self.txn
            && let Some(p) = t.roots.get(&tag_tree_id(subvol))
        {
            return Ok(Some(*p));
        }
        let owner = self.map_tree(subvol);
        let val = self
            .get_in(
                owner,
                self.root_but_of_tags(owner)?,
                &Key::new(0, T_CRYPT_META, 0),
            )?
            .ok_or(NxfsError::Corrupted)?;
        let root = super::super::fs::CryptMetaItem::decode(&val)?.tags;
        Ok((!root.is_none()).then_some(root))
    }

    /// Ensure unlocked root `subvol` has a live tag tree in the running
    /// transaction, creating its empty root leaf lazily on the first data
    /// block. Returns its internal `Store` tree id (`tag_tree_id(subvol)`).
    #[inline(never)]
    pub(super) fn ensure_tag_tree(&mut self, subvol: u64) -> Result<u64> {
        let tt = tag_tree_id(subvol);
        self.copy_way_to_tags(tt)?;
        self.ensure_tree(tt, TreeSort::Tags, subvol)?;
        Ok(tt)
    }

    /// Before the first change of the tag tree `tt` in a transaction, also one that makes
    /// it. The commit puts the new pointer to it into the item CRYPT_META: the path to
    /// that is copied now, so that nothing is added then (SPACE 3, lemma 2).
    #[inline(never)]
    pub(super) fn copy_way_to_tags(&mut self, tt: u64) -> Result<()> {
        let root = self.root_of(tt);
        if matches!(root, Ok(p) if p.generation == self.txn()?.tgen) {
            return Ok(());
        }
        let copied = self.cow_path(tag_tree_owner(tt), &Key::new(0, T_CRYPT_META, 0));
        self.poison_on(copied).map(|_| ())
    }

    /// Make the tree `tree` with an empty root leaf if it does not exist yet.
    pub(super) fn ensure_tree(&mut self, tree: u64, sort: TreeSort, owner: u64) -> Result<()> {
        match self.root_of(tree) {
            Err(NxfsError::NotFound) => {}
            r => return r.map(|_| ()),
        }
        let nb = self.alloc_meta(owner, 0)?;
        self.put_dirty(nb, DirtyNode::new(Node::empty(sort, owner)))?;
        self.set_root(tree, nb, 0)
    }

    /// A tree of a later version (16 to 255), empty.
    #[cfg(test)]
    pub(crate) fn test_add_tree(&mut self, tree: u64) -> Result<()> {
        let nb = self.alloc_meta(tree, 0)?;
        self.put_dirty(nb, DirtyNode::new(Node::empty(TreeSort::Plain, tree)))?;
        self.set_root(tree, nb, 0)
    }
}
