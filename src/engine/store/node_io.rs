// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// The child of `n` that is responsible for `key`.
pub(super) fn child_index(n: &Node, key: &Key) -> usize {
    match &n.body {
        Body::Internal(v) => match v.binary_search_by(|(k, _)| k.cmp(key)) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        },
        Body::Leaf(_) => 0,
    }
}

/// Whether the limit `a` comes before `b` (`None`: no limit).
fn ends_before(a: Option<Key>, b: Option<Key>) -> bool {
    a.is_some_and(|a| b.is_none_or(|b| a < b))
}

impl<D: BlockDevice> Store<D> {
    pub(crate) fn root_expect_pub(owner: u64, p: TreePtr) -> Expect {
        Self::root_expect(owner, p)
    }

    pub(crate) fn child_expect_pub(parent: &Node, i: usize) -> Result<Expect> {
        Self::child_expect(parent, i)
    }

    /// `load_held` for `send`, which reads no encrypted tree.
    pub(crate) fn load_node(&self, exp: &Expect) -> Result<Node> {
        self.load_held(exp).map(HeldNode::into_inner)
    }

    /// A node the caller may change: a dirty node is copied, a clean one is
    /// read through the cache (`read_clean`) and copied.
    pub(super) fn load_held(&self, exp: &Expect) -> Result<HeldNode> {
        if let Some(t) = &self.txn
            && let Some(dn) = t.dirty.get(&exp.block)
        {
            if !Self::fits(&dn.node, exp) {
                return Err(NxfsError::Corrupted);
            }
            return dn.node.try_clone();
        }
        NodeArc::try_unwrap_or_clone(self.read_clean(exp)?)
    }

    /// Identity and limits of `n` match what its parent expects.
    #[inline]
    pub(super) fn fits(n: &Node, exp: &Expect) -> bool {
        exp.may_have_node_of(n.sort, n.owner)
            && n.level == exp.level
            && n.low == exp.low
            && n.high == exp.high
    }

    /// Whether the cached node can be used for `exp`: `Corrupted` if it is
    /// another one than the pointer means. `false`: it is, but its limits are
    /// not those that `exp` gives it (two trees share it and give it different
    /// ones), or a root is wanted and nobody has seen that it has none.
    fn cached_fits(origin: &Origin, n: &Node, exp: &Expect) -> Result<bool> {
        if origin.ptr != exp.ptr() || !exp.may_have_node_of(n.sort, n.owner) {
            return Err(NxfsError::Corrupted);
        }
        Ok(Self::fits(n, exp) && (origin.as_root || !exp.root))
    }

    /// A clean (committed) node: from the cache, or read from the device,
    /// checked, and cached. Takes `&self`: the cache cell is held only for the
    /// map lookup and the insert, never across the device read.
    #[inline(never)]
    pub(super) fn read_clean(&self, exp: &Expect) -> Result<NodeArc> {
        let cached = self.nc.with(|c| c.get(exp.block));
        let mut keep = true;
        if let Some((origin, node)) = cached {
            // A cache hit is validated like a read.
            if Self::cached_fits(&origin, &node, exp)? {
                return Ok(node);
            }
            // Its parent gives it more keys than before: a neighbour is gone.
            if !exp.root && exp.low <= node.low && !ends_before(exp.high, node.high) {
                let mut wide = NodeArc::try_unwrap_or_clone(node)?;
                wide.set_limits(exp.low, exp.high);
                let node = NodeArc::try_new(wide)?;
                self.nc.with(|c| c.put(origin, NodeArc::clone(&node)));
                return Ok(node);
            }
            // This tree gets its own copy, checked against its limits.
            keep = false;
        }
        if exp.block < FIRST_DATA_BLOCK || exp.block >= self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        let mut buf = self.nc.with(|c| c.try_take_scratch())?;
        let read = self.decode_copies(exp, &mut buf);
        if matches!(read, Err(NxfsError::Corrupted))
            && let Some(n) = self.stand_in_for(exp)?
        {
            // (Not into the cache: nobody may change it.)
            self.nc.with(|c| c.put_scratch(buf));
            return NodeArc::try_new(n);
        }
        self.nc.with(|c| {
            c.put_scratch(buf);
            let (n, corrected) = read.inspect_err(|&e| {
                c.note_unread(exp.block, e);
                c.note_bad(exp.block, Some(exp.owner), e);
            })?;
            if corrected {
                c.note_corrected(exp.block, Some(exp.owner));
            }
            let node = NodeArc::try_new(n)?;
            if keep {
                let origin = Origin {
                    ptr: exp.ptr(),
                    as_root: exp.root,
                };
                c.put(origin, NodeArc::clone(&node));
            }
            Ok(node)
        })
    }

