// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    /// Snapshot / clone (FORMAT 7.2): copy subvolume `src`'s root
    /// node to a new block owned by `dst` and add one reference to each
    /// child of that root (child nodes, or data extents for a leaf root).
    /// Records `dst`'s root; the caller inserts its subvolume item.
    pub fn clone_subvol(&mut self, src: u64, dst: u64) -> Result<TreePtr> {
        if src < FIRST_SUBVOL || dst < FIRST_SUBVOL || src == dst {
            return Err(NxfsError::Invalid);
        }
        if self.is_encrypted_tree(src) {
            return Err(NxfsError::NotSupported);
        }
        let root = self.root_of(src)?;
        let mut n = self.load_held(&Self::root_expect(src, root))?;
        let nb = self.alloc_meta(dst, n.level)?;
        n.owner = dst;
        self.ref_children(&n, 1)?;
        let level = n.level;
        self.put_dirty(nb, DirtyNode::new(n))?;
        self.set_root(dst, nb, level)?;
        self.root_of(dst)
    }

    /// Free the (empty) root of subvolume `tree` at the end of a drop.
    pub fn free_empty_subvol_root(&mut self, tree: u64) -> Result<()> {
        let root = self.root_of(tree)?;
        let expect = self.root_expect_for(tree, root)?;
        let n = self.load_held(&expect)?;
        if !n.is_leaf() || !n.is_empty() {
            return Err(NxfsError::Invalid);
        }
        self.discard_dirty(root.block)?;
        self.free_blocks(root.block, 1)?;
        let t = self.txn()?;
        t.roots.remove(&mut t.undo, &tree);
        t.known.forget(tree);
        t.loaded_roots.remove(&mut t.undo, &tree);
        Ok(())
    }

    /// The default subvolume of the committed state (FORMAT 7.1): the
    /// default-subvolume item, or 256 when there is none. Its subvolume
    /// item must exist and must not be deleting. Subvolume 256 itself may
    /// be gone after a rollback.
    pub(crate) fn committed_default_subvol(&mut self) -> Result<u64> {
        let id =
            self.get_with_shared(ROOT_TREE, &Key::new(0, T_DEFAULT_SUBVOL, 0), |v| match v {
                Some(v) if v.len() >= 8 => Ok(get_u64(v, 0)),
                Some(_) => Err(NxfsError::Corrupted),
                None => Ok(FIRST_SUBVOL),
            })?;
        if id < FIRST_SUBVOL {
            return Err(NxfsError::Corrupted);
        }
        let later = self.later;
        let (_, flags) = self.get_with_shared(ROOT_TREE, &Key::new(id, T_SUBVOL, 0), |v| {
            super::super::fs::SubvolItem::validate(v.ok_or(NxfsError::Corrupted)?, id, later)
        })?;
        if flags & (super::super::fs::SUBVOL_DELETING | super::super::fs::SUBVOL_RECEIVING) != 0 {
            return Err(NxfsError::Corrupted);
        }
        Ok(id)
    }

    /// Allocate an empty root leaf node for a brand-new plain subvolume `dst`
    /// inside a running transaction (used by full receive).
    pub(crate) fn create_empty_subvol(&mut self, dst: u64) -> Result<TreePtr> {
        if dst < FIRST_SUBVOL {
            return Err(NxfsError::Invalid);
        }
        let nb = self.alloc_meta(dst, 0)?;
        self.put_dirty(nb, DirtyNode::new(Node::new_leaf(dst, Key::MIN, None)))?;
        self.set_root(dst, nb, 0)?;
        self.root_of(dst)
    }

    /// Allocate an empty root leaf node for a brand-new encrypted subvolume
    /// `dst` inside a running transaction. Caller must have temporarily
    /// registered `dst`'s session keys before calling and commit while they
    /// remain registered, so that the commit can encrypt the root.
    pub(crate) fn create_empty_encrypted_subvol(&mut self, dst: u64) -> Result<TreePtr> {
        if dst < FIRST_SUBVOL || !self.is_root_unlocked(dst) {
            return Err(NxfsError::Invalid);
        }
        let nb = self.alloc_meta(dst, 0)?;
        let root = Node::empty(TreeSort::Encrypted, dst);
        self.put_dirty(nb, DirtyNode::new(root))?;
        self.set_root(dst, nb, 0)?;
        self.root_of(dst)
    }

    /// The root pointer of the default subvolume, if it can be mounted.
    fn default_root(&self) -> Result<Option<TreePtr>> {
        use super::super::fs::{SUBVOL_DELETING, SUBVOL_F_ENCRYPTED, SUBVOL_RECEIVING, SubvolItem};
        let id =
            self.get_with_shared(ROOT_TREE, &Key::new(0, T_DEFAULT_SUBVOL, 0), |v| match v {
                Some(v) if v.len() >= 8 => Ok(get_u64(v, 0)),
                Some(_) => Ok(0),
                None => Ok(FIRST_SUBVOL),
            })?;
        if !(FIRST_SUBVOL..crate::format::END_SUBVOL).contains(&id) {
            return Ok(None);
        }
        self.get_with_shared(ROOT_TREE, &Key::new(id, T_SUBVOL, 0), |v| {
            let Some(Ok((root, flags))) = v.map(|v| SubvolItem::to_open(v, id, self.later)) else {
                return Ok(None);
            };
            let not = SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_F_ENCRYPTED;
            Ok((flags & not == 0).then_some(root))
        })
    }

    /// Validate the root nodes of all volume trees.
    #[inline(never)]
    pub(super) fn validate_roots(&mut self) -> Result<()> {
        let r = self.committed.root_tree;
        self.with_node(&Self::root_expect(ROOT_TREE, r), |_| Ok(()))?;
        let mut lvl = r.level;
        for t in [EXTENT_TREE, GROUP_TREE, CSUM_TREE] {
            if t == CSUM_TREE && !self.has_csum_tree()? {
                continue;
            }
            let p = self.root_of(t)?;
            self.with_node(&Self::root_expect(t, p), |_| Ok(()))?;
            lvl = lvl.max(p.level);
        }
        // Its nodes are not looked at: a volume that shows an older commit cannot be
        // repaired, so a subvolume must not lead to that (FORMAT 3.3, step 5).
        if let Some(p) = self.default_root()? {
            lvl = lvl.max(p.level);
        }
        if self.is_pool() {
            let p = self.root_of(DEVICE_TREE)?;
            self.with_node(&Self::root_expect(DEVICE_TREE, p), |_| Ok(()))?;
            lvl = lvl.max(p.level);
        }
        self.max_level = lvl;
        Ok(())
    }
}