    /// A clean node to change: moved out of the cache, or read without caching
    /// it. Its block is on its way out of this tree, so keeping a second copy
    /// would only cost memory and the time to make it. If the change is undone,
    /// or a snapshot shares the node, it is read again.
    #[inline(never)]
    pub(super) fn take_clean(&mut self, exp: &Expect) -> Result<HeldNode> {
        if let Some((origin, n)) = self.nc.get_mut().take(exp.block)
            && Self::cached_fits(&origin, &n, exp)?
        {
            return NodeArc::try_unwrap_or_clone(n);
        }
        if exp.block < FIRST_DATA_BLOCK || exp.block >= self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        let mut buf = self.nc.get_mut().try_take_scratch()?;
        let read = self.decode_copies(exp, &mut buf);
        let cache = self.nc.get_mut();
        cache.put_scratch(buf);
        let (n, corrected) = read.inspect_err(|&e| {
            cache.note_unread(exp.block, e);
            cache.note_bad(exp.block, Some(exp.owner), e);
        })?;
        if corrected {
            cache.note_corrected(exp.block, Some(exp.owner));
        }
        cache.keep_room(n.heap_bytes());
        Ok(n.into())
    }

    /// The node in `buf`, if it is the one that `exp` means.
    fn decode_node(&self, exp: &Expect, buf: &mut [u8; BLOCK]) -> Result<Node> {
        let uuid = &self.label.volume_uuid;
        let exp = &Expect {
            later: self.later,
            ..*exp
        };
        if exp.sort.is_plain() {
            return Node::decode(buf, uuid, exp);
        }
        let keys = self.get_crypt_keys(exp.owner).ok_or(NxfsError::Locked)?;
        closed_node::open(&keys.node, buf, uuid, exp)
    }

    #[inline(never)]
    fn decode_copies(&self, exp: &Expect, buf: &mut [u8; BLOCK]) -> Result<(Node, bool)> {
        self.first_good_copy(exp.block, buf, |b| self.decode_node(exp, b))
    }

    /// Read `block` into `buf` and look at it with `accept`. A redundant device
    /// (pool mirror) may hold a good copy where the first one is not: what the
    /// first copy that is accepted gives is returned (FORMAT 4), with
    /// `true` if it was not the first.
    pub(super) fn first_good_copy<R>(
        &self,
        block: u64,
        buf: &mut [u8; BLOCK],
        accept: impl Fn(&mut [u8; BLOCK]) -> Result<R>,
    ) -> Result<(R, bool)> {
        let copies = self.dev.copies(block);
        let first = match self.read_raw_into(block, buf) {
            // (Another one can be read, perhaps.)
            Err(NxfsError::Io) if copies > 1 => Err(NxfsError::Io),
            r => r.and_then(|()| accept(buf)),
        };
        let mut e = match first {
            Ok(r) => return Ok((r, false)),
            // Memory was short: that says nothing about the node. No other copy
            // helps against a missing key either.
            Err(e @ (NxfsError::NoMem | NxfsError::Locked)) => return Err(e),
            Err(e) => e,
        };
        // A copy of a later version is the node that is meant, whatever the
        // other copies are.
        let mut later = e == NxfsError::NotSupported;
        // It is damaged only if every copy could be read: one that the device
        // cannot read now may be good.
        if self.dev.copies_missing(block) {
            e = NxfsError::Io;
        }
        for i in (0..copies).filter(|_| copies > 1) {
            if but_no_mem_dev(self.dev.read_copy(block, i, buf))?.is_none() {
                e = NxfsError::Io;
                continue;
            }
            match accept(buf) {
                Ok(r) => return Ok((r, true)),
                Err(NxfsError::NoMem) => return Err(NxfsError::NoMem),
                Err(e) => later |= e == NxfsError::NotSupported,
            }
        }
        Err(match e {
            // (Without such a feature it is damage, COMPATIBILITY 5.)
            NxfsError::NotSupported if self.unknown_is_damage => NxfsError::Corrupted,
            _ if later && !self.unknown_is_damage => NxfsError::NotSupported,
            e => e,
        })
    }

    /// Run `f` on the node behind `exp` without copying it: a dirty node is
    /// borrowed, a clean one is shared from the cache.
    pub(super) fn with_node<R>(
        &self,
        exp: &Expect,
        f: impl FnOnce(&Node) -> Result<R>,
    ) -> Result<R> {
        if let Some(t) = &self.txn
            && let Some(dn) = t.dirty.get(&exp.block)
        {
            return if Self::fits(&dn.node, exp) {
                f(&dn.node)
            } else {
                Err(NxfsError::Corrupted)
            };
        }
        let node = self.read_clean(exp)?;
        f(&node)
    }

    /// Empty the cache and its byte count together (a
    /// cleared cache must not keep counting freed bytes).
    pub(super) fn cache_clear(&mut self) {
        self.nc.get_mut().clear();
    }

    /// Set the node-cache capacity, in nodes. The heap a
    /// mount uses grows with it (`docs/API.md` 7); `set_cache_bytes`
    /// bounds it in bytes. A smaller cap costs reads from the device. 0
    /// disables the cache.
    pub fn set_cache_limit(&mut self, n: usize) {
        self.nc.get_mut().set_limit(n);
    }

    /// Set the node-cache capacity in heap bytes (`usize::MAX`: no byte
    /// limit).
    pub fn set_cache_bytes(&mut self, n: usize) {
        self.nc.get_mut().set_bytes_limit(n);
    }

    /// Set the most heap bytes for the bitmaps of the free space (`usize::MAX`: no
    /// limit). What one transaction changes stays in memory all the same.
    pub fn set_bitmap_bytes(&mut self, n: usize) {
        self.bitmap_bytes = n;
    }

    /// The node-cache capacity in bytes (`usize::MAX`: none).
    pub fn cache_bytes_limit(&self) -> usize {
        self.nc.with(|c| c.bytes_limit)
    }

    /// Heap bytes the node cache holds now (`Node::heap_bytes` of each
    /// cached node).
    pub fn cache_bytes(&self) -> usize {
        self.nc.with(|c| c.bytes)
    }

    /// Clean nodes currently held in the node cache.
    pub fn cache_nodes(&self) -> usize {
        self.nc.with(|c| c.len())
    }

    /// Clean nodes currently held in the node cache, without copying the cache
    /// cell when the caller has exclusive access.
    pub fn cache_nodes_mut(&mut self) -> usize {
        self.nc.get_mut().len()
    }

    /// Evict up to `nr` clean cached nodes without allocating or doing I/O.
    /// Dirty nodes in a running transaction are never touched. Returns how many
    /// nodes were evicted.
    pub fn shrink_cache(&mut self, nr: usize) -> usize {
        self.nc.get_mut().shrink(nr)
    }

    /// Tests: the number of cached nodes.
    #[cfg(test)]
    pub(crate) fn cache_len(&self) -> usize {
        self.nc.with(|c| c.len())
    }

    /// Tests: the running byte total matches the cached nodes.
    #[cfg(test)]
    pub(crate) fn cache_accounting_ok(&self) -> bool {
        self.nc.with(|c| c.accounting_ok() && c.unshared())
    }

    /// The node-cache capacity, in nodes.
    pub fn cache_limit(&self) -> usize {
        self.nc.with(|c| c.limit)
    }

    pub(super) fn root_expect(owner: u64, p: TreePtr) -> Expect {
        Expect::root(owner, p)
    }

    pub(super) fn tree_owner(&self, tree: u64) -> Result<u64> {
        if is_tag_tree_id(tree) {
            Ok(tag_tree_owner(tree))
        } else {
            Ok(new_tree_owner(tree))
        }
    }

    /// What kind of tree `tree` is. A locked encrypted one counts as plain here:
    /// `root_ptr` refuses it.
    pub(super) fn sort_of(&self, tree: u64) -> TreeSort {
        if is_tag_tree_id(tree) {
            TreeSort::Tags
        } else if self.is_encrypted_tree(tree) {
            TreeSort::Encrypted
        } else {
            TreeSort::Plain
        }
    }

    pub(super) fn root_expect_for(&self, tree: u64, root: TreePtr) -> Result<Expect> {
        Ok(Self::root_expect(self.tree_owner(tree)?, root).of(self.sort_of(tree)))
    }

    pub(super) fn child_expect(parent: &Node, i: usize) -> Result<Expect> {
        let Body::Internal(v) = &parent.body else {
            return Err(NxfsError::Corrupted);
        };
        let (k, p) = v.get(i).ok_or(NxfsError::Corrupted)?;
        let high = v.get(i + 1).map(|(k, _)| *k).or(parent.high);
        Ok(Expect::child(parent.owner, *p, *k, high).of(parent.sort))
    }

    pub(super) fn child_index(n: &Node, key: &Key) -> usize {
        child_index(n, key)
    }

    /// Current root pointer of `tree` (transaction view).
    /// Real id of the selected subvolume.
    pub fn selected(&self) -> u64 {
        self.selected
    }

    /// Select the subvolume the `CUR_SUBVOL` alias names (no transaction
    /// may be running).
    pub fn select_subvol(&mut self, id: u64) -> Result<()> {
        if self.txn.is_some() || id < FIRST_SUBVOL {
            return Err(NxfsError::Invalid);
        }
        self.select_for_read(id);
        Ok(())
    }

    /// Point the current-subvolume tree at `id` for read-only access, even inside a running transaction: callers only read,
    /// and must restore the previous selection. Never use before a write.
    pub(crate) fn select_for_read(&mut self, id: u64) {
        self.selected = id;
        // (If it cannot be read, the one who needs it asks again and gets the
        // error.)
        if self.name_key.0 != id
            && let Ok(key) = self.read_name_key(id)
        {
            self.name_key = (id, key);
        }
    }

    pub(super) fn map_tree(&self, tree: u64) -> u64 {
        let tree = if tree == CUR_SUBVOL {
            self.selected
        } else {
            tree
        };
        match self.in_new_tree {
            Some(of) if of == tree => new_tree_id(tree),
            _ => tree,
        }
    }

    /// Current root pointer of `tree`, recorded in the running transaction.
    /// `Locked` for an encrypted subvolume without its key.
    pub fn root_of(&mut self, tree: u64) -> Result<TreePtr> {
        let tree = self.map_tree(tree);
        let (p, looked_up) = self.root_ptr(tree)?;
        if looked_up && let Some(t) = self.txn.as_mut() {
            t.roots.insert(&mut t.undo, tree, p);
            t.loaded_roots.insert(&mut t.undo, tree, p);
        }
        Ok(p)
    }

    /// Current root pointer of `tree` (transaction view) without recording it in
    /// the transaction; `true` if it came from an item. `Locked` for an
    /// encrypted subvolume without its key, `NotFound` for a tag tree or
    /// checksum tree that does not exist yet.
    pub(super) fn root_ptr(&self, tree: u64) -> Result<(TreePtr, bool)> {
        let tree = self.map_tree(tree);
        if let Some(p) = self.root_at_hand(tree)? {
            return Ok((p, false));
        }
        let ptr = if is_tag_tree_id(tree) {
            let ptr = self.tag_tree_root(tag_tree_owner(tree))?;
            ptr.ok_or(NxfsError::NotFound)?
        } else {
            self.root_in_item(tree)?
        };
        Ok((ptr, true))
    }

    /// The root pointer of the mapped tree `tree` if no item has to be read for it.
    fn root_at_hand(&self, tree: u64) -> Result<Option<TreePtr>> {
        if let Some(t) = &self.txn
            && let Some(p) = t.roots.get(&tree)
        {
            return Ok(Some(*p));
        }
        Ok(Some(match tree {
            ROOT_TREE => self.committed.root_tree,
            EXTENT_TREE => self.committed.extent_tree,
            GROUP_TREE => self.committed.group_tree,
            DEVICE_TREE if self.is_pool() => self.committed.device_tree,
            DEVICE_TREE => return Err(NxfsError::Corrupted),
            _ => return Ok(None),
        }))
    }

    /// The root pointer of one of the four trees that a commit slot points to
    /// (`SLOT_TREES`): it is at hand.
    pub(super) fn own_root(&self, tree: u64) -> Result<TreePtr> {
        self.root_at_hand(tree)?.ok_or(NxfsError::Corrupted)
    }

    /// The root pointer of a mapped tree that is not a tag tree.
    pub(super) fn root_but_of_tags(&self, tree: u64) -> Result<TreePtr> {
        match self.root_at_hand(tree)? {
            Some(p) => Ok(p),
            None => self.root_in_item(tree),
        }
    }

    /// Run `f` on the value of `key` in the root tree. (Whose own pointer is at hand: so
    /// a lookup of a root never leads to another one of the same kind.)
    pub(super) fn with_root_item<R>(
        &self,
        key: &Key,
        f: impl FnOnce(Option<&[u8]>) -> Result<R>,
    ) -> Result<R> {
        let root = self.own_root(ROOT_TREE)?;
        self.with_item_in(ROOT_TREE, root, key, f)
    }

    /// The root pointer of a tree that has an item in the root tree. (Each kind of item
    /// has a function of its own, so that their frames do not add up.)
    fn root_in_item(&self, tree: u64) -> Result<TreePtr> {
        if is_new_tree_id(tree) {
            let new = self.new_tree(new_tree_owner(tree))?;
            Ok(new.ok_or(NxfsError::Corrupted)?.root)
        } else if tree >= FIRST_SUBVOL {
            self.root_of_subvol(tree)
        } else {
            self.root_of_volume_tree(tree)
        }
    }

    #[inline(never)]
    fn root_of_subvol(&self, tree: u64) -> Result<TreePtr> {
        let (ptr, flags) = self.with_root_item(&Key::new(tree, T_SUBVOL, 0), |v| {
            let v = v.ok_or(NxfsError::Corrupted)?;
            super::super::fs::SubvolItem::to_open(&self.subvol_view(tree, v)?, tree, self.later)
        })?;
        let encrypted = flags & super::super::fs::SUBVOL_F_ENCRYPTED != 0;
        match (encrypted, self.is_root_unlocked(tree)) {
            (true, false) => Err(NxfsError::Locked),
            (false, true) => Err(NxfsError::Corrupted),
            _ => Ok(ptr),
        }
    }

    #[inline(never)]
    fn root_of_volume_tree(&self, tree: u64) -> Result<TreePtr> {
        let ptr = self.with_root_item(&Key::new(tree, T_ROOT_ITEM, 0), |v| {
            v.map(TreePtr::decode_tagged).transpose()
        })?;
        match ptr.filter(|p| !p.is_none()) {
            Some(p) => Ok(p),
            None if tree == CSUM_TREE => Err(NxfsError::NotFound),
            None => Err(NxfsError::Corrupted),
        }
    }

    /// Is there a checksum tree? Without one no block has a checksum (FORMAT 5).
    pub(crate) fn has_csum_tree(&self) -> Result<bool> {
        match self.root_ptr(CSUM_TREE) {
            Ok(_) => Ok(true),
            Err(NxfsError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Current root pointer of `tree` without recording it in an active
    /// transaction (used by read-only snapshot walkers such as `send_step`).
    pub(crate) fn root_ptr_shared(&self, tree: u64) -> Result<TreePtr> {
        Ok(self.root_ptr(tree)?.0)
    }
}
